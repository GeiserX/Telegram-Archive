//! Database access shared by every subsystem.
//!
//! SQLite uses `sqlx::Any`, PostgreSQL uses the native `PgPool`. The reason is
//! deliberate: `sqlx::Any` cannot decode PostgreSQL `TIMESTAMP` values, and the
//! archive's schema is full of them. A tiny `Bind` enum and a `?`→`$n` rewrite
//! let every query be written once in portable SQL.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::{Map, Value};
use sqlx::postgres::{PgPoolOptions, PgRow};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{Column, PgPool, Row, SqlitePool};
use std::path::Path;
use std::str::FromStr;

pub mod queries;
pub mod schema;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Sqlite,
    Postgres,
}

#[derive(Clone)]
pub struct Database {
    pub sqlite: Option<SqlitePool>,
    pub postgres: Option<PgPool>,
    pub backend: Backend,
}

/// The Alembic head revision this schema corresponds to.
pub const ALEMBIC_HEAD: &str = "044";

/// The viewer's steady-state work is a handful of concurrent reads (the
/// search count and page queries run as a pair) plus occasional writes. The
/// 210k release benchmark: 5 connections × 4 MiB keep ~55 MB idle RSS and
/// ~102 MB after a concurrent burst, with search p50 86 ms and 4-worker p95
/// 294 ms. 3 × 8 MiB used ~81 MB idle, 94 MB hot, p50 91 ms and 4-worker p95
/// 334 ms; 2 × 16 queued badly under four concurrent searches. The five
/// smaller caches win on idle memory and burst concurrency without a search
/// regression; both knobs stay overridable at runtime through
/// `DATABASE_SQLITE_POOL_MAX` and `DATABASE_SQLITE_CACHE_KIB`.
const SQLITE_POOL_MAX_CONNECTIONS: u32 = 5;
const SQLITE_CACHE_SIZE_KIB: i64 = 4_000;
const SQLITE_POOL_MAX_CONNECTIONS_LIMIT: u32 = 8;
const SQLITE_CACHE_SIZE_KIB_MIN: i64 = 1_000;
const SQLITE_CACHE_SIZE_KIB_MAX: i64 = 64_000;

/// One SQL bind value. `Null*` variants let PostgreSQL infer the intended type.
#[derive(Debug, Clone)]
pub enum Bind {
    NullI64,
    NullText,
    NullDate,
    NullF64,
    I64(i64),
    F64(f64),
    Bool(bool),
    Text(String),
    Bytes(Vec<u8>),
    Date(NaiveDateTime),
}

impl Bind {
    pub fn text(value: impl Into<String>) -> Self {
        Bind::Text(value.into())
    }
    pub fn opt_text(value: Option<impl Into<String>>) -> Self {
        match value {
            Some(v) => Bind::Text(v.into()),
            None => Bind::NullText,
        }
    }
    pub fn opt_i64(value: Option<i64>) -> Self {
        value.map(Bind::I64).unwrap_or(Bind::NullI64)
    }
    pub fn opt_date(value: Option<NaiveDateTime>) -> Self {
        value.map(Bind::Date).unwrap_or(Bind::NullDate)
    }
}

impl Database {
    pub async fn connect() -> Result<Self> {
        Self::connect_with_logging(true).await
    }

    /// Like [`Database::connect`], but no startup lines reach the log.
    /// `merge` runs before logging is configured in the original, so its
    /// refusal must carry no config/database lines.
    pub async fn connect_silent() -> Result<Self> {
        Self::connect_with_logging(false).await
    }

