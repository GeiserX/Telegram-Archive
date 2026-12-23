use crate::{Database, Error, HEAD, Result};
use sqlx::{PgConnection, SqliteConnection};
use std::collections::{BTreeMap, BTreeSet};

/// A point-in-time snapshot. Refresh after migrations. Search support and
/// optional viewer columns are discovered independently of the stamp.
#[derive(Debug, Default, Clone)]
pub struct Capabilities {
    pub revision: Option<String>,
    /// Entrypoint estimate capped at 018. Requires independent layout validation.
    pub legacy_revision: Option<&'static str>,
    pub messages_fts: bool,
    pub transcripts_fts: bool,
    pub(crate) columns: BTreeMap<String, BTreeSet<String>>,
    indexes: BTreeSet<String>,
    keys: BTreeMap<String, Vec<String>>,
}

impl Capabilities {
    pub fn has_table(&self, table: &str) -> bool {
        self.columns.contains_key(table)
    }

    pub fn has_column(&self, table: &str, column: &str) -> bool {
        self.columns
            .get(table)
            .is_some_and(|cols| cols.contains(column))
    }

    /// PostgreSQL indexes still building or left invalid are not ready.
    pub fn has_index(&self, index: &str) -> bool {
        self.indexes.contains(index)
    }

    pub fn primary_key(&self, table: &str) -> &[String] {
        self.keys.get(table).map_or(&[], Vec::as_slice)
    }

    pub(crate) fn empty(&self) -> bool {
        self.columns.is_empty()
    }

    fn legacy(&self, negative_paths: bool) -> &'static str {
        let soft_delete =
            self.has_column("messages", "is_deleted") && self.has_column("messages", "deleted_at");
        let versions = soft_delete && self.has_table("message_versions");
        let attempts = versions && self.has_column("media", "download_attempts");
        let seek = attempts && self.has_index("idx_messages_chat_id_id");
        let removed = seek
            && self.has_column("reactions", "removed_at")
            && self.has_index("idx_reactions_chat_message");
        let settings = self.has_table("viewer_tokens")
            && self.has_table("app_settings")
            && self.has_column("viewer_accounts", "no_download");
        [
            ("018", removed),
            ("017", seek),
            ("016", attempts),
            ("015", versions),
            ("014", soft_delete),
            ("013", negative_paths),
            ("012", self.has_index("idx_media_chat_type")),
            ("011", self.has_column("media", "content_hash")),
            ("010", settings),
            ("009", self.has_table("viewer_sessions")),
            ("008", self.has_column("push_subscriptions", "username")),
            ("007", self.has_table("viewer_accounts")),
            ("006", self.has_table("forum_topics")),
            ("005", self.has_index("idx_messages_reply_to")),
            ("004", self.has_column("messages", "is_pinned")),
            ("003", self.has_table("push_subscriptions")),
        ]
        .into_iter()
        .find(|(_, present)| *present)
        .map_or("002", |(rev, _)| rev)
    }
}

impl Database {
    pub async fn capabilities(&self) -> Result<Capabilities> {
        match self {
            Self::Sqlite(pool) => {
                let mut conn = pool.acquire().await?;
                let result = Session::Sqlite(&mut conn).inspect().await;
                // An immediately following legacy migration needs this reader
                // back in the pool before it tries to lock the WAL database.
                conn.return_to_pool().await;
                result
            }
            Self::Postgres(pool) => {
                Session::Postgres(&mut *pool.acquire().await?)
                    .inspect()
                    .await
            }
        }
    }
}

pub(crate) enum Session<'a> {
    Sqlite(&'a mut SqliteConnection),
    Postgres(&'a mut PgConnection),
}

// SQLite index names are unique within a schema. An unrelated table can
// own a change index's name without supplying the change feed's ordering.
pub(super) async fn sqlite_indexes(conn: &mut SqliteConnection) -> Result<Vec<String>> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT name, tbl_name FROM main.sqlite_schema WHERE type='index'")
            .fetch_all(conn)
            .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(name, table)| {
            let owner = crate::migrate::CHANGE_INDEXES
                .iter()
                .find(|entry| entry.2 == name);
            owner.is_none_or(|entry| entry.0 == table).then_some(name)
        })
        .collect())
}

