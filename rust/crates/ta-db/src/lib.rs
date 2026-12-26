//! SQLx access to Python Archive-TG databases. Opening and schema
//! inspection never run migrations. Call [Database::migrate] explicitly.

mod begin;
pub mod clean;
mod connect;
mod counters;
mod identity;
mod iso;
mod legacy;
mod migrate;
mod profile;
mod schema;
mod settings;
mod share;
mod stamp;
mod startup;
mod viewer;
#[doc(hidden)]
pub mod viewer_log;

pub use begin::{STOPPING, begin_write};
pub use connect::safe_database_location;
pub use connect::{
    MigrationStatus, connect, postgres_options, read_migration_status, read_stamp, sqlite_in_memory,
};
pub use identity::record_staged_sqlite;
pub use iso::parse_iso;
pub use migrate::{
    HEAD, Migrated, MissingRights, OPTIONAL_INDEXES, POSTGRES_CHANGE_INDEXES, Progress, migrate,
    migrate_report, migrate_report_with_progress,
};
pub use profile::SenderProfile;
pub use schema::Capabilities;
pub use settings::{literal_sqlite_name, sqlite_url};
pub use share::{
    Claimant, Collision, PushOwner, PushStore, lock_name, purge_channels, purge_channels_many,
    push_owner, share_link_name, share_username,
};
use sqlx::{PgPool, SqlitePool};
pub use stamp::Stamp;
pub use startup::{optional_viewer_startup, viewer_startup};
pub use viewer::{AvatarPhotos, SenderSource, check_display_chat_ids, normalize_display_chat_ids};

#[derive(Clone, Debug)]
pub enum Database {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

impl Database {
    pub async fn connect(url: &str) -> Result<Self> {
        connect(url).await
    }

    /// Open an explicitly selected database using a resolved SQLite timeout.
    pub async fn connect_with_timeout(url: &str, seconds: f64) -> Result<Self> {
        connect::with_timeout(url, seconds).await
    }

    pub async fn migrate(&self) -> Result<()> {
        migrate(self).await
    }

    /// [Database::migrate], and report what it had to leave undone.
    pub async fn migrate_report(&self) -> Result<Migrated> {
        migrate_report(self).await
    }

    /// [Database::migrate_report], with SQLite and PostgreSQL index progress.
    /// See [migrate_report_with_progress].
    pub async fn migrate_report_with_progress(
        &self,
        progress: impl FnMut() + Send + 'static,
    ) -> Result<Migrated> {
        migrate_report_with_progress(self, Some(Box::new(progress))).await
    }

    pub fn is_postgres(&self) -> bool {
        matches!(self, Self::Postgres(_))
    }

