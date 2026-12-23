//! One dedicated connection per archive. Only fixed schema names and typed
//! numeric IDs enter SQL fragments. Row values and lookup strings are bound.
use std::{path::PathBuf, time::Duration};

use futures_util::{StreamExt, TryStreamExt, stream::BoxStream};
use serde_json::Value;
use sqlx::{
    AssertSqlSafe, Column, ConnectOptions, Connection, PgConnection, QueryBuilder, Row, Sqlite,
    SqliteConnection, TypeInfo, ValueRef,
    postgres::{PgConnectOptions, PgRow},
    sqlite::{SqliteConnectOptions, SqliteRow},
};

use crate::{MergeError, Result, refused};
use ta_db::clean;

pub(crate) type Record = serde_json::Map<String, Value>;
pub(crate) const BATCH: usize = 1000;

pub(crate) enum Location {
    File(PathBuf),
    Postgres(Box<PgConnectOptions>),
}

// Match the caller's access, including group membership and ACLs.
// Do not probe by creating a file next to a read-only source.
fn writable_folder(path: &std::path::Path) -> Result<bool> {
    #[cfg(unix)]
    {
        use rustix::fs::{Access, access};
        Ok(access(path, Access::WRITE_OK).is_ok())
    }
    #[cfg(not(unix))]
    {
        Ok(!path.metadata()?.permissions().readonly())
    }
}

impl Location {
    pub fn parse(input: &str) -> Result<Self> {
        let file = |path: &str| Ok(Self::File(std::path::absolute(path)?));
        let Some((scheme, rest)) = input.split_once("://") else {
            return file(input);
        };
        match scheme.split('+').next() {
            Some("sqlite") => {
                // SQLAlchemy uses three slashes for a relative file, four for absolute.
                let path = rest.strip_prefix('/').unwrap_or(rest);
                file(path.split('?').next().unwrap_or_default())
            }
            Some("postgres" | "postgresql") => {
                // The archive's own parser: asyncpg's ssl= becomes sslmode=,
                // and keys SQLx does not read are dropped before SQLx could
                // log their values.
                let options =
                    ta_db::postgres_options(&format!("postgresql://{rest}")).map_err(|error| {
                        match error {
                            ta_db::Error::InvalidSsl | ta_db::Error::AmbiguousUrl => {
                                refused(error.to_string())
                            }
                            _ => MergeError::Database,
                        }
                    })?;
                Ok(Self::Postgres(Box::new(options)))
            }
            _ => Err(refused("only SQLite and PostgreSQL archives can be merged")),
        }
    }

    pub fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::File(a), Self::File(b)) => {
                // A hard link has a distinct canonical name and a separate WAL path,
                // but opening it for writes would still modify the source database.
                #[cfg(unix)]
                if let (Ok(left), Ok(right)) = (a.metadata(), b.metadata()) {
                    use std::os::unix::fs::MetadataExt;
                    return (left.dev(), left.ino()) == (right.dev(), right.ino());
                }
                a == b || matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
            }
            (Self::Postgres(a), Self::Postgres(b)) => {
                // Two socket directories are two servers. A socket against a
                // TCP host stays the same: it may be the same local server.
                let server = match (a.get_socket(), b.get_socket()) {
                    (Some(a), Some(b)) => a == b,
                    _ => a.get_host().eq_ignore_ascii_case(b.get_host()),
                };
                server && a.get_port() == b.get_port() && a.get_database() == b.get_database()
            }
            _ => false,
        }
    }

    pub async fn open(self, source: bool) -> Result<Db> {
        self.open_with_timeout(source, Duration::from_secs(60))
            .await
    }

    async fn open_with_timeout(self, source: bool, timeout: Duration) -> Result<Db> {
        match self {
            Self::File(path) => {
                if !path.is_file() {
                    let side = if source { "source" } else { "target" };
                    return Err(refused(format!("the {side} database file does not exist")));
                }
                let path = path.canonicalize()?;
                let mut options = SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(false)
                    .foreign_keys(false)
                    .busy_timeout(timeout)
                    .disable_statement_logging();
                if source {
                    let mut wal = path.as_os_str().to_owned();
                    wal.push("-wal");
                    let live = match std::fs::metadata(wal) {
                        Ok(meta) => meta.len() > 0,
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                        Err(e) => return Err(e.into()),
                    };
                    if live && !writable_folder(path.parent().ok_or(MergeError::File)?)? {
                        return Err(refused(
                            "the source database has changes still in its -wal file and its folder is read-only. Copy both to a writable folder or stop the source install first",
                        ));
                    }
                    options = options.read_only(true).immutable(!live);
                }
                let mut conn = options.connect().await?;
                if source {
                    sqlx::query("BEGIN").execute(&mut conn).await?;
                } else {
                    sqlx::query("BEGIN IMMEDIATE").execute(&mut conn).await.map_err(|_| {
                        refused("another process is writing to the target database. Stop the target install first")
                    })?;
                }
                Ok(Db::Sqlite(conn))
            }
            Self::Postgres(options) => {
                let mut conn = options.disable_statement_logging().connect().await?;
                let begin = if source {
                    "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY"
                } else {
                    "BEGIN"
                };
                sqlx::query(begin).execute(&mut conn).await?;
                Ok(Db::Postgres(conn))
            }
        }
    }
}