    async fn connect_with_logging(log: bool) -> Result<Self> {
        let url = database_url();
        let display_url = safe_display_url(&url);
        if url.starts_with("sqlite") {
            let options = sqlite_connect_options(&url)?;
            let path = crate::util::database_path();
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).ok();
            }
            let pool = SqlitePoolOptions::new()
                .max_connections(sqlite_pool_max())
                .acquire_timeout(std::time::Duration::from_secs(60))
                .connect_with(options)
                .await?;
            if log {
                tracing::info!(target: "telegram_archive::db::base", "Initializing database: {}", display_url);
            }
            let database = Self {
                sqlite: Some(pool),
                postgres: None,
                backend: Backend::Sqlite,
            };
            database.ensure_schema_current().await?;
            return Ok(database);
        }

        let pool = PgPoolOptions::new()
            .max_connections(10)
            .acquire_timeout(database_timeout())
            .connect(&url)
            .await?;
        if log {
            tracing::info!(target: "telegram_archive::db::base", "Initializing database: {}", display_url);
        }
        let database = Self {
            sqlite: None,
            postgres: Some(pool),
            backend: Backend::Postgres,
        };
        database.ensure_schema_current().await?;
        Ok(database)
    }

    pub fn is_sqlite(&self) -> bool {
        self.backend == Backend::Sqlite
    }

    /// Create the full schema only when the database has no tables at all.
    pub async fn init_schema(&self) -> Result<()> {
        if !self.is_empty().await? {
            tracing::info!(target: "telegram_archive::db::base", "Existing schema found - leaving it to Alembic, no tables created");
            tracing::info!(
                target: "telegram_archive::db::base",
                "Database initialized successfully ({})",
                if self.is_sqlite() { "SQLite" } else { "PostgreSQL" }
            );
            return Ok(());
        }

        match self.backend {
            Backend::Sqlite => {
                if let Some(pool) = &self.sqlite {
                    sqlx::raw_sql(schema::SQLITE_SCHEMA)
                        .execute(pool)
                        .await
                        .with_context(|| "creating SQLite schema")?;
                }
                // Python migration 022 seeds the one account every
                // pre-multi-account row belongs to; a Rust-created archive
                // must carry the same row or `/api/accounts` and joins differ.
                self.execute(
                    "INSERT INTO accounts (id, label, telegram_user_id) VALUES (1, 'default', NULL)",
                    &[],
                )
                .await?;
            }
            Backend::Postgres => {
                if let Some(pool) = &self.postgres {
                    let _ = sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_trgm")
                        .execute(pool)
                        .await;
                    sqlx::raw_sql(schema::POSTGRES_SCHEMA)
                        .execute(pool)
                        .await
                        .with_context(|| "creating PostgreSQL schema")?;
                    let _ = sqlx::query(
                        "CREATE INDEX IF NOT EXISTS idx_messages_text_trgm ON messages USING gin (text gin_trgm_ops)",
                    )
                    .execute(pool)
                    .await;
                }
                self.execute(
                    "INSERT INTO accounts (id, label, telegram_user_id) VALUES (1, 'default', NULL)",
                    &[],
                )
                .await?;
                let _ = self
                    .execute(
                        "SELECT setval(pg_get_serial_sequence('accounts', 'id'), \
                         (SELECT COALESCE(MAX(id), 1) FROM accounts))",
                        &[],
                    )
                    .await;
            }
        }

        self.stamp_alembic().await?;
        tracing::info!(
            target: "telegram_archive::db::base",
            "Database initialized successfully ({})",
            if self.is_sqlite() { "SQLite" } else { "PostgreSQL" }
        );
        Ok(())
    }

    pub async fn close(&self) {
        if let Some(pool) = &self.sqlite {
            pool.close().await;
        }
        if let Some(pool) = &self.postgres {
            pool.close().await;
        }
        tracing::info!(target: "telegram_archive::db::base", "Database connections closed");
    }

    async fn is_empty(&self) -> Result<bool> {
        let count = match self.backend {
            Backend::Sqlite => {
                let row = sqlx::query("SELECT count(*) FROM sqlite_master WHERE type='table'")
                    .fetch_one(self.sqlite.as_ref().context("SQLite pool missing")?)
                    .await?;
                row.try_get::<i64, _>(0).unwrap_or(0)
            }
            Backend::Postgres => {
                let row = sqlx::query(
                    "SELECT count(*) FROM information_schema.tables WHERE table_schema = 'public' AND table_type = 'BASE TABLE'",
                )
                .fetch_one(self.postgres.as_ref().context("PostgreSQL pool missing")?)
                .await?;
                row.try_get::<i64, _>(0).unwrap_or(0)
            }
        };
        Ok(count == 0)
    }

    /// True when the archive carries an `alembic_version` table.
    ///
    /// SQLite asks `sqlite_master`; PostgreSQL asks `information_schema` for the
    /// `public` schema, the schema every other query in this crate targets.
    async fn has_alembic_version_table(&self) -> Result<bool> {
        let sql = match self.backend {
            Backend::Sqlite => {
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'alembic_version'"
            }
            Backend::Postgres => {
                "SELECT count(*) FROM information_schema.tables \
                 WHERE table_schema = 'public' AND table_name = 'alembic_version'"
            }
        };
        Ok(self.scalar_i64(sql, &[]).await? > 0)
    }

    /// True when `table` exists in the schema this build reads.
    async fn has_table(&self, table: &str) -> Result<bool> {
        let sql = match self.backend {
            Backend::Sqlite => {
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?"
            }
            Backend::Postgres => {
                "SELECT count(*) FROM information_schema.tables \
                 WHERE table_schema = 'public' AND table_name = ?"
            }
        };
        Ok(self.scalar_i64(sql, &[Bind::text(table)]).await? > 0)
    }

    /// True when `table`.`column` exists in the schema this build reads.
    async fn has_column(&self, table: &str, column: &str) -> Result<bool> {
        let sql = match self.backend {
            Backend::Sqlite => "SELECT count(*) FROM pragma_table_info(?) WHERE name = ?",
            Backend::Postgres => {
                "SELECT count(*) FROM information_schema.columns \
                 WHERE table_schema = 'public' AND table_name = ? AND column_name = ?"
            }
        };
        Ok(self
            .scalar_i64(sql, &[Bind::text(table), Bind::text(column)])
            .await?
            > 0)
    }

    /// The single revision stamped in `alembic_version`, or `None` when the
    /// table is missing (a brand-new database) or unreadable.
    pub async fn alembic_revision(&self) -> Result<Option<String>> {
        if !self.has_alembic_version_table().await? {
            return Ok(None);
        }
        let rows = match self
            .fetch_all("SELECT version_num FROM alembic_version LIMIT 1", &[])
            .await
        {
            Ok(rows) => rows,
            // The table can disappear between the two statements only if
            // someone else is rewriting the archive; treat it as unstamped.
            Err(error) if is_undefined_table(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(rows
            .first()
            .and_then(|row| row.get("version_num"))
            .and_then(Value::as_str)
            .map(ToString::to_string))
    }

    /// The first object of the 044-era schema that this archive lacks.
    ///
    /// Only consulted when `alembic_version` is absent: several real Python
    /// deployments built the schema with `create_all()` and never stamped it,
    /// and Python's ordinary commands read those archives fine. Alembic's own
    /// `migrate` cannot (it tries to create the existing tables), so the shape
    /// of the schema is the only honest signal available. Checks run newest
    /// first so the message names the most likely gap.
    async fn first_missing_head_object(&self) -> Result<Option<String>> {
        // (table, columns this build requires). A table with no columns is a
        // newer table whose presence alone proves the chain ran.
        const HEAD_OBJECTS: &[(&str, &[&str])] = &[
            // 044
            (
                "sync_status",
                &["full_sync_cursor", "full_sync_completed_at", "account_id"],
            ),
            // 043
            ("chats", &["account_deleted_at", "account_id"]),
            ("users", &["account_deleted_at"]),
            // 034 / 022
            ("messages", &["edit_hide", "account_id"]),
            // 022
            ("media", &["account_id"]),
            ("accounts", &[]),
            // 031 / 032 / 036 / 037 / 038 / 040
            ("avatar_history", &[]),
            ("media_transcripts", &[]),
            ("media_versions", &[]),
            ("reaction_history", &[]),
            ("message_snapshots", &[]),
            ("custom_emoji", &[]),
        ];

        for (table, columns) in HEAD_OBJECTS {
            if !self.has_table(table).await? {
                return Ok(Some((*table).to_string()));
            }
            for column in *columns {
                if !self.has_column(table, column).await? {
                    return Ok(Some(format!("{table}.{column}")));
                }
            }
        }
        Ok(None)
    }

    /// Refuse an archive that this build cannot safely read or write.
    ///
    /// A database with no tables at all is the fresh-install case: [`Self::init_schema`]
    /// will create the current schema and stamp [`ALEMBIC_HEAD`], so it passes.
    /// An existing schema stamped with any other revision is refused: the Rust
    /// build only writes rows the 044 schema can hold, and an older archive
    /// must be upgraded by Python's Alembic chain first.
    ///
    /// An existing schema with no `alembic_version` is examined instead of
    /// refused: Python deployments that ran `create_all()` under the entrypoint
    /// stamping ladder are legitimate and current. If every object this build
    /// needs is present the archive is treated as current; the first missing
    /// object names the gap otherwise.
    pub async fn ensure_schema_current(&self) -> Result<()> {
        match self.alembic_revision().await? {
            Some(revision) if revision == ALEMBIC_HEAD => Ok(()),
            Some(revision) => bail!(
                "Database schema is at revision {revision}; this build requires {ALEMBIC_HEAD}. \
                 Run the Python `telegram_archive migrate` once (or start the Python image once) \
                 before the Rust build opens this archive."
            ),
            None => {
                if self.is_empty().await? {
                    return Ok(());
                }
                match self.first_missing_head_object().await? {
                    None => Ok(()),
                    Some(object) => bail!(
                        "Database schema has no Alembic revision and is missing `{object}`; \
                         this build requires {ALEMBIC_HEAD}. Run the Python `telegram_archive migrate` \
                         once (or start the Python image once) before the Rust build opens this archive."
                    ),
                }
            }
        }
    }

    async fn stamp_alembic(&self) -> Result<()> {
        self.execute(
            "CREATE TABLE IF NOT EXISTS alembic_version (version_num VARCHAR(32) NOT NULL, CONSTRAINT alembic_version_pkc PRIMARY KEY (version_num))",
            &[],
        )
        .await?;
        let rows = self
            .fetch_all("SELECT version_num FROM alembic_version LIMIT 1", &[])
            .await?;
        if rows.is_empty() {
            self.execute(
                "INSERT INTO alembic_version (version_num) VALUES (?)",
                &[Bind::text(ALEMBIC_HEAD)],
            )
            .await?;
        }
        Ok(())
    }

    pub async fn fetch_all(&self, sql: &str, binds: &[Bind]) -> Result<Vec<Value>> {
        match self.backend {
            Backend::Sqlite => {
                let pool = self.sqlite.as_ref().context("SQLite pool missing")?;
                let mut query = sqlx::query(sql);
                for bind in binds {
                    query = bind_sqlite(query, bind);
                }
                let rows = match query.fetch_all(pool).await {
                    Ok(rows) => rows,
                    Err(error) => {
                        if crate::util::env_bool("TA_DEBUG_SQL", false) {
                            eprintln!("SQLite query failed: {sql}\n{error}");
                        }
                        return Err(error.into());
                    }
                };
                Ok(rows.iter().map(row_to_json_sqlite).collect())
            }
            Backend::Postgres => {
                let pool = self.postgres.as_ref().context("PostgreSQL pool missing")?;
                let pg_sql = rewrite_placeholders(sql);
                let mut query = sqlx::query(&pg_sql);
                for bind in binds {
                    query = bind_postgres(query, bind);
                }
                let rows = query.fetch_all(pool).await?;
                Ok(rows.iter().map(row_to_json_postgres).collect())
            }
        }
    }

    pub async fn fetch_one(&self, sql: &str, binds: &[Bind]) -> Result<Option<Value>> {
        Ok(self.fetch_all(sql, binds).await?.into_iter().next())
    }

    pub async fn execute(&self, sql: &str, binds: &[Bind]) -> Result<u64> {
        match self.backend {
            Backend::Sqlite => {
                let pool = self.sqlite.as_ref().context("SQLite pool missing")?;
                let mut query = sqlx::query(sql);
                for bind in binds {
                    query = bind_sqlite(query, bind);
                }
                Ok(query.execute(pool).await?.rows_affected())
            }
            Backend::Postgres => {
                let pool = self.postgres.as_ref().context("PostgreSQL pool missing")?;
                let pg_sql = rewrite_placeholders(sql);
                let mut query = sqlx::query(&pg_sql);
                for bind in binds {
                    query = bind_postgres(query, bind);
                }
                Ok(query.execute(pool).await?.rows_affected())
            }
        }
    }

    pub async fn execute_returning(&self, sql: &str, binds: &[Bind]) -> Result<Option<Value>> {
        self.fetch_one(sql, binds).await
    }

    pub async fn scalar_i64(&self, sql: &str, binds: &[Bind]) -> Result<i64> {
        let row = self.fetch_one(sql, binds).await?.unwrap_or(Value::Null);
        let value = row
            .as_object()
            .and_then(|map| map.values().next())
            .cloned()
            .unwrap_or(Value::Null);
        Ok(value
            .as_i64()
            .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
            .unwrap_or(0))
    }

    pub async fn scalar_f64(&self, sql: &str, binds: &[Bind]) -> Result<f64> {
        let row = self.fetch_one(sql, binds).await?.unwrap_or(Value::Null);
        let value = row
            .as_object()
            .and_then(|map| map.values().next())
            .cloned()
            .unwrap_or(Value::Null);
        Ok(value
            .as_f64()
            .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
            .unwrap_or(0.0))
    }

    pub async fn health(&self) -> bool {
        self.execute("SELECT 1", &[]).await.is_ok()
    }

    pub async fn account_ids(&self) -> Result<Vec<i64>> {
        let rows = self
            .fetch_all("SELECT id FROM accounts ORDER BY id", &[])
            .await?;
        Ok(rows
            .iter()
            .filter_map(|row| row.get("id").and_then(Value::as_i64))
            .collect())
    }

    pub async fn default_account_id(&self) -> Result<i64> {
        if let Some(id) = self.account_ids().await?.first() {
            return Ok(*id);
        }
        self.execute("INSERT INTO accounts (label) VALUES ('default')", &[])
            .await?;
        if self.backend == Backend::Postgres {
            let row = self
                .fetch_one(
                    "SELECT currval(pg_get_serial_sequence('accounts', 'id'))",
                    &[],
                )
                .await?;
            return Ok(row.unwrap_or(Value::Null).as_i64().unwrap_or(1));
        }
        let row = self.fetch_one("SELECT last_insert_rowid()", &[]).await?;
        Ok(row.unwrap_or(Value::Null).as_i64().unwrap_or(1))
    }
}

/// Connection settings every SQLite connection in the pool must carry.
///
/// Python's adapter installs these through a per-connection event listener, so
/// every pooled connection gets `journal_mode=WAL`, `synchronous=NORMAL`,
/// `busy_timeout=DATABASE_TIMEOUT` and a bounded page cache. Doing the same
/// with sqlx's connect options (instead of one-off `PRAGMA` statements that
/// only touch whichever connection the pool happened to hand out) keeps commit
/// latency uniform: with the default `synchronous=FULL`, a tiny write can wait
/// seconds for a WAL fsync on the archive disk, which surfaces as a sqlx
/// `slow statement` warning for a statement that is not actually slow.
fn sqlite_connect_options(url: &str) -> Result<SqliteConnectOptions> {
    sqlite_connect_options_with_cache(url, sqlite_cache_size_kib())
}

fn sqlite_connect_options_with_cache(
    url: &str,
    cache_size_kib: i64,
) -> Result<SqliteConnectOptions> {
    let options = SqliteConnectOptions::from_str(url)
        .with_context(|| "invalid SQLite URL")?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(database_timeout())
        .pragma("cache_size", format!("-{cache_size_kib}"));
    Ok(options)
}

/// `DATABASE_SQLITE_POOL_MAX` as a SQLite pool size.
///
/// Invalid, zero and negative values keep the three-connection default; larger
/// values are clamped to eight so a typo cannot multiply page caches without
/// bound.
fn sqlite_pool_max() -> u32 {
    sqlite_pool_max_from(std::env::var("DATABASE_SQLITE_POOL_MAX").ok().as_deref())
}

fn sqlite_pool_max_from(raw: Option<&str>) -> u32 {
    raw.and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(SQLITE_POOL_MAX_CONNECTIONS)
        .clamp(1, SQLITE_POOL_MAX_CONNECTIONS_LIMIT)
}

/// `DATABASE_SQLITE_CACHE_KIB` as a positive per-connection page-cache size.
///
/// Invalid, zero and negative values keep the 8 MiB default; positive values
/// are clamped to 1 MiB..=64 MiB. The caller passes the result to SQLite as a
/// negative `cache_size` because SQLite reads KiB only when the number is
/// negative.
fn sqlite_cache_size_kib() -> i64 {
    sqlite_cache_size_kib_from(std::env::var("DATABASE_SQLITE_CACHE_KIB").ok().as_deref())
}

fn sqlite_cache_size_kib_from(raw: Option<&str>) -> i64 {
    raw.and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(SQLITE_CACHE_SIZE_KIB)
        .clamp(SQLITE_CACHE_SIZE_KIB_MIN, SQLITE_CACHE_SIZE_KIB_MAX)
}

/// `DATABASE_TIMEOUT` seconds as a connection-wait duration, matching Python's
/// `db.base._busy_timeout_ms`: invalid, non-finite or non-positive values keep
/// the 60 s default and a positive sub-millisecond value clamps to 1 ms.
fn database_timeout() -> std::time::Duration {
    database_timeout_from(std::env::var("DATABASE_TIMEOUT").ok().as_deref())
}

fn database_timeout_from(raw: Option<&str>) -> std::time::Duration {
    const DEFAULT_MS: u64 = 60_000;
    let millis = raw
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .map(|seconds| (seconds * 1000.0) as u64)
        .unwrap_or(DEFAULT_MS)
        .max(1);
    std::time::Duration::from_millis(millis)
}

fn bind_sqlite<'q>(
    query: sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>>,
    bind: &'q Bind,
) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments<'q>> {
    match bind {
        Bind::NullI64 => query.bind(None::<i64>),
        Bind::NullText => query.bind(None::<String>),
        Bind::NullDate => query.bind(None::<NaiveDateTime>),
        Bind::NullF64 => query.bind(None::<f64>),
        Bind::I64(v) => query.bind(*v),
        Bind::F64(v) => query.bind(*v),
        Bind::Bool(v) => query.bind(*v),
        Bind::Text(v) => query.bind(v.clone()),
        Bind::Bytes(v) => query.bind(v.clone()),
        // Python (SQLAlchemy) writes datetimes as `YYYY-MM-DD HH:MM:SS.ffffff`
        // even when the fraction is zero. SQLite compares datetime columns as
        // text, so use the same shape or boundary ranges disagree with rows
        // Python wrote.
        Bind::Date(v) => query.bind(v.format("%Y-%m-%d %H:%M:%S%.6f").to_string()),
    }
}