    pub async fn close(&self) {
        match self {
            Self::Sqlite(pool) => pool.close().await,
            Self::Postgres(pool) => pool.close().await,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// Driver messages can contain connection details or archive values. Keep
/// both Display and Debug safe to log, including on constraint failures.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    #[error("invalid archive database URL")]
    InvalidUrl,
    #[error("unsupported DB_TYPE '{0}'. Set DB_TYPE to sqlite or postgresql, or set DATABASE_URL.")]
    InvalidDbType(String),
    #[error(
        "ambiguous archive database URL: it reads both as a host with a query and as a login on another host. Percent-encode the user name and password: ? as %3F and @ as %40"
    )]
    AmbiguousUrl,
    #[error(
        "unsupported or conflicting ssl setting in the archive database URL: use one of disable, allow, prefer, require, verify-ca or verify-full"
    )]
    InvalidSsl,
    #[error("could not open archive database")]
    Open,
    #[error("file is not a database")]
    NotDatabase,
    /// `target` is the plain SQLite path, or the PostgreSQL
    /// `user@host:port/database`, never its password or query string.
    /// `cause` is the driver's own text.
    #[error("could not open archive database {target}: {cause}")]
    OpenAt {
        target: String,
        cause: String,
        // Preserve the type without making callers parse driver text or log the target.
        kind: Box<Error>,
    },
    #[error("archive database operation failed")]
    Postgres(String),
    #[error("archive database operation failed")]
    SqliteAccess(i32),
    #[error("file not found")]
    SqliteNotFound(i32),
    #[error("archive database operation failed")]
    PermissionDenied,
    #[error("archive database operation failed")]
    PoolTimedOut,
    #[error("archive database operation failed")]
    Sql,
    /// SQLite 5, after waiting DATABASE_TIMEOUT.
    #[error(
        "the archive database is busy: another program held its lock longer than DATABASE_TIMEOUT; stop that program or raise DATABASE_TIMEOUT. If a network share cannot provide SQLite locks, move the archive to a local disk or use PostgreSQL."
    )]
    Busy,
    /// SQLite 6: two statements of this program met on one table.
    #[error(
        "an archive database table is locked by another statement in this program; try again, and report it if it repeats"
    )]
    Locked,
    /// SQLite 8. A WAL archive also needs its -wal and -shm files writable:
    /// SQLite gives them the database file's mode when it creates them.
    #[error(
        "the archive database is read-only: let this program write the database file, its -wal and -shm files and its folder, and check that the volume is not mounted read-only"
    )]
    ReadOnly,
    /// SQLite 13.
    #[error("the disk that holds the archive database is full: free some space and try again")]
    Full,
    /// SQLite 5 when the legacy rebuild asks for its exclusive lock. The
    /// rebuild briefly drains its own pool, then tries with busy_timeout=0.
    #[error(
        "the archive upgrade needs the database to itself: stop the viewer and every other program that uses it, then run the upgrade again"
    )]
    UpgradeBusy,
    #[error("{}. This release supports revision {HEAD}. Use the release that wrote this archive, or restore a backup.", describe_revisions(.0))]
    UnknownRevision(Vec<String>),
    #[error("archive upgrade committed, but SQLite connection cleanup failed")]
    CommittedCleanup,
    #[error("unsupported or ambiguous legacy archive")]
    Legacy,
    #[error("cannot verify sufficient free space for the SQLite archive rebuild")]
    RebuildSpace,
    #[error("database does not have the expected archive schema")]
    Incompatible,
    /// PostgreSQL 42501 when v10 adds `chat_folders.ref` at the head. Only
    /// the table's owner can alter it, as 9.x's own Alembic migrations needed.
    #[error(
        "cannot add the folder reference column to chat_folders: the PostgreSQL role is not the table's owner. Run the upgrade once as the role that owns the tables (the one 9.x migrations used). Or run, in this order, GRANT CREATE ON SCHEMA <their schema> TO <this role>, ALTER TABLE chat_folders OWNER TO <this role> and ALTER TABLE media_transcripts OWNER TO <this role>: media_transcripts gets a new index"
    )]
    FolderRefNotOwner,
    /// A PostgreSQL archive below the head, with tables from other schemas
    /// on its search_path. v10 never spreads an upgrade over two schemas.
    #[error(
        "this archive needs an upgrade, but its PostgreSQL search_path also shows tables in other schemas: {0}. Upgrade it with Telegram Archive 9.14.2 first, then start v10"
    )]
    OtherSchemas(String),
    /// Tables or views of the user, none of an extension.
    #[error(
        "the PostgreSQL database also holds {0}. For a new archive, use an empty database. If these are tables of an archive, restore a complete backup of it. Upgrade an 8.x archive with Telegram Archive 9.14.2 first, then start v10"
    )]
    Foreign(String),
}

fn describe_revisions(stamps: &[String]) -> String {
    // Revision text comes from the archive. Keep control characters out of logs.
    let show = |stamp: &String| stamp.escape_debug().to_string();
    match stamps {
        [stamp] => format!("The archive is at schema revision {}", show(stamp)),
        _ => format!(
            "The archive has multiple schema revisions ({})",
            stamps.iter().map(show).collect::<Vec<_>>().join(", ")
        ),
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        if let Some(code) = sqlite_code(&error) {
            return Self::sqlite_failure(code);
        }
        match error {
            sqlx::Error::PoolTimedOut => Self::PoolTimedOut,
            sqlx::Error::Database(e)
                if e.try_downcast_ref::<sqlx::postgres::PgDatabaseError>()
                    .is_some() =>
            {
                Self::Postgres(e.code().unwrap_or_default().into_owned())
            }
            sqlx::Error::Io(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                Self::PermissionDenied
            }
            _ => Self::Sql,
        }
    }
}

impl Error {
    fn sqlite_failure(code: i32) -> Self {
        match code & 0xff {
            3 | 14 => Self::SqliteAccess(code),
            _ => Self::sqlite(code).unwrap_or(Self::Sql),
        }
    }

    /// The advice for a SQLite result code, extended or primary.
    fn sqlite(code: i32) -> Option<Self> {
        match code & 0xff {
            5 => Some(Self::Busy),
            6 => Some(Self::Locked),
            8 => Some(Self::ReadOnly),
            13 => Some(Self::Full),
            _ => None,
        }
    }
}

/// The SQLite result code of a SQLite error, with its extended bits. A
/// PostgreSQL SQLSTATE is not one.
pub fn sqlite_code(error: &sqlx::Error) -> Option<i32> {
    let sqlx::Error::Database(error) = error else {
        return None;
    };
    error.try_downcast_ref::<sqlx::sqlite::SqliteError>()?;
    error.code()?.parse().ok()
}

