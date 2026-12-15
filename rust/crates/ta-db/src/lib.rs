//! SQLx access to Python Telegram Archive databases. Opening and schema
//! inspection never run migrations. Call [Database::migrate] explicitly.

mod connect;
mod legacy;
mod migrate;
mod schema;
mod settings;
mod share;
mod stamp;
mod viewer;

pub use connect::{connect, postgres_options};
pub use migrate::{HEAD, migrate};
pub use schema::Capabilities;
pub use settings::sqlite_url;
pub use share::{
    Claimant, Collision, PushOwner, PushStore, lock_name, purge_channels, purge_channels_many,
    push_owner, share_link_name, share_username,
};
use sqlx::{PgPool, SqlitePool};
pub use stamp::Stamp;
pub use viewer::AvatarPhotos;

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
    #[error(
        "unsupported ssl value in the archive database URL: use disable, allow, prefer, require, verify-ca or verify-full"
    )]
    InvalidSsl,
    /// `target` is the plain SQLite path, or the PostgreSQL
    /// `user@host:port/database`, never its password or query string.
    #[error("could not open archive database {target}: {cause}")]
    Open { target: String, cause: String },
    #[error("archive database operation failed")]
    Sql,
    #[error("unsupported or ambiguous Alembic revision")]
    UnknownRevision,
    #[error("archive upgrade committed, but SQLite connection cleanup failed")]
    CommittedCleanup,
    #[error("unsupported or ambiguous legacy archive")]
    Legacy,
    #[error("cannot verify sufficient free space for the SQLite archive rebuild")]
    RebuildSpace,
    #[error("database does not have the expected archive schema")]
    Incompatible,
}

impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Sql
    }
}