pub(crate) enum Db {
    Sqlite(SqliteConnection),
    Postgres(PgConnection),
}

fn sqlite_record(row: SqliteRow) -> Result<Record> {
    let mut fields = Record::new();
    for (i, col) in row.columns().iter().enumerate() {
        let raw = row.try_get_raw(i)?;
        let value = if raw.is_null() {
            Value::Null
        } else {
            match raw.type_info().name() {
                "INTEGER" | "BOOLEAN" => Value::from(row.try_get_unchecked::<i64, _>(i)?),
                "REAL" => Value::from(row.try_get::<f64, _>(i)?),
                "TEXT" | "DATETIME" | "DATE" => Value::from(row.try_get_unchecked::<String, _>(i)?),
                _ => return Err(MergeError::Database),
            }
        };
        fields.insert(col.name().to_owned(), value);
    }
    Ok(fields)
}

fn pg_record(row: PgRow) -> Result<Record> {
    let mut fields = Record::new();
    for (i, col) in row.columns().iter().enumerate() {
        // FTS columns are generated by the target.
        if col.name() == "text_search" {
            continue;
        }
        let value = if row.try_get_raw(i)?.is_null() {
            Value::Null
        } else {
            match col.type_info().name() {
                "INT4" => Value::from(row.try_get::<i32, _>(i)?),
                "INT8" => Value::from(row.try_get::<i64, _>(i)?),
                "FLOAT8" => Value::from(row.try_get::<f64, _>(i)?),
                "BOOL" => Value::from(row.try_get::<bool, _>(i)?),
                "TIMESTAMP" => Value::from(
                    row.try_get::<chrono::NaiveDateTime, _>(i)?
                        .format("%Y-%m-%d %H:%M:%S%.6f")
                        .to_string(),
                ),
                _ => Value::from(row.try_get::<String, _>(i)?),
            }
        };
        fields.insert(col.name().to_owned(), value);
    }
    Ok(fields)
}

fn rejected(table: &str) -> MergeError {
    refused(format!(
        "the target database rejected a {table} row. Nothing was written to the target database"
    ))
}