impl Session<'_> {
    // Do not scan the archive or infer a legacy revision on connect.
    pub(crate) async fn check_revision(&mut self) -> Result<()> {
        self.stamp().await.map(|_| ())
    }

    pub(crate) async fn stamp(&mut self) -> Result<Option<String>> {
        let stamped: bool = match self {
            Self::Sqlite(c) => sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE name = 'alembic_version')",
            )
            .fetch_one(&mut **c)
            .await?,
            Self::Postgres(c) => {
                sqlx::query_scalar("SELECT to_regclass('alembic_version') IS NOT NULL")
                    .fetch_one(&mut **c)
                    .await?
            }
        };
        if stamped {
            self.read_revision().await
        } else {
            Ok(None)
        }
    }

    pub(super) async fn read_revision(&mut self) -> Result<Option<String>> {
        const READ: &str = "SELECT version_num FROM alembic_version ORDER BY version_num";
        let stamps: Vec<String> = match self {
            Self::Sqlite(c) => sqlx::query_scalar(READ).fetch_all(&mut **c).await?,
            Self::Postgres(c) => sqlx::query_scalar(READ).fetch_all(&mut **c).await?,
        };
        Ok(match stamps.as_slice() {
            [] => None,
            [v] if v.len() == 3
                && v.bytes().all(|b| b.is_ascii_digit())
                && ("001"..=HEAD).contains(&v.as_str()) =>
            {
                Some(v.clone())
            }
            _ => return Err(Error::UnknownRevision(stamps)),
        })
    }

    pub(crate) async fn inspect(&mut self) -> Result<Capabilities> {
        let mut schema = Capabilities::default();
        // Use the same visible relations as unqualified viewer queries.
        let rows: Vec<(String, String, i32)> = match self {
            Self::Sqlite(c) => {
                sqlx::query_as(
                    "SELECT t.name, a.name, a.pk
                 FROM main.sqlite_schema t JOIN pragma_table_info(t.name, 'main') a
                 WHERE t.type = 'table' AND t.name NOT GLOB 'sqlite_*'
                 ORDER BY t.name, a.pk",
                )
                .fetch_all(&mut **c)
                .await?
            }
            Self::Postgres(c) => {
                sqlx::query_as(
                    // A table of an extension is no part of the archive.
                    "SELECT t.relname::text, a.attname::text,
                        COALESCE(array_position(k.conkey, a.attnum), 0) AS pk
                 FROM pg_class t JOIN pg_attribute a ON a.attrelid = t.oid
                 LEFT JOIN pg_constraint k ON k.conrelid = t.oid AND k.contype = 'p'
                 WHERE t.relkind IN ('r','p') AND pg_table_is_visible(t.oid)
                   AND t.relnamespace <> 'pg_catalog'::regnamespace
                   AND a.attnum > 0 AND NOT a.attisdropped
                   AND NOT EXISTS (SELECT 1 FROM pg_depend d
                       WHERE d.classid = 'pg_class'::regclass AND d.objid = t.oid AND d.deptype = 'e')
                 ORDER BY t.relname, pk",
                )
                .fetch_all(&mut **c)
                .await?
            }
        };
        for (table, name, pk) in rows {
            if pk > 0 {
                schema
                    .keys
                    .entry(table.clone())
                    .or_default()
                    .push(name.clone());
            }
            schema.columns.entry(table).or_default().insert(name);
        }
        let indexes: Vec<String> = match self {
            Self::Sqlite(c) => {
                schema.messages_fts = schema.has_table("messages_fts");
                schema.transcripts_fts = schema.has_table("media_transcripts_fts");
                sqlite_indexes(c).await?
            }
            Self::Postgres(c) => {
                schema.messages_fts = schema.has_column("messages", "text_search");
                schema.transcripts_fts = schema.has_column("media_transcripts", "text_search");
                // A name can recur across visible schemas. For the transcript
                // indexes use the exact table OID resolved by the change feed.
                sqlx::query_scalar(
                    "SELECT i.relname::text FROM pg_index x JOIN pg_class i ON i.oid=x.indexrelid
                     WHERE x.indisvalid AND pg_table_is_visible(x.indrelid)
                       AND i.relnamespace <> 'pg_catalog'::regnamespace
                       AND (i.relname::text <> ALL($1::text[])
                            OR x.indrelid = to_regclass('media_transcripts'))",
                )
                .bind(crate::POSTGRES_CHANGE_INDEXES.as_slice())
                .fetch_all(&mut **c)
                .await?
            }
        };
        schema.indexes.extend(indexes);
        if schema.has_table("alembic_version") {
            schema.revision = self.read_revision().await?;
        }
        if schema.revision.is_none() && schema.has_table("chats") {
            // Skip the potentially expensive path scan once 014 is known.
            let mut inferred = schema.legacy(false);
            if inferred < "014"
                && schema.has_column("media", "chat_id")
                && schema.has_column("media", "file_path")
            {
                const PATHS: &str = "SELECT EXISTS (SELECT 1 FROM media WHERE chat_id < 0
                    AND file_path LIKE '%/' || CAST(chat_id AS TEXT) || '/%')";
                let paths = match self {
                    Self::Sqlite(c) => sqlx::query_scalar(PATHS).fetch_one(&mut **c).await?,
                    Self::Postgres(c) => sqlx::query_scalar(PATHS).fetch_one(&mut **c).await?,
                };
                inferred = schema.legacy(paths);
            }
            schema.legacy_revision = Some(inferred);
        }
        Ok(schema)
    }
}
