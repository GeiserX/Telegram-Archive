//! Single-account upgrades through 022. The inferred stamp only selects
//! pending work. Never infer permission to replace a table from an index.
use crate::{Capabilities, Error, Result, migrate::foreign, schema::Session};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use sqlx::AssertSqlSafe;
use std::collections::{BTreeMap, BTreeSet};

mod guard;

const GRANTS: [&str; 4] = [
    "viewer_accounts",
    "viewer_sessions",
    "viewer_tokens",
    "push_subscriptions",
];
const SCOPED: [&str; 9] = [
    "chats",
    "messages",
    "media",
    "reactions",
    "message_versions",
    "sync_status",
    "forum_topics",
    "chat_folders",
    "chat_folder_members",
];
const MEDIA: [&str; 3] = ["media_id", "media_type", "media_path"];
// Table introduction, name, ordered key and remaining columns. A prefix
// identifies columns added later. Guarded additions can already be present.
// Returns the tables that are no part of any archive.
fn validate_legacy<'a>(schema: &'a Capabilities, rev: &str) -> Result<Vec<&'a str>> {
    let mut known = BTreeSet::from(["alembic_version", "_messages_media_backup", "accounts"]);
    for line in include_str!("../sql/legacy.txt").lines() {
        let mut fields = line.split_ascii_whitespace();
        let since = fields.next().unwrap();
        let table = fields.next().unwrap();
        known.insert(table);
        if !schema.has_table(table) && since > rev {
            continue;
        }
        let key = fields.next().unwrap();
        if !schema
            .primary_key(table)
            .iter()
            .map(String::as_str)
            .eq(key.split(','))
        {
            return Err(Error::Legacy);
        }
        let mut allowed: BTreeSet<_> = key.split(',').collect();
        for field in fields {
            let (introduced, column) = field.split_once(':').unwrap_or(("001", field));
            allowed.insert(column);
            if introduced <= rev && !schema.has_column(table, column) {
                return Err(Error::Legacy);
            }
        }
        if table == "messages" && rev < "005" {
            allowed.extend(MEDIA);
            let n = MEDIA
                .iter()
                .filter(|name| schema.has_column(table, name))
                .count();
            if n != 0 && (n != 3 || schema.has_table("_messages_media_backup")) {
                return Err(Error::Legacy);
            }
        }
        if schema.columns[table]
            .iter()
            .any(|c| !allowed.contains(c.as_str()))
        {
            return Err(Error::Legacy);
        }
    }
    if schema.has_table("_messages_media_backup")
        && (!["id", "chat_id", "media_id", "media_type", "media_path"]
            .iter()
            .all(|name| schema.has_column("_messages_media_backup", name))
            || schema.columns["_messages_media_backup"].len() != 5)
    {
        return Err(Error::Legacy);
    }
    if schema.has_table("accounts")
        && (schema.primary_key("accounts") != ["id"]
            || !schema.has_column("accounts", "label")
            || !schema.has_column("accounts", "telegram_user_id"))
        || schema.has_table("chat_folder_members") && !schema.has_table("chat_folders")
    {
        return Err(Error::Legacy);
    }
    let tables = schema.columns.keys().map(String::as_str);
    Ok(tables.filter(|table| !known.contains(table)).collect())
}

