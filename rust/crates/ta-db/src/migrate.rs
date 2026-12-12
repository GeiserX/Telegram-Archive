use crate::{Capabilities, Database, Error, Result, schema::Session};
use chrono::NaiveDateTime;
use std::collections::BTreeMap;

pub const HEAD: &str = "044";

/// Create an empty archive or upgrade a known multi-account archive. All
/// DDL, backfills and bookkeeping share a single transaction and lock.
pub async fn migrate(db: &Database) -> Result<()> {
    match db {
        Database::Sqlite(pool) => {
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
            Session::Sqlite(&mut tx).upgrade().await?;
            tx.commit().await?;
        }
        Database::Postgres(pool) => {
            let mut tx = pool.begin().await?;
            // Match the Python Alembic environment's transaction-scoped lock.
            sqlx::query("SELECT pg_advisory_xact_lock(7483920165)")
                .execute(&mut *tx)
                .await?;
            Session::Postgres(&mut tx).upgrade().await?;
            tx.commit().await?;
        }
    }
    Ok(())
}

// columns.txt is the ORM's table, ordered primary key and non-key columns.
// Extra columns and private rollback tables can survive Python upgrades.
fn validate(schema: &Capabilities) -> Result<()> {
    for row in include_str!("../sql/columns.txt").lines() {
        let mut fields = row.split_ascii_whitespace();
        let table = fields.next().unwrap();
        let key = fields.next().unwrap().split(',');
        if !schema.primary_key(table).iter().map(String::as_str).eq(key)
            || !fields.all(|name| schema.has_column(table, name))
        {
            return Err(Error::Incompatible);
        }
    }
    Ok(())
}