/// The rows as a PostgreSQL table can hold them, by its own column types.
async fn storable(c: &mut PgConnection, table: &str, rows: &[Record]) -> Result<Vec<Record>> {
    let columns: Vec<(String, String, Option<i32>, bool)> = sqlx::query_as(
        "SELECT column_name::text,data_type::text,character_maximum_length::int4,is_nullable='YES'
         FROM information_schema.columns WHERE table_schema=current_schema() AND table_name=$1",
    )
    .bind(table)
    .fetch_all(&mut *c)
    .await?;
    let mut rows = rows.to_vec();
    for row in &mut rows {
        for (column, kind, limit, nullable) in &columns {
            let limit = limit.map_or(usize::MAX, |n| n as usize);
            match row.get_mut(column) {
                // These say WHAT a row is, and a grant names chats and folders by
                // their ref: never changed. PostgreSQL refuses a value that does
                // not fit, but cuts spaces at its end without an error.
                Some(value)
                    if matches!(column.as_str(), "id" | "ref" | "key")
                        || column.ends_with("_id") =>
                {
                    if value.as_str().is_some_and(|s| s.chars().count() > limit) {
                        return Err(rejected(table));
                    }
                }
                Some(Value::String(s))
                    if ["raw_data", "entities", "rich_message", "payload"]
                        .contains(&column.as_str()) =>
                {
                    *s = clean::json_text(true, s).into_owned();
                }
                Some(Value::String(s)) if kind.starts_with("char") || kind == "text" => {
                    clean::fix(true, s, limit);
                }
                Some(value) if !value.is_null() && ["integer", "bigint"].contains(&&**kind) => {
                    let highest = if kind == "integer" {
                        i32::MAX.into()
                    } else {
                        i64::MAX
                    };
                    let highest = i128::from(highest);
                    let float = |v: &Value| v.as_f64().map(|n| n.round_ties_even() as i128);
                    let number = value.as_i64().map(i128::from).or(float(value));
                    let held = number.unwrap_or(0).clamp(-highest - 1, highest);
                    // Unknown rather than a false number, where the column allows it.
                    *value = match number == Some(held) || !nullable {
                        true => (held as i64).into(),
                        false => Value::Null,
                    };
                }
                _ => {}
            }
        }
        // Only these two tables have a search column.
        if matches!(table, "messages" | "media_transcripts")
            && let Some(Value::String(text)) = row.get_mut("text")
        {
            clean::fit(c, text).await?;
        }
    }
    Ok(rows)
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl Db {
    pub async fn finish(self, commit: bool) -> Result<()> {
        let end = if commit { "COMMIT" } else { "ROLLBACK" };
        match self {
            Self::Sqlite(mut c) => {
                sqlx::query(end).execute(&mut c).await?;
                // A failed disconnect cannot undo an acknowledged COMMIT.
                let _ = c.close().await;
            }
            Self::Postgres(mut c) => {
                sqlx::query(end).execute(&mut c).await?;
                // A failed disconnect cannot undo an acknowledged COMMIT.
                let _ = c.close().await;
            }
        }
        Ok(())
    }

    pub fn stream(&mut self, sql: String) -> BoxStream<'_, Result<Record>> {
        match self {
            Self::Sqlite(c) => sqlx::query(AssertSqlSafe(sql))
                .fetch(c)
                .map(|row| sqlite_record(row?))
                .boxed(),
            Self::Postgres(c) => sqlx::query(AssertSqlSafe(sql))
                .fetch(c)
                .map(|row| pg_record(row?))
                .boxed(),
        }
    }

    pub async fn rows(&mut self, sql: impl Into<String>) -> Result<Vec<Record>> {
        self.stream(sql.into()).try_collect().await
    }

    pub async fn strings(&mut self, sql: String, args: &[&str]) -> Result<Vec<Option<String>>> {
        macro_rules! fetch {
            ($c:expr) => {{
                let mut query = sqlx::query_scalar(AssertSqlSafe(sql));
                for arg in args {
                    query = query.bind(*arg);
                }
                Ok(query.fetch_all($c).await?)
            }};
        }
        match self {
            Self::Sqlite(c) => fetch!(c),
            Self::Postgres(c) => fetch!(c),
        }
    }

    /// Serialize a PostgreSQL target with other merges and account claims
    /// before the owner check, as BEGIN IMMEDIATE does for SQLite. Call only
    /// after the revision check: an older archive may have no accounts table.
    pub async fn lock_accounts(&mut self) -> Result<()> {
        if let Self::Postgres(c) = self {
            sqlx::query("LOCK TABLE accounts IN SHARE ROW EXCLUSIVE MODE")
                .execute(c)
                .await?;
        }
        Ok(())
    }

    pub async fn execute(&mut self, sql: String) -> Result<()> {
        match self {
            Self::Sqlite(c) => sqlx::query(AssertSqlSafe(sql)).execute(c).await.map(|_| ()),
            Self::Postgres(c) => sqlx::query(AssertSqlSafe(sql)).execute(c).await.map(|_| ()),
        }?;
        Ok(())
    }

    pub async fn number(&mut self, sql: impl Into<String>) -> Result<i64> {
        let row = self
            .stream(sql.into())
            .try_next()
            .await?
            .ok_or(MergeError::Database)?;
        row.values()
            .next()
            .and_then(Value::as_i64)
            .ok_or(MergeError::Database)
    }

    pub async fn revision(&mut self) -> Result<String> {
        let exists = match self {
            Self::Sqlite(_) => {
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='alembic_version'"
            }
            Self::Postgres(_) => "SELECT count(*) WHERE to_regclass('alembic_version') IS NOT NULL",
        };
        if self.number(exists).await? != 0 {
            let revisions = self
                .strings(
                    "SELECT version_num FROM alembic_version LIMIT 2".into(),
                    &[],
                )
                .await?;
            if let [Some(rev)] = revisions.as_slice()
                && rev.len() == 3
                && rev.bytes().all(|b| b.is_ascii_digit())
            {
                return Ok(rev.clone());
            }
        }
        Ok("none".into())
    }

    /// A batch always belongs to one table and has the same projection.
    /// Transcripts need a generated ID immediately, so arrive one at a time.
    pub async fn insert(&mut self, table: &'static str, rows: &[Record]) -> Result<Option<i64>> {
        let Some(first) = rows.first() else {
            return Ok(None);
        };
        let columns = first.keys().map(|k| quote(k)).collect::<Vec<_>>().join(",");
        let prefix = format!("INSERT INTO {table} ({columns}) ");
        let returning = table == "media_transcripts";
        let result = match self {
            Self::Sqlite(c) => {
                let mut query = QueryBuilder::<Sqlite>::new(prefix);
                query.push_values(rows, |mut b, row| {
                    for key in first.keys() {
                        match &row[key] {
                            Value::String(s) => b.push_bind(s.as_str()),
                            Value::Bool(v) => b.push_bind(*v),
                            Value::Number(n) if n.is_i64() => b.push_bind(n.as_i64()),
                            Value::Number(n) => b.push_bind(n.as_f64()),
                            _ => b.push_bind(Option::<i64>::None),
                        };
                    }
                });
                query
                    .build()
                    .execute(c)
                    .await
                    .map(|r| returning.then(|| r.last_insert_rowid()))
            }
            Self::Postgres(c) => {
                // Let the destination composite type convert dates, booleans,
                // and integer widths. Omitted IDs retain their sequence defaults.
                let sql = format!(
                    "{prefix}SELECT {columns} FROM json_populate_recordset(NULL::{table}, $1::json)"
                );
                let rows = storable(c, table, rows).await?;
                let json = serde_json::to_string(&rows).map_err(|_| MergeError::Database)?;
                if returning {
                    sqlx::query_scalar(AssertSqlSafe(format!("{sql} RETURNING id::bigint")))
                        .bind(json)
                        .fetch_one(c)
                        .await
                        .map(Some)
                } else {
                    sqlx::query(AssertSqlSafe(sql))
                        .bind(json)
                        .execute(c)
                        .await
                        .map(|_| None)
                }
            }
        };
        result.map_err(|err| {
            if matches!(err, sqlx::Error::Database(_)) {
                rejected(table)
            } else {
                MergeError::Database
            }
        })
    }

    pub async fn resync(&mut self, table: &'static str) -> Result<()> {
        let Self::Postgres(c) = self else {
            return Ok(());
        };
        let sequence: Option<String> =
            sqlx::query_scalar("SELECT pg_get_serial_sequence($1, 'id')")
                .bind(table)
                .fetch_one(&mut *c)
                .await?;
        let Some(sequence) = sequence else {
            return Ok(());
        };
        // pg_get_serial_sequence returns a schema-qualified, SQL-quoted name.
        let sql = format!(
            "SELECT last_value, is_called, (SELECT COALESCE(MAX(id), 0)::bigint FROM {table}) FROM {sequence}"
        );
        let (last, called, floor): (i64, bool, i64) = sqlx::query_as(AssertSqlSafe(sql))
            .fetch_one(&mut *c)
            .await?;
        if sequence_needs_advance(last, called, floor) {
            sqlx::query("SELECT setval($1::regclass, $2)")
                .bind(sequence)
                .bind(floor)
                .execute(c)
                .await?;
        }
        Ok(())
    }
}