impl Session<'_> {
    pub(super) async fn phantoms(&mut self, schema: &Capabilities, modern: bool) -> Result<()> {
        let prefix = if modern { "account_id," } else { "" };
        let predicate = include_str!("../sql/phantoms.sql");
        for table in [
            "reactions",
            "media_versions",
            "message_snapshots",
            "media",
            "message_versions",
            "reaction_history",
        ] {
            if schema.has_table(table) {
                self.run(AssertSqlSafe(format!(
                    "DELETE FROM {table} WHERE ({prefix}message_id,chat_id)
                    IN (SELECT {prefix}id,chat_id FROM messages WHERE {predicate})"
                )))
                .await?;
            }
        }
        self.run(AssertSqlSafe(format!(
            "DELETE FROM messages WHERE {predicate}"
        )))
        .await?;
        self.run("DELETE FROM metadata WHERE key IN ('cached_stats','stats_calculated_at')")
            .await
    }

    pub(super) async fn legacy(&mut self, schema: &Capabilities, rev: &str) -> Result<()> {
        let others = validate_legacy(schema, rev)?;
        if !others.is_empty() {
            if let Self::Postgres(c) = self {
                foreign(c, Some(&others)).await?;
            }
            return Err(Error::Legacy);
        }
        let reaction_fk = self.validate_keys(false).await?;
        let sqlite = matches!(self, Self::Sqlite(_));
        if let Self::Sqlite(c) = self {
            check_space(c).await?;
            // A rebuild must never silently discard user-defined behavior.
            let unsafe_layout: bool = sqlx::query_scalar(
                r#"SELECT EXISTS (
                SELECT 1 FROM main.sqlite_schema s WHERE type='view'
                OR (type='trigger' AND tbl_name <> 'alembic_version')
                OR (type='table' AND EXISTS (
                   SELECT 1 FROM pragma_index_list(s.name,'main') i
                   WHERE i.origin='c' AND (i."unique" OR i.partial)))
                OR (name IN ('accounts','_messages_media_backup','alembic_version')
                    AND EXISTS (SELECT 1 FROM pragma_foreign_key_list(s.name,'main')))
                OR (type='table' AND name NOT LIKE 'sqlite_%' AND EXISTS
                   (SELECT 1 FROM pragma_table_xinfo(s.name,'main') x WHERE x.hidden<>0)))"#,
            )
            .fetch_one(&mut **c)
            .await?;
            if unsafe_layout {
                return Err(Error::Legacy);
            }
            guard::indexes(c).await?;
            guard::table_rules(c, |table| {
                table != "accounts"
                    && core(include_str!("../sql/sqlite_core.sql")).any(|(name, _)| name == table)
            })
            .await?;
        }
        if schema.has_table("accounts") {
            // A viewer may have created an empty registry. Never guess which
            // of several accounts owns a single-account archive.
            const EXTRA: &str = "SELECT EXISTS (SELECT 1 FROM accounts WHERE id<>1)";
            let extra: bool = match self {
                Self::Sqlite(c) => sqlx::query_scalar(EXTRA).fetch_one(&mut **c).await?,
                Self::Postgres(c) => sqlx::query_scalar(EXTRA).fetch_one(&mut **c).await?,
            };
            if extra {
                return Err(Error::Legacy);
            }
        }
        if !sqlite {
            // Apply 021's widening before 013 expands a marked chat folder
            // beyond the original VARCHAR(500) limit.
            self.run("ALTER TABLE media ALTER COLUMN file_path TYPE TEXT")
                .await?;
        }
        let embedded = schema.has_column("messages", "media_id");
        if embedded {
            self.run(include_str!("../sql/normalize.sql")).await?;
            if !sqlite {
                self.run("ALTER TABLE messages DROP COLUMN media_id, DROP COLUMN media_type, DROP COLUMN media_path").await?;
            }
        }
        if rev < "005" {
            self.run("DELETE FROM media WHERE message_id IS NOT NULL AND chat_id IS NOT NULL
                AND NOT EXISTS (SELECT 1 FROM messages WHERE id=media.message_id AND chat_id=media.chat_id);
                UPDATE reactions SET user_id=NULL WHERE user_id IS NOT NULL
                AND NOT EXISTS (SELECT 1 FROM users WHERE id=reactions.user_id)").await?;
        }
        if rev < "013" || schema.revision.is_none() {
            // An unstamped revision is an estimate. Converted rows or later
            // columns say nothing about the remaining paths, so check them.
            let sql = include_str!("../sql/paths.sql");
            if sqlite {
                self.run(sql).await?;
            } else {
                self.run(AssertSqlSafe(
                    sql.replace("instr(rest, '/')", "strpos(rest, '/')"),
                ))
                .await?;
            }
        }
        if rev < "019" {
            self.phantoms(schema, false).await?;
        }
        if rev < "021" {
            if !reaction_fk {
                self.run(
                    "DELETE FROM reactions WHERE NOT EXISTS (SELECT 1 FROM messages m
                    WHERE m.id=reactions.message_id AND m.chat_id=reactions.chat_id)",
                )
                .await?;
            }
            if embedded || schema.has_table("_messages_media_backup") {
                const EMPTY: &str = "SELECT NOT EXISTS (SELECT 1 FROM _messages_media_backup)";
                let empty: bool = match self {
                    Self::Sqlite(c) => sqlx::query_scalar(EMPTY).fetch_one(&mut **c).await?,
                    Self::Postgres(c) => sqlx::query_scalar(EMPTY).fetch_one(&mut **c).await?,
                };
                if empty {
                    self.run("DROP TABLE _messages_media_backup").await?;
                }
            }
        }
        self.align(schema).await?;
        let sources = [
            "messages",
            "sync_status",
            "forum_topics",
            "chat_folder_members",
        ]
        .into_iter()
        .filter(|table| schema.has_table(table))
        .map(|table| format!("SELECT chat_id FROM {table}"))
        .collect::<Vec<_>>()
        .join(" UNION ");
        self.run(AssertSqlSafe(
            include_str!("../sql/placeholder.sql").replace("{sources}", &sources),
        ))
        .await?;
        self.run("ALTER TABLE chats ADD COLUMN ref VARCHAR(22)")
            .await?;
        let refs = self.mint_refs().await?;
        if sqlite {
            self.rebuild_sqlite(schema, rev < "021").await?;
        } else {
            self.reshape_postgres(schema).await?;
        }
        self.run("INSERT INTO accounts (id,label) VALUES (1,'default') ON CONFLICT(id) DO NOTHING")
            .await?;
        if !sqlite {
            // RESTART participates in rollback, unlike setval().
            self.run(
                "DO $$ DECLARE seq regclass := pg_get_serial_sequence('accounts','id')::regclass;
                BEGIN EXECUTE format('ALTER SEQUENCE %s RESTART WITH 2',seq); END $$",
            )
            .await?;
        }
        self.convert_grants(&refs).await
    }

    // 021's SQLite batch rebuild candidates and NULL repairs.
    fn alignment() -> [(&'static str, &'static str); 13] {
        [
            ("app_settings", "updated_at"),
            ("chat_folders", "created_at updated_at sort_order"),
            (
                "chats",
                "created_at updated_at is_archived is_forum last_synced_message_id",
            ),
            (
                "forum_topics",
                "created_at updated_at is_closed is_hidden is_pinned",
            ),
            ("media", "created_at downloaded"),
            ("messages", "created_at is_outgoing"),
            ("reactions", "created_at count"),
            (
                "sync_status",
                "last_message_id last_sync_date message_count",
            ),
            ("users", "created_at updated_at is_bot"),
            ("viewer_accounts", "created_at updated_at no_download"),
            ("viewer_audit_log", "created_at"),
            ("viewer_sessions", "no_download"),
            (
                "viewer_tokens",
                "created_at is_revoked no_download use_count",
            ),
        ]
    }

    // pysqlite can commit the batch CREATE before copying any rows. Only
    // retire an empty scratch table while its original is still present.
    pub(super) async fn recover_batch(&mut self, schema: &Capabilities) -> Result<bool> {
        let Self::Sqlite(c) = self else {
            return Ok(false);
        };
        let mut changed = false;
        for (table, _) in Self::alignment() {
            let copy = format!("_alembic_tmp_{table}");
            if !schema.has_table(&copy) {
                continue;
            }
            let unsafe_copy: bool = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT EXISTS(SELECT 1 FROM main.{copy})
                 OR NOT EXISTS(SELECT 1 FROM pragma_table_list
                    WHERE schema='main' AND name=$1 AND type='table')
                 OR EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='view'
                    OR (tbl_name=$1 AND type IN ('index','trigger') AND sql IS NOT NULL))
                 OR EXISTS(SELECT 1 FROM main.sqlite_schema s
                    JOIN pragma_foreign_key_list(s.name,'main') f
                    WHERE s.type='table' AND f.\"table\"=$1 COLLATE NOCASE)"
            )))
            .bind(&copy)
            .fetch_one(&mut **c)
            .await?;
            if !schema.has_table(table) || unsafe_copy {
                return Err(Error::Legacy);
            }
            sqlx::raw_sql(AssertSqlSafe(format!("DROP TABLE main.{copy}")))
                .execute(&mut **c)
                .await?;
            changed = true;
        }
        Ok(changed)
    }

    async fn align(&mut self, schema: &Capabilities) -> Result<()> {
        // A previously unusable token must stay revoked.
        let timestamp = match self {
            Self::Sqlite(_) => "CURRENT_TIMESTAMP",
            Self::Postgres(_) => "(CURRENT_TIMESTAMP AT TIME ZONE 'UTC')",
        };
        for (table, columns) in Self::alignment() {
            let mut changes = Vec::new();
            let mut nulls = Vec::new();
            let mut alter = Vec::new();
            for col in columns
                .split_ascii_whitespace()
                .filter(|c| schema.has_column(table, c))
            {
                let fill = match col {
                    "created_at" | "updated_at" | "last_sync_date" => timestamp,
                    "is_revoked" | "count" => "1",
                    _ => "0",
                };
                changes.push(format!("{col}=COALESCE({col},{fill})"));
                nulls.push(format!("{col} IS NULL"));
                alter.push(format!("ALTER COLUMN {col} SET NOT NULL"));
                if fill == timestamp {
                    // Retain the exact Alembic default. Archive connections run in UTC.
                    alter.push(format!("ALTER COLUMN {col} SET DEFAULT now()"));
                }
            }
            if !changes.is_empty() {
                self.run(AssertSqlSafe(format!(
                    "UPDATE {table} SET {} WHERE {}",
                    changes.join(","),
                    nulls.join(" OR ")
                )))
                .await?;
                if matches!(self, Self::Postgres(_)) {
                    self.run(AssertSqlSafe(format!(
                        "ALTER TABLE {table} {}",
                        alter.join(",")
                    )))
                    .await?;
                }
            }
        }
        Ok(())
    }

    async fn mint_refs(&mut self) -> Result<BTreeMap<i64, String>> {
        const IDS: &str = "SELECT id FROM chats";
        const ASSIGN: &str = "UPDATE chats SET ref=$1 WHERE id=$2";
        let ids: Vec<i64> = match self {
            Self::Sqlite(c) => sqlx::query_scalar(IDS).fetch_all(&mut **c).await?,
            Self::Postgres(c) => sqlx::query_scalar(IDS).fetch_all(&mut **c).await?,
        };
        let mut refs = BTreeMap::new();
        for id in ids {
            let mut bytes = [0; 16];
            getrandom::fill(&mut bytes).map_err(|_| Error::Sql)?;
            let token = URL_SAFE_NO_PAD.encode(bytes);
            match self {
                Self::Sqlite(c) => {
                    sqlx::query(ASSIGN)
                        .bind(&token)
                        .bind(id)
                        .execute(&mut **c)
                        .await?;
                }
                Self::Postgres(c) => {
                    sqlx::query(ASSIGN)
                        .bind(&token)
                        .bind(id)
                        .execute(&mut **c)
                        .await?;
                }
            }
            refs.insert(id, token);
        }
        Ok(refs)
    }

    async fn convert_grants(&mut self, refs: &BTreeMap<i64, String>) -> Result<()> {
        for table in GRANTS {
            let key = if table == "viewer_sessions" {
                "token"
            } else {
                "id"
            };
            let select = AssertSqlSafe(format!(
                "SELECT CAST({key} AS TEXT), allowed_chat_ids FROM {table}
                 WHERE allowed_chat_ids IS NOT NULL AND allowed_accounts IS NULL AND allowed_chat_refs IS NULL"
            ));
            let rows: Vec<(String, String)> = match self {
                Self::Sqlite(c) => sqlx::query_as(select).fetch_all(&mut **c).await?,
                Self::Postgres(c) => sqlx::query_as(select).fetch_all(&mut **c).await?,
            };
            let param = if key == "token" {
                "$3"
            } else {
                "CAST($3 AS INTEGER)"
            };
            let update = format!(
                "UPDATE {table} SET allowed_accounts=$1, allowed_chat_refs=$2 WHERE {key}={param}"
            );
            for (id, payload) in rows {
                let (accounts, grants) = grant(&payload, refs);
                let query = AssertSqlSafe(update.as_str());
                let n = match self {
                    Self::Sqlite(c) => sqlx::query(query)
                        .bind(accounts)
                        .bind(grants)
                        .bind(id)
                        .execute(&mut **c)
                        .await?
                        .rows_affected(),
                    Self::Postgres(c) => sqlx::query(query)
                        .bind(accounts)
                        .bind(grants)
                        .bind(id)
                        .execute(&mut **c)
                        .await?
                        .rows_affected(),
                };
                if n != 1 {
                    return Err(Error::Incompatible);
                }
            }
        }
        Ok(())
    }
}

