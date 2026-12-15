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
pub use migrate::{HEAD, Migrated, OPTIONAL_INDEXES, migrate, migrate_report};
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

    /// [Database::migrate], and report what it had to leave undone.
    pub async fn migrate_report(&self) -> Result<Migrated> {
        migrate_report(self).await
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
    #[error("could not open archive database")]
    Open,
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
    /// A PostgreSQL archive below the head, with tables from other schemas
    /// on its search_path. v10 never spreads an upgrade over two schemas.
    #[error(
        "this archive needs an upgrade, but its PostgreSQL search_path also shows tables in other schemas: {0}. Upgrade it with Telegram Archive 9.14.2 first, then start v10"
    )]
    OtherSchemas(String),
}

impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Sql
    }
}