fn bind_postgres<'q>(
    query: sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    bind: &'q Bind,
) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments> {
    match bind {
        Bind::NullI64 => query.bind(None::<i64>),
        Bind::NullText => query.bind(None::<String>),
        Bind::NullDate => query.bind(None::<NaiveDateTime>),
        Bind::NullF64 => query.bind(None::<f64>),
        Bind::I64(v) => query.bind(*v),
        Bind::F64(v) => query.bind(*v),
        Bind::Bool(v) => query.bind(*v),
        Bind::Text(v) => query.bind(v.clone()),
        Bind::Bytes(v) => query.bind(v.clone()),
        Bind::Date(v) => query.bind(*v),
    }
}

/// Rewrite portable `?` placeholders to PostgreSQL `$1`, `$2`, ...
/// Literal `?` inside single-quoted strings are preserved.
pub fn rewrite_placeholders(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len() + 16);
    let mut in_single = false;
    let mut param = 0usize;
    for ch in sql.chars() {
        match ch {
            '\'' => {
                in_single = !in_single;
                out.push(ch);
            }
            '?' if !in_single => {
                param += 1;
                out.push('$');
                out.push_str(&param.to_string());
            }
            _ => out.push(ch),
        }
    }
    out
}

pub fn row_to_json_sqlite(row: &sqlx::sqlite::SqliteRow) -> Value {
    let mut map = Map::with_capacity(row.len());
    for (index, column) in row.columns().iter().enumerate() {
        let name = column.name().to_string();
        let value = if let Ok(v) = row.try_get::<Option<i64>, _>(index) {
            v.map(Value::from).unwrap_or(Value::Null)
        } else if let Ok(v) = row.try_get::<Option<f64>, _>(index) {
            v.and_then(serde_json::Number::from_f64)
                .map(Value::Number)
                .unwrap_or(Value::Null)
        } else if let Ok(v) = row.try_get::<Option<bool>, _>(index) {
            v.map(Value::Bool).unwrap_or(Value::Null)
        } else if let Ok(v) = row.try_get::<Option<String>, _>(index) {
            v.map(|text| {
                Value::String(if is_datetime_column(&name) {
                    normalize_datetime_text(&text).unwrap_or(text)
                } else {
                    text
                })
            })
            .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        map.insert(name, value);
    }
    Value::Object(map)
}

fn is_datetime_column(name: &str) -> bool {
    matches!(
        name,
        "date"
            | "edit_date"
            | "deleted_at"
            | "created_at"
            | "updated_at"
            | "seen_at"
            | "captured_at"
            | "observed_at"
            | "requested_at"
            | "completed_at"
            | "download_date"
            | "first_seen"
            | "expires_at"
            | "last_used_at"
            | "last_sync_date"
            | "account_deleted_at"
            | "full_sync_completed_at"
            | "job_stored_at"
    ) || name.ends_with("_date")
        || name.ends_with("_at")
}

/// SQLite stores DATETIME columns as TEXT. Rewrite one into Python's
/// `isoformat()` shape when it is a timestamp, leaving ordinary text alone.
pub fn normalize_datetime_text(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let looks_like_date = text.len() >= 10
        && bytes.get(4) == Some(&b'-')
        && bytes.get(7) == Some(&b'-')
        && bytes[0..4].iter().all(u8::is_ascii_digit);
    if !looks_like_date {
        return None;
    }
    crate::util::parse_naive(text).map(|dt| crate::util::format_naive(&dt))
}

pub fn row_to_json_postgres(row: &PgRow) -> Value {
    let mut map = Map::with_capacity(row.len());
    for (index, column) in row.columns().iter().enumerate() {
        let name = column.name().to_string();
        let value = if let Ok(v) = row.try_get::<Option<NaiveDateTime>, _>(index) {
            v.map(|d| Value::String(crate::util::format_naive(&d)))
                .unwrap_or(Value::Null)
        } else if let Ok(v) = row.try_get::<Option<DateTime<Utc>>, _>(index) {
            v.map(|d| Value::String(crate::util::format_naive(&d.naive_utc())))
                .unwrap_or(Value::Null)
        } else if let Ok(v) = row.try_get::<Option<i64>, _>(index) {
            v.map(Value::from).unwrap_or(Value::Null)
        } else if let Ok(v) = row.try_get::<Option<i32>, _>(index) {
            v.map(|n| Value::from(n as i64)).unwrap_or(Value::Null)
        } else if let Ok(v) = row.try_get::<Option<f64>, _>(index) {
            v.and_then(serde_json::Number::from_f64)
                .map(Value::Number)
                .unwrap_or(Value::Null)
        } else if let Ok(v) = row.try_get::<Option<bool>, _>(index) {
            v.map(Value::Bool).unwrap_or(Value::Null)
        } else if let Ok(v) = row.try_get::<Option<String>, _>(index) {
            v.map(|text| Value::String(normalize_datetime_text(&text).unwrap_or(text)))
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        map.insert(name, value);
    }
    Value::Object(map)
}

fn safe_display_url(url: &str) -> String {
    if url.starts_with("postgres://") {
        if let Some((prefix, rest)) = url.split_once('@') {
            let user = prefix
                .trim_start_matches("postgres://")
                .split(':')
                .next()
                .unwrap_or("");
            return format!("postgres://{user}:***@{rest}");
        }
    }
    if url.starts_with("sqlite") {
        let path = url
            .trim_start_matches("sqlite://")
            .split('?')
            .next()
            .unwrap_or("");
        return format!("sqlite+aiosqlite:///{path}");
    }
    url.to_string()
}

pub fn database_url() -> String {
    if let Some(url) = std::env::var("DATABASE_URL").ok().filter(|v| !v.is_empty()) {
        return normalize_url(&url);
    }
    let db_type = crate::util::env_str("DB_TYPE", "sqlite").to_lowercase();
    if db_type == "postgresql" || db_type == "postgres" {
        let host = crate::util::env_str("POSTGRES_HOST", "localhost");
        let port = crate::util::env_str("POSTGRES_PORT", "5432");
        let user =
            urlencoding::encode(&crate::util::env_str("POSTGRES_USER", "telegram")).into_owned();
        let password =
            urlencoding::encode(&crate::util::env_str("POSTGRES_PASSWORD", "")).into_owned();
        let database = crate::util::env_str("POSTGRES_DB", "telegram_backup");
        return format!("postgres://{user}:{password}@{host}:{port}/{database}");
    }
    let path = crate::util::database_path();
    format!("sqlite://{}", path.to_string_lossy())
}

fn normalize_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("sqlite+aiosqlite://") {
        return format!("sqlite://{rest}");
    }
    if let Some(rest) = url.strip_prefix("postgresql+asyncpg://") {
        return format!("postgres://{rest}");
    }
    if let Some(rest) = url.strip_prefix("postgresql://") {
        return format!("postgres://{rest}");
    }
    url.to_string()
}

pub fn json_str(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

pub fn json_i64(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
    })
}