fn grant(payload: &str, refs: &BTreeMap<i64, String>) -> (&'static str, String) {
    use serde_json::Value;
    let Ok(Value::Array(ids)) = serde_json::from_str(payload) else {
        return ("[]", "[]".into());
    };
    let grants = ids
        .into_iter()
        .filter_map(|entry| {
            let id = match entry {
                Value::String(s) => s.trim().parse().ok()?,
                Value::Bool(b) => i64::from(b),
                Value::Number(n) if n.is_f64() => {
                    let f = n.as_f64()?.trunc();
                    if !(i64::MIN as f64..-(i64::MIN as f64)).contains(&f) {
                        return None;
                    }
                    f as i64
                }
                other => other.as_i64()?,
            };
            refs.get(&id).map(|r| format!("\"{r}\""))
        })
        .collect::<Vec<_>>();
    ("[1]", format!("[{}]", grants.join(", ")))
}

// Both engines reuse the checked-in head DDL for tables not yet present.
// The core scripts contain one CREATE TABLE per statement in dependency order.
fn core(sql: &'static str) -> impl DoubleEndedIterator<Item = (&'static str, &'static str)> {
    sql.split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|ddl| {
            let table = ddl
                .strip_prefix("CREATE TABLE ")
                .unwrap()
                .split_ascii_whitespace()
                .next()
                .unwrap();
            (table, ddl)
        })
}