/// Redacted error cause attached to HTTP 5xx responses for server-side logging.
/// Never carries file paths, chat ids, message text, or query parameters.
#[derive(Clone, Debug)]
pub struct ErrorCause(pub String);

/// Describe a SQLx error by its error class and SQLSTATE code only,
/// without exposing SQL text, parameters, chat ids, or file paths.
pub fn describe_sqlx_error(err: &sqlx::Error) -> String {
    match err {
        sqlx::Error::Database(db) => match db.code() {
            Some(code) => format!("DatabaseError (code {code})"),
            None => "DatabaseError".to_owned(),
        },
        sqlx::Error::Io(io) => format!("IoError ({:?})", io.kind()),
        sqlx::Error::Tls(_) => "TlsError".to_owned(),
        sqlx::Error::PoolTimedOut => "PoolTimedOut".to_owned(),
        sqlx::Error::PoolClosed => "PoolClosed".to_owned(),
        sqlx::Error::RowNotFound => "RowNotFound".to_owned(),
        sqlx::Error::ColumnNotFound(_) => "ColumnNotFound".to_owned(),
        sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_) => "DecodeError".to_owned(),
        sqlx::Error::Protocol(_) => "ProtocolError".to_owned(),
        sqlx::Error::WorkerCrashed => "WorkerCrashed".to_owned(),
        sqlx::Error::Configuration(_) => "ConfigurationError".to_owned(),
        _ => "SqlxError".to_owned(),
    }
}

/// Whether a SQLx error represents a transient database availability or
/// connection failure that should answer HTTP 503 ("Database temporarily
/// unavailable"). Covers transport/pool failures, PostgreSQL connection and
/// shutdown SQLSTATEs (`08*`, `53300`, `57P01`, `57P02`, `57P03`), and SQLite
/// busy/locked/ioerr/cantopen codes (`5`, `6`, `10`, `14`, including extended codes).
pub fn is_unavailable_sqlx_error(err: &sqlx::Error) -> bool {
    if let Some(code) = sqlite_code(err) {
        return matches!(code & 0xff, 5 | 6 | 10 | 14);
    }
    match err {
        sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::WorkerCrashed => true,
        sqlx::Error::Database(db) => db.code().is_some_and(|code| {
            let code = code.as_ref();
            code.starts_with("08") || matches!(code, "53300" | "57P01" | "57P02" | "57P03")
        }),
        _ => false,
    }
}

#[cfg(test)]
mod sqlite_codes {
    use super::Error;

    #[test]
    fn each_sqlite_code_gets_its_own_advice() {
        for (code, error) in [
            (5, Error::Busy),
            (517, Error::Busy),
            (6, Error::Locked),
            (262, Error::Locked),
            (8, Error::ReadOnly),
            (1032, Error::ReadOnly),
            (13, Error::Full),
        ] {
            assert_eq!(Error::sqlite(code), Some(error), "{code}");
        }
        for code in [1, 14, 19, 2067] {
            assert_eq!(Error::sqlite(code), None, "{code}");
        }
    }

    #[tokio::test]
    async fn sqlite_ioerr_is_unavailable_503() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ioerr.db");
        let url = crate::sqlite_url(&path).unwrap();
        let db = crate::Database::connect(&url).await.unwrap();
        let crate::Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let mut conn = pool.acquire().await.unwrap();
        sqlx::query("PRAGMA journal_mode=DELETE")
            .execute(&mut *conn)
            .await
            .unwrap();
        sqlx::query("CREATE TABLE filler (id INTEGER PRIMARY KEY)")
            .execute(&mut *conn)
            .await
            .unwrap();
        // Block rollback-journal creation with a directory of the same name. SQLite
        // returns SQLITE_IOERR (10), and on Windows SQLITE_CANTOPEN (14).
        let expected = if cfg!(windows) { 14 } else { 10 };
        let journal = dir.path().join("ioerr.db-journal");
        std::fs::create_dir(&journal).unwrap();
        let err = sqlx::query("INSERT INTO filler (id) VALUES (1)")
            .execute(&mut *conn)
            .await
            .unwrap_err();
        let code = crate::sqlite_code(&err);
        assert_eq!(
            code.map(|c| c & 0xff),
            Some(expected),
            "expected primary code {expected}, got code={code:?} err={err}"
        );
        assert!(
            crate::is_unavailable_sqlx_error(&err),
            "SQLite code {code:?} must map to 503 unavailable"
        );
    }
}