pub(crate) fn int(row: &Record, key: &str) -> Result<i64> {
    row.get(key)
        .and_then(Value::as_i64)
        .ok_or(MergeError::Database)
}

pub(crate) fn ids(values: impl IntoIterator<Item = i64>) -> String {
    values
        .into_iter()
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

fn sequence_needs_advance(last: i64, called: bool, floor: i64) -> bool {
    last < floor || (last == floor && !called)
}

#[cfg(test)]
mod tests {
    use super::*;

    // SQLx logs a URL key it does not read, with its value, once a logger
    // is set. Only this test sets one in this binary.
    #[test]
    fn a_postgres_url_keeps_tls_and_logs_no_unknown_value() {
        use sqlx::postgres::PgSslMode;
        use std::str::FromStr;
        static RECORDS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        struct Capture;
        impl log::Log for Capture {
            fn enabled(&self, _: &log::Metadata) -> bool {
                true
            }
            fn log(&self, record: &log::Record) {
                let line = format!("{} {}", record.target(), record.args());
                RECORDS.lock().unwrap_or_else(|e| e.into_inner()).push(line);
            }
            fn flush(&self) {}
        }
        log::set_logger(&Capture).unwrap();
        log::set_max_level(log::LevelFilter::Trace);
        let seen = |text: &str| {
            RECORDS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|r| r.contains(text))
        };
        // Positive control: SQLx's own parser does reach the logger.
        let _ = PgConnectOptions::from_str("postgresql://u@db.invalid/a?control-key=control-value");
        assert!(seen("control-value"));
        let secret = format!("pw-{}", std::process::id());
        let url = format!("postgresql+asyncpg://u@db.invalid/a?ssl=require&sslpassword={secret}");
        let Location::Postgres(options) = Location::parse(&url).unwrap() else {
            panic!("not PostgreSQL")
        };
        assert!(matches!(options.get_ssl_mode(), PgSslMode::Require));
        assert!(!seen(&secret));
        assert!(matches!(
            Location::parse("postgresql://u@db.invalid/a?ssl=true"),
            Err(MergeError::Refused(_))
        ));
    }

    #[test]
    fn socket_directories_tell_postgres_servers_apart() {
        let same = |a: &str, b: &str| {
            Location::parse(a)
                .unwrap()
                .same(&Location::parse(b).unwrap())
        };
        let a = "postgresql://role@/archive?host=%2Ftmp%2Fa";
        assert!(!same(a, "postgresql://role@/archive?host=%2Ftmp%2Fb"));
        assert!(same(a, "postgresql://other@/archive?host=%2Ftmp%2Fa"));
        assert!(same(a, "postgresql://role@localhost/archive"));
        assert!(!same(a, "postgresql://role@/other?host=%2Ftmp%2Fa"));
    }

    #[test]
    fn sequences_never_move_backwards() {
        assert!(sequence_needs_advance(2, true, 3));
        assert!(sequence_needs_advance(3, false, 3));
        assert!(!sequence_needs_advance(3, true, 3));
        assert!(!sequence_needs_advance(4, false, 3));
    }

    #[tokio::test]
    async fn another_writer_is_refused_before_preflight() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("target.db");
        std::fs::File::create(&path).unwrap();
        let writer = Location::File(path.clone()).open(false).await.unwrap();
        let second = Location::File(path)
            .open_with_timeout(false, Duration::from_millis(10))
            .await;
        assert!(
            matches!(second,Err(MergeError::Refused(msg)) if msg.contains("another process is writing"))
        );
        writer.finish(false).await.unwrap();
    }
}