impl Session<'_> {
    async fn rebuild_sqlite(&mut self, schema: &Capabilities, run_021: bool) -> Result<()> {
        const DDL: &str = include_str!("../sql/sqlite_core.sql");
        // Count violations of declared keys, not hypothetical keys. The
        // validated layout has at most one key per child and parent pair.
        // A missing legacy constraint therefore grants no allowance.
        let Self::Sqlite(c) = self else {
            unreachable!()
        };
        let mut baseline = violations(c).await?;
        if run_021 {
            // Alembic adds two potentially orphaned relationships in 021,
            // *before* taking the 022 baseline. SQLite accepts those rows
            // with enforcement off. Our single rebuild combines both steps.
            // The third (reactions -> messages) was cleaned above if absent.
            for (child, parent, sql) in [
                (
                    "reactions",
                    "users",
                    "SELECT count(*) FROM reactions r WHERE user_id IS NOT NULL
                    AND NOT EXISTS (SELECT 1 FROM users u WHERE u.id=r.user_id)",
                ),
                (
                    "media",
                    "messages",
                    "SELECT count(*) FROM media m WHERE m.message_id IS NOT NULL
                    AND m.chat_id IS NOT NULL AND NOT EXISTS
                    (SELECT 1 FROM messages p WHERE p.id=m.message_id AND p.chat_id=m.chat_id)",
                ),
            ] {
                let declared:bool = sqlx::query_scalar(
                    r#"SELECT EXISTS (SELECT 1 FROM pragma_foreign_key_list(?,'main') WHERE "table"=?)"#)
                    .bind(child).bind(parent).fetch_one(&mut **c).await?;
                if !declared {
                    let count: i64 = sqlx::query_scalar(sql).fetch_one(&mut **c).await?;
                    baseline.insert((child.to_owned(), parent.to_owned()), count);
                }
            }
        }
        // SQLite rewrites old foreign keys on rename. Keep the old graph
        // intact until the new one is populated, then drop children first.
        for (table, _) in core(DDL) {
            if table != "accounts" && schema.has_table(table) {
                self.run(AssertSqlSafe(format!(
                    "ALTER TABLE {table} RENAME TO old022_{table}"
                )))
                .await?;
            }
        }
        for (table, ddl) in core(DDL) {
            if table == "accounts" && schema.has_table(table) {
                continue;
            }
            self.run(ddl).await?;
            if let Some(cols) = schema.columns.get(table) {
                // Only identifiers checked against the static manifest reach SQL.
                let mut names = cols
                    .iter()
                    .map(String::as_str)
                    .filter(|c| table != "messages" || !MEDIA.contains(c))
                    .collect::<Vec<_>>();
                if table == "chats" {
                    names.push("ref");
                }
                let list = names.join(",");
                let (target, source) =
                    if table == "messages" && !schema.has_column(table, "is_pinned") {
                        (",is_pinned", ",0")
                    } else {
                        ("", "")
                    };
                self.run(AssertSqlSafe(format!(
                    "INSERT INTO {table} ({list}{target}) SELECT {list}{source} FROM old022_{table}"
                )))
                .await?;
            }
        }
        for (table, _) in core(DDL).rev() {
            if table != "accounts" && schema.has_table(table) {
                self.run(AssertSqlSafe(format!("DROP TABLE old022_{table}")))
                    .await?;
            }
        }
        let Self::Sqlite(c) = self else {
            unreachable!()
        };
        for (relationship, count) in violations(c).await? {
            if count > baseline.get(&relationship).copied().unwrap_or_default() {
                return Err(Error::Incompatible);
            }
        }
        Ok(())
    }

    async fn reshape_postgres(&mut self, schema: &Capabilities) -> Result<()> {
        for (table, col, ty) in [
            ("messages", "is_pinned", "INTEGER DEFAULT '0' NOT NULL"),
            ("messages", "reply_to_top_id", "BIGINT"),
            ("messages", "is_deleted", "INTEGER DEFAULT '0' NOT NULL"),
            ("messages", "deleted_at", "TIMESTAMP WITHOUT TIME ZONE"),
            ("messages", "sender_name", "TEXT"),
            ("chats", "is_forum", "INTEGER DEFAULT '0' NOT NULL"),
            ("chats", "is_archived", "INTEGER DEFAULT '0' NOT NULL"),
            ("media", "content_hash", "VARCHAR(64)"),
            ("media", "download_attempts", "INTEGER DEFAULT '0' NOT NULL"),
            ("reactions", "removed_at", "TIMESTAMP WITHOUT TIME ZONE"),
            ("push_subscriptions", "username", "VARCHAR(255)"),
            ("push_subscriptions", "allowed_chat_ids", "TEXT"),
            ("viewer_sessions", "source_token_id", "INTEGER"),
            (
                "viewer_sessions",
                "no_download",
                "INTEGER DEFAULT '0' NOT NULL",
            ),
            (
                "viewer_accounts",
                "no_download",
                "INTEGER DEFAULT '0' NOT NULL",
            ),
        ] {
            if schema.has_table(table) && !schema.has_column(table, col) {
                self.run(AssertSqlSafe(format!(
                    "ALTER TABLE {table} ADD COLUMN {col} {ty}"
                )))
                .await?;
            }
        }
        for table in SCOPED {
            if schema.has_table(table) {
                self.run(AssertSqlSafe(format!(
                    "ALTER TABLE {table} ADD COLUMN account_id INTEGER DEFAULT '1' NOT NULL"
                )))
                .await?;
            }
        }
        for table in GRANTS {
            if schema.has_table(table) {
                self.run(AssertSqlSafe(format!("ALTER TABLE {table} ADD COLUMN allowed_accounts TEXT, ADD COLUMN allowed_chat_refs TEXT"))).await?;
            }
        }
        self.run(include_str!("../sql/postgresql_legacy.sql"))
            .await?;
        for (table, ddl) in core(include_str!("../sql/postgresql_core.sql")) {
            if !schema.has_table(table) {
                self.run(ddl).await?;
            }
        }
        Ok(())
    }
}

