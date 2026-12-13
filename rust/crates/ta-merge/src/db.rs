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
                let options = format!("postgresql://{rest}").parse::<PgConnectOptions>()?;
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
                a.get_host().eq_ignore_ascii_case(b.get_host())
                    && a.get_port() == b.get_port()
                    && a.get_database() == b.get_database()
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
                if !source {
                    // Serialize with other merges and account claims before the
                    // owner check, as SQLite's BEGIN IMMEDIATE does.
                    sqlx::query("LOCK TABLE accounts IN SHARE ROW EXCLUSIVE MODE")
                        .execute(&mut conn)
                        .await?;
                }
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
                let json = serde_json::to_string(rows).map_err(|_| MergeError::Database)?;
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
                refused(format!("the target database rejected a {table} row. Nothing was written to the target database"))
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

    #[test]
    fn sequences_never_move_backwards() {
        assert!(sequence_needs_advance(2, true, 3));
        assert!(sequence_needs_advance(3, false, 3));
        assert!(!sequence_needs_advance(3, true, 3));
        assert!(!sequence_needs_advance(4, false, 3));
    }

    #[tokio::test]
    #[ignore = "needs initdb and pg_ctl on PATH"]
    async fn a_postgres_target_locks_accounts_before_any_read() {
        use std::process::Command;
        struct Cluster(tempfile::TempDir);
        impl Drop for Cluster {
            fn drop(&mut self) {
                let _ = Command::new("pg_ctl")
                    .arg("-D")
                    .arg(self.0.path().join("data"))
                    .args(["-m", "immediate", "-w", "stop"])
                    .status();
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let init = Command::new("initdb")
            .arg("-D")
            .arg(&data)
            .args([
                "--no-locale",
                "-E",
                "UTF8",
                "-U",
                "synthetic",
                "-A",
                "trust",
            ])
            .output()
            .unwrap();
        assert!(init.status.success());
        let socket = dir.path().canonicalize().unwrap();
        assert!(
            Command::new("pg_ctl")
                .arg("-D")
                .arg(&data)
                .arg("-l")
                .arg(dir.path().join("server.log"))
                .arg("-o")
                .arg(format!("-c listen_addresses='' -k '{}'", socket.display()))
                .args(["-w", "start"])
                .status()
                .unwrap()
                .success()
        );
        let _cluster = Cluster(dir);
        let url = format!(
            "postgresql://synthetic@localhost/postgres?host={}&sslmode=disable",
            socket.display()
        );
        let mut other = PgConnection::connect(&url).await.unwrap();
        sqlx::query("CREATE TABLE accounts(id INTEGER PRIMARY KEY)")
            .execute(&mut other)
            .await
            .unwrap();
        async fn held(conn: &mut PgConnection) -> Vec<String> {
            sqlx::query_scalar(
                "SELECT mode FROM pg_locks l JOIN pg_class c ON c.oid=l.relation
                WHERE c.relname='accounts' AND l.granted AND l.pid<>pg_backend_pid()",
            )
            .fetch_all(conn)
            .await
            .unwrap()
        }
        let source = Location::parse(&url).unwrap().open(true).await.unwrap();
        assert!(held(&mut other).await.is_empty());
        source.finish(false).await.unwrap();
        let target = Location::parse(&url).unwrap().open(false).await.unwrap();
        assert_eq!(
            held(&mut other).await,
            ["ShareRowExclusiveLock".to_string()]
        );
        target.finish(false).await.unwrap();
        other.close().await.unwrap();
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