pub fn json_bool(value: &Value, key: &str) -> bool {
    value
        .get(key)
        .map(|v| v.as_bool().unwrap_or_else(|| v.as_i64().unwrap_or(0) != 0))
        .unwrap_or(false)
}

pub fn json_date(value: &Value, key: &str) -> Option<NaiveDateTime> {
    value
        .get(key)
        .and_then(Value::as_str)
        .and_then(crate::util::parse_naive)
}

pub fn ensure_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("creating {}", path.display()))
}

/// True for the SQL error both backends raise when the requested table is gone.
fn is_undefined_table(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<sqlx::Error>() {
        Some(sqlx::Error::Database(database)) => {
            database.code().is_some_and(|code| code == "42P01")
                || database.message().contains("no such table")
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_normalization_handles_python_drivers() {
        assert_eq!(normalize_url("sqlite+aiosqlite:///x.db"), "sqlite:///x.db");
        assert_eq!(
            normalize_url("postgresql+asyncpg://u:p@h/db"),
            "postgres://u:p@h/db"
        );
    }

    #[test]
    fn placeholders_rewrite_outside_strings() {
        assert_eq!(
            rewrite_placeholders("SELECT a FROM t WHERE x = ? AND y = '?' AND z = ?"),
            "SELECT a FROM t WHERE x = $1 AND y = '?' AND z = $2"
        );
    }

    #[test]
    fn database_timeout_matches_pythons_busy_timeout_rules() {
        use std::time::Duration;
        assert_eq!(database_timeout_from(None), Duration::from_millis(60_000));
        for invalid in ["garbage", "nan", "inf", "0", "-5"] {
            assert_eq!(
                database_timeout_from(Some(invalid)),
                Duration::from_millis(60_000),
                "{invalid} must fall back to the 60 s default"
            );
        }
        assert_eq!(
            database_timeout_from(Some("0.5")),
            Duration::from_millis(500)
        );
        assert_eq!(
            database_timeout_from(Some("0.0001")),
            Duration::from_millis(1)
        );
    }

    #[test]
    fn sqlite_pool_max_defaults_falls_back_and_clamps() {
        assert_eq!(sqlite_pool_max_from(None), SQLITE_POOL_MAX_CONNECTIONS);
        for invalid in ["garbage", "0", "-5", "", "3.5"] {
            assert_eq!(
                sqlite_pool_max_from(Some(invalid)),
                SQLITE_POOL_MAX_CONNECTIONS,
                "{invalid} must fall back to the default"
            );
        }
        assert_eq!(sqlite_pool_max_from(Some("1")), 1);
        assert_eq!(sqlite_pool_max_from(Some("2")), 2);
        assert_eq!(sqlite_pool_max_from(Some("4")), 4);
        assert_eq!(
            sqlite_pool_max_from(Some("999")),
            SQLITE_POOL_MAX_CONNECTIONS_LIMIT
        );
    }

    #[test]
    fn sqlite_cache_kib_defaults_falls_back_and_clamps() {
        assert_eq!(sqlite_cache_size_kib_from(None), SQLITE_CACHE_SIZE_KIB);
        for invalid in ["garbage", "0", "-5", "", "16000.5"] {
            assert_eq!(
                sqlite_cache_size_kib_from(Some(invalid)),
                SQLITE_CACHE_SIZE_KIB,
                "{invalid} must fall back to the default"
            );
        }
        assert_eq!(sqlite_cache_size_kib_from(Some("8000")), 8_000);
        assert_eq!(
            sqlite_cache_size_kib_from(Some("999")),
            SQLITE_CACHE_SIZE_KIB_MIN
        );
        assert_eq!(
            sqlite_cache_size_kib_from(Some("64001")),
            SQLITE_CACHE_SIZE_KIB_MAX
        );
    }

    #[tokio::test]
    async fn every_pooled_sqlite_connection_gets_the_python_pragmas() {
        let dir = tempfile::tempdir().expect("tempdir");
        let url = format!("sqlite://{}", dir.path().join("pool.db").display());
        let options =
            sqlite_connect_options_with_cache(&url, SQLITE_CACHE_SIZE_KIB).expect("options");
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .min_connections(2)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .connect_with(options)
            .await
            .expect("pool");

        // Two connections are open before the test queries them; holding the
        // first while acquiring the second proves the connect options apply to
        // every pooled connection. The old one-off `PRAGMA` statements only
        // reached whichever connection the pool handed out, leaving the rest on
        // SQLite's synchronous=FULL default.
        let mut first = pool.acquire().await.expect("first connection");
        let mut second = pool.acquire().await.expect("second connection");

        for connection in [&mut first, &mut second] {
            let row = sqlx::query("PRAGMA synchronous")
                .fetch_one(&mut **connection)
                .await
                .expect("PRAGMA synchronous");
            assert_eq!(row.try_get::<i64, _>(0).unwrap(), 1, "NORMAL (1) expected");

            let row = sqlx::query("PRAGMA cache_size")
                .fetch_one(&mut **connection)
                .await
                .expect("PRAGMA cache_size");
            assert_eq!(
                row.try_get::<i64, _>(0).unwrap(),
                -SQLITE_CACHE_SIZE_KIB,
                "the configured per-connection cache",
            );

            let row = sqlx::query("PRAGMA busy_timeout")
                .fetch_one(&mut **connection)
                .await
                .expect("PRAGMA busy_timeout");
            assert_eq!(
                row.try_get::<i64, _>(0).unwrap(),
                database_timeout().as_millis() as i64
            );

            let row = sqlx::query("PRAGMA journal_mode")
                .fetch_one(&mut **connection)
                .await
                .expect("PRAGMA journal_mode");
            assert_eq!(row.try_get::<String, _>(0).unwrap().to_lowercase(), "wal");
        }

        drop(first);
        drop(second);
        pool.close().await;
    }
}