async fn check_space(c: &mut sqlx::SqliteConnection) -> Result<()> {
    let file: String =
        sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name='main'")
            .fetch_one(c)
            .await?;
    if file.is_empty() {
        return Ok(());
    }
    let size = std::fs::metadata(&file).map_err(|_| Error::Sql)?.len();
    let wal = match std::fs::metadata(format!("{file}-wal")) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(_) => return Err(Error::Sql),
    };
    let free = fs2::available_space(&file).map_err(|_| Error::RebuildSpace)?;
    if free >= size.saturating_add(wal).saturating_mul(3) {
        return Ok(());
    }
    Err(Error::RebuildSpace)
}

impl Session<'_> {
    pub(super) async fn validate_modern(&mut self, schema: &Capabilities) -> Result<()> {
        // Verify the entire 022 core before allowing an inferred stamp to
        // run data migrations. Later tables must form a contiguous prefix.
        for line in include_str!("../sql/legacy.txt").lines() {
            let mut fields = line.split_ascii_whitespace();
            let table = fields.nth(1).unwrap();
            let row = include_str!("../sql/columns.txt")
                .lines()
                .find(|l| l.split_ascii_whitespace().next() == Some(table))
                .unwrap();
            let key = row.split_ascii_whitespace().nth(1).unwrap();
            if !schema
                .primary_key(table)
                .iter()
                .map(String::as_str)
                .eq(key.split(','))
                || !fields
                    .skip(1)
                    .all(|field| schema.has_column(table, field.rsplit(':').next().unwrap()))
                || SCOPED.contains(&table) && !schema.has_column(table, "account_id")
                || GRANTS.contains(&table)
                    && (!schema.has_column(table, "allowed_accounts")
                        || !schema.has_column(table, "allowed_chat_refs"))
            {
                return Err(Error::Legacy);
            }
        }
        let mut gap = false;
        for table in [
            "avatar_history",
            "media_transcripts",
            "media_versions",
            "reaction_history",
            "message_snapshots",
            "custom_emoji",
        ] {
            if !schema.has_table(table) {
                gap = true;
            } else if gap {
                return Err(Error::Legacy);
            }
        }
        if schema.primary_key("accounts") != ["id"]
            || !schema.has_column("chats", "ref")
            || MEDIA.iter().any(|name| schema.has_column("messages", name))
        {
            return Err(Error::Legacy);
        }
        self.validate_keys(true).await?;
        Ok(())
    }

    // Before 022 the same relationships exist without account_id, and early
    // revisions can omit some. Reject unexpected keys before replacing them.
    // Return whether 021 already installed the reaction-to-message FK.
    // PostgreSQL also reports NOT VALID keys. The upgrade cannot carry one
    // forward, and treating it as absent would delete rows it never checked,
    // so any such key rejects the layout before anything changes.
    async fn validate_keys(&mut self, modern: bool) -> Result<bool> {
        let keys: Vec<(String, String, String, String, bool)> = match self {
            Self::Sqlite(c) => sqlx::query_as::<_, (String, String, String, String)>(include_str!(
                "../sql/sqlite_keys.sql"
            ))
            .fetch_all(&mut **c)
            .await?
            .into_iter()
            .map(|(t, cols, p, k)| (t, cols, p, k, true))
            .collect(),
            Self::Postgres(c) => {
                sqlx::query_as(include_str!("../sql/postgresql_keys.sql"))
                    .fetch_all(&mut **c)
                    .await?
            }
        };
        let expected = [
            ("chats", "ref", "", ""),
            (
                "reactions",
                "account_id,message_id,chat_id,emoji,user_id",
                "",
                "",
            ),
            ("message_versions", "account_id,change_hash", "", ""),
            ("messages", "account_id,chat_id", "chats", "account_id,id"),
            (
                "sync_status",
                "account_id,chat_id",
                "chats",
                "account_id,id",
            ),
            (
                "forum_topics",
                "account_id,chat_id",
                "chats",
                "account_id,id",
            ),
            (
                "chat_folder_members",
                "account_id,chat_id",
                "chats",
                "account_id,id",
            ),
            (
                "chat_folder_members",
                "account_id,folder_id",
                "chat_folders",
                "account_id,id",
            ),
            (
                "media",
                "account_id,message_id,chat_id",
                "messages",
                "account_id,id,chat_id",
            ),
            (
                "message_versions",
                "account_id,message_id,chat_id",
                "messages",
                "account_id,id,chat_id",
            ),
            (
                "reactions",
                "account_id,message_id,chat_id",
                "messages",
                "account_id,id,chat_id",
            ),
            ("reactions", "user_id", "users", "id"),
        ];
        let mut found = BTreeSet::new();
        for (table, cols, parent, target, valid) in &keys {
            if !SCOPED.contains(&table.as_str()) {
                // The SQLite rebuild also replaces global tables. Only these
                // three constraints survive in the replacement definitions.
                if !modern
                    && matches!(self, Self::Sqlite(_))
                    && core(include_str!("../sql/sqlite_core.sql"))
                        .any(|(name, _)| name == table && name != "accounts")
                    && !(parent.is_empty()
                        && matches!(
                            (table.as_str(), cols.as_str()),
                            ("viewer_accounts", "username")
                                | ("viewer_tokens", "token_hash")
                                | ("push_subscriptions", "endpoint")
                        ))
                {
                    return Err(Error::Legacy);
                }
                continue;
            }
            if !valid {
                return Err(Error::Legacy);
            }
            let Some(pos) = expected.iter().position(|&(t, c, p, k)| {
                let (c, k) = if modern {
                    (c, k)
                } else {
                    (
                        c.trim_start_matches("account_id,"),
                        k.trim_start_matches("account_id,"),
                    )
                };
                table == t && cols == c && parent == p && target == k && (modern || t != "chats")
            }) else {
                return Err(Error::Legacy);
            };
            if !found.insert(pos) {
                return Err(Error::Legacy);
            }
        }
        if modern && found.len() != expected.len() {
            return Err(Error::Legacy);
        }
        Ok(keys
            .iter()
            .any(|(t, _, p, _, _)| t == "reactions" && p == "messages"))
    }
}

// Aggregate in SQLite so orphan rows do not have to be buffered in memory.
// A malformed key still fails the pragma itself and aborts the transaction.
async fn violations(conn: &mut sqlx::SqliteConnection) -> Result<BTreeMap<(String, String), i64>> {
    let rows: Vec<(String, String, i64)> = sqlx::query_as(
        r#"SELECT "table", parent, COUNT(*) FROM pragma_foreign_key_check(NULL,'main')
           GROUP BY "table", parent"#,
    )
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(child, parent, n)| ((child, parent), n))
        .collect())
}