impl Session<'_> {
    async fn run(&mut self, sql: &'static str) -> Result<()> {
        match self {
            Self::Sqlite(c) => {
                sqlx::raw_sql(sql).execute(&mut **c).await?;
            }
            Self::Postgres(c) => {
                sqlx::raw_sql(sql).execute(&mut **c).await?;
            }
        }
        Ok(())
    }

    async fn upgrade(&mut self) -> Result<()> {
        let before = self.inspect().await?;
        let sqlite = matches!(self, Self::Sqlite(_));
        let revision = match before.revision.as_deref() {
            Some(HEAD) => return validate(&before),
            Some(rev) if rev >= "022" => Some(rev),
            None if before.empty() => None,
            _ => return Err(Error::Legacy),
        };

        // Never provision over a view-only database or spread changes over
        // multiple search_path schemas. Inspection itself remains available.
        let unsafe_target: bool = match self {
            Self::Sqlite(c) => {
                sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM main.sqlite_schema WHERE type='view')",
                )
                .fetch_one(&mut **c)
                .await?
                    && revision.is_none()
            }
            Self::Postgres(c) => {
                sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_class t
                 WHERE t.relkind IN ('r','p','v','m','f') AND pg_table_is_visible(t.oid)
                   AND t.relnamespace <> 'pg_catalog'::regnamespace
                   AND (t.relnamespace <> current_schema()::regnamespace OR $1))",
                )
                .bind(revision.is_none())
                .fetch_one(&mut **c)
                .await?
            }
        };
        if unsafe_target {
            return Err(Error::Incompatible);
        }

        if let Some(rev) = revision {
            if !before.has_table("accounts")
                || !before.has_column("chats", "ref")
                || before.primary_key("messages") != ["account_id", "chat_id", "id"]
            {
                return Err(Error::Incompatible);
            }
            // Recreating a history table after its own revision could hide
            // lost data. Only provision tables the upgrade actually adds.
            for (since, table) in [
                ("031", "avatar_history"),
                ("032", "media_transcripts"),
                ("036", "media_versions"),
                ("037", "reaction_history"),
                ("038", "message_snapshots"),
                ("040", "custom_emoji"),
            ] {
                if rev >= since && !before.has_table(table) {
                    return Err(Error::Incompatible);
                }
            }
            if rev < "025" {
                self.run("DROP INDEX IF EXISTS idx_messages_chat_id")
                    .await?;
            }
            if rev < "027" {
                self.run("DROP INDEX IF EXISTS idx_messages_topic").await?;
            }
        } else {
            self.run(if sqlite {
                include_str!("../sql/sqlite_core.sql")
            } else {
                include_str!("../sql/postgresql_core.sql")
            })
            .await?;
            // Let the serial sequence generate account 1 and advance itself.
            self.run("INSERT INTO accounts (label) VALUES ('default')")
                .await?;
            self.run(
                "CREATE TABLE alembic_version (version_num VARCHAR(32) NOT NULL,
                      CONSTRAINT alembic_version_pkc PRIMARY KEY (version_num))",
            )
            .await?;
        }

        // These six tables first appeared after 022. Build them directly at
        // head, then fill in additive columns only on pre-existing tables.
        self.run(if sqlite {
            include_str!("../sql/sqlite_history.sql")
        } else {
            include_str!("../sql/postgresql_history.sql")
        })
        .await?;
        self.add_columns(&before).await?;
        self.run(include_str!("../sql/indexes.sql")).await?;
        self.search(&before).await?;
        if let Some(rev) = revision {
            self.backfill(rev).await?;
        }
        validate(&self.inspect().await?)?;

        // Stamp last. Never replace a missing/ambiguous existing stamp.
        const UPDATE: &str = "UPDATE alembic_version SET version_num = $1 WHERE version_num = $2";
        const INSERT: &str = "INSERT INTO alembic_version (version_num) VALUES ($1)";
        let affected = match (self, revision) {
            (Self::Sqlite(c), Some(old)) => sqlx::query(UPDATE)
                .bind(HEAD)
                .bind(old)
                .execute(&mut **c)
                .await?
                .rows_affected(),
            (Self::Postgres(c), Some(old)) => sqlx::query(UPDATE)
                .bind(HEAD)
                .bind(old)
                .execute(&mut **c)
                .await?
                .rows_affected(),
            (Self::Sqlite(c), None) => sqlx::query(INSERT)
                .bind(HEAD)
                .execute(&mut **c)
                .await?
                .rows_affected(),
            (Self::Postgres(c), None) => sqlx::query(INSERT)
                .bind(HEAD)
                .execute(&mut **c)
                .await?
                .rows_affected(),
        };
        if affected != 1 {
            return Err(Error::Incompatible);
        }
        Ok(())
    }

    async fn add_columns(&mut self, before: &Capabilities) -> Result<()> {
        macro_rules! add {
            ($table:literal, $name:literal, $ty:literal) => {
                if before.has_table($table) && !before.has_column($table, $name) {
                    self.run(concat!(
                        "ALTER TABLE ",
                        $table,
                        " ADD COLUMN ",
                        $name,
                        " ",
                        $ty
                    ))
                    .await?;
                }
            };
        }
        add!("chats", "avatar_photo_id", "BIGINT");
        add!("media", "skip_reason", "VARCHAR(16)");
        add!("media_transcripts", "options_tag", "VARCHAR(16)");
        add!("messages", "edit_hide", "INTEGER");
        add!("message_versions", "entities", "TEXT");
        add!("message_versions", "source", "VARCHAR(16)");
        add!("message_versions", "rich_message", "TEXT");
        add!("media", "telegram_file_id", "VARCHAR(32)");
        // 041 repairs three columns omitted by some installs of 032.
        add!("media_transcripts", "copied_from_id", "INTEGER");
        add!("media_transcripts", "diarize", "BOOLEAN");
        add!("sync_status", "full_sync_cursor", "BIGINT");
        macro_rules! dates {
            ($ty:literal) => {
                add!("media_transcripts", "job_stored_at", $ty);
                add!("users", "account_deleted_at", $ty);
                add!("chats", "account_deleted_at", $ty);
                add!("sync_status", "full_sync_completed_at", $ty);
            };
        }
        match self {
            Self::Sqlite(_) => {
                dates!("DATETIME");
            }
            Self::Postgres(_) => {
                dates!("TIMESTAMP WITHOUT TIME ZONE");
            }
        }
        Ok(())
    }

    async fn search(&mut self, before: &Capabilities) -> Result<()> {
        match self {
            Self::Sqlite(c) => {
                let fts5: bool =
                    sqlx::query_scalar("SELECT sqlite_compileoption_used('ENABLE_FTS5')")
                        .fetch_one(&mut **c)
                        .await?;
                if fts5 {
                    self.run(include_str!("../sql/sqlite_messages_fts.sql"))
                        .await?;
                    if !before.messages_fts {
                        self.run("INSERT INTO messages_fts(messages_fts) VALUES ('rebuild')")
                            .await?;
                    }
                    self.run(include_str!("../sql/sqlite_transcripts_fts.sql"))
                        .await?;
                    if !before.transcripts_fts {
                        self.run("INSERT INTO media_transcripts_fts(media_transcripts_fts) VALUES ('rebuild')").await?;
                    }
                }
            }
            Self::Postgres(_) => self.run(include_str!("../sql/postgresql_fts.sql")).await?,
        }
        Ok(())
    }

    async fn backfill(&mut self, from: &str) -> Result<()> {
        if from < "031" {
            self.run("INSERT INTO avatar_history (account_id, chat_id, photo_id, seen_at)
                SELECT c.account_id, c.id, c.avatar_photo_id, COALESCE(c.updated_at, CURRENT_TIMESTAMP)
                FROM chats c WHERE c.avatar_photo_id IS NOT NULL AND NOT EXISTS
                (SELECT 1 FROM avatar_history h WHERE h.account_id=c.account_id AND h.chat_id=c.id)").await?;
        }
        if from < "037" {
            self.run(include_str!("../sql/reactions.sql")).await?;
        }
        if from < "039" {
            self.run(include_str!("../sql/stickers.sql")).await?;
        }
        if from < "040" {
            self.seed_emoji().await?;
        }
        Ok(())
    }

    async fn seed_emoji(&mut self) -> Result<()> {
        const SEEN: &str = "SELECT emoji, MIN(created_at) FROM reactions WHERE emoji LIKE 'custom_%' GROUP BY emoji
            UNION ALL SELECT emoji, MIN(observed_at) FROM reaction_history WHERE emoji LIKE 'custom_%' GROUP BY emoji";
        let rows: Vec<(String, NaiveDateTime)> = match self {
            Self::Sqlite(c) => sqlx::query_as(SEEN).fetch_all(&mut **c).await?,
            Self::Postgres(c) => sqlx::query_as(SEEN).fetch_all(&mut **c).await?,
        };
        let mut first = BTreeMap::<i64, NaiveDateTime>::new();
        for (emoji, seen) in rows {
            let Some(digits) = emoji.strip_prefix("custom_") else {
                continue;
            };
            if digits.len() <= 19
                && digits.bytes().all(|b| b.is_ascii_digit())
                && let Ok(id) = digits.parse::<i64>()
            {
                first
                    .entry(id)
                    .and_modify(|t| *t = (*t).min(seen))
                    .or_insert(seen);
            }
        }
        const INSERT: &str = "INSERT INTO custom_emoji (document_id, first_seen)
                             VALUES ($1, $2) ON CONFLICT (document_id) DO NOTHING";
        for (id, seen) in first {
            match self {
                Self::Sqlite(c) => {
                    sqlx::query(INSERT)
                        .bind(id)
                        .bind(seen.format("%F %T%.6f").to_string())
                        .execute(&mut **c)
                        .await?;
                }
                Self::Postgres(c) => {
                    sqlx::query(INSERT)
                        .bind(id)
                        .bind(seen)
                        .execute(&mut **c)
                        .await?;
                }
            }
        }
        Ok(())
    }
}
