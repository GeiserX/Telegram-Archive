//! Offline media maintenance for an already-open archive. The caller owns
//! configuration, migration and the lifetime of the database pool.
//! Run filesystem migrations and destructive cleanup before starting writers.
//! Database commits and filesystem operations cannot share one transaction.
//!
//! A command handler can render the count-only report directly.
//!
//! ```no_run
//! use ta_media_db::{CheckOptions, check_media, format_media_check};
//!
//! async fn check(db: &ta_db::Database, root: &std::path::Path, repair: bool, chat_id: Option<i64>) -> u8 {
//!     match check_media(db, root, CheckOptions { repair, chat_id }).await {
//!         Ok(report) => {
//!             for line in format_media_check(&report, repair) {
//!                 println!("{line}");
//!             }
//!             report.exit_code(repair)
//!         }
//!         Err(error) => {
//!             eprintln!("{error}");
//!             1
//!         }
//!     }
//! }
//! ```
use std::path::{Path, PathBuf};
use ta_db::Database;
use ta_media::{WriteOutcome, integrity};

pub use ta_media::{
    MediaKey, MediaRow,
    extensions::ExtensionReport,
    integrity::{CheckOptions, RepairOutcome, Report, format_media_check},
    migration::MigrationReport,
};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("media database operation failed")]
    Database,
    #[error("media filesystem operation failed")]
    Storage,
    /// Only the kind: the text of the system can hold a path.
    #[error("I/O error ({0:?})")]
    Io(std::io::ErrorKind),
    #[error("media worker stopped")]
    Worker,
}

impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Database
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.kind())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

// Keep the same SQL and bind order on both engines. SQLx type checks
// each branch against its own concrete connection type.
macro_rules! with_pool {
    ($db:expr, $pool:ident, $body:expr) => {
        match $db {
            ta_db::Database::Sqlite($pool) => $body,
            ta_db::Database::Postgres($pool) => $body,
        }
    };
}

mod cleanup;
mod rows;
mod verify;
pub use cleanup::{CleanupPolicy, CleanupReport, cleanup_skipped_chat, cleanup_youtube_videos};
pub use verify::{Fetch, VerifyReport, share_repaired, verify_media};

/// Run the synchronous media passes outside the executor. The worker can
/// await SQL from lazy callbacks, including on a single-thread Tokio runtime.
async fn worker<T: Send + 'static>(
    db: &Database,
    root: &Path,
    run: impl FnOnce(&Database, &Path) -> Result<T> + Send + 'static,
) -> Result<T> {
    let db = db.clone();
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || run(&db, &root))
        .await
        .map_err(|_| Error::Worker)?
}

fn wait<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Handle::current().block_on(future)
}

/// Check every account. Print `format_media_check(&report, options.repair)`
/// and use `report.exit_code(options.repair)` for the CLI. Errors exit 1.
pub async fn check_media(db: &Database, root: &Path, options: CheckOptions) -> Result<Report> {
    worker(db, root, move |db, root| {
        let pass = rows::Pass::new(db);
        integrity::check_media(
            root,
            pass.rows(options.chat_id, options.repair),
            options,
            |hash| rows::twins(db, hash),
            |key, action| pass.apply(key, action),
        )
    })
    .await
}

/// Recover one current attachment, optionally requeuing a proven absence.
/// A key that no longer exists returns None.
pub async fn repair_media_row(
    db: &Database,
    root: &Path,
    key: &MediaKey,
    refetch: bool,
) -> Result<Option<RepairOutcome>> {
    let Some(row) = rows::current(db, key).await? else {
        return Ok(None);
    };
    worker(db, root, move |db, root| {
        Ok(Some(integrity::repair_media_row(
            root,
            &row,
            refetch,
            |hash| rows::twins(db, hash),
            |_, action| wait(rows::apply(db, &row, action)).unwrap_or(WriteOutcome::Failed),
        )))
    })
    .await
}

/// Run before capture starts. A failed read prevents the link sweep.
/// Any incomplete scan or repair leaves the marker for a later retry.
pub async fn repair_media_extensions(db: &Database, root: &Path) -> Result<ExtensionReport> {
    worker(db, root, |db, root| {
        let pass = rows::Pass::new(db);
        Ok(ta_media::extensions::repair_media_extensions(
            root,
            pass.rows(None, true),
            |key, action| pass.apply(key, action),
        ))
    })
    .await
}

pub async fn migrate_shared_media(root: &Path) -> Result<MigrationReport> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || ta_media::migration::migrate_shared_media(&root))
        .await
        .map_err(|_| Error::Worker)
}

/// Lookup for ta_media's download publisher. Only current, downloaded rows
/// from the requesting account participate in deduplication.
pub async fn find_media_by_content_hash(
    db: &Database,
    account_id: i64,
    hash: &str,
) -> Result<Option<MediaRow>> {
    rows::find_hash(db, account_id, hash).await
}

/// Return a verified reusable shared file. Never remove the caller's bytes.
pub async fn deduplicate_shared_file(
    db: &Database,
    root: &Path,
    account_id: i64,
    hash: &str,
) -> Result<Option<PathBuf>> {
    let Some(row) = find_media_by_content_hash(db, account_id, hash).await? else {
        return Ok(None);
    };
    let shared = root.join(ta_media::layout::SHARED);
    let hash = hash.to_owned();
    tokio::task::spawn_blocking(move || {
        ta_media::download::deduplicate_shared_file(&shared, account_id, &hash, &row)
    })
    .await
    .map_err(|_| Error::Worker)
}
