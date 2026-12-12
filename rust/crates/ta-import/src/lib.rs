//! Streaming Telegram Desktop JSON import.
//!
//! Call [`import`] with a directory containing `result.json`, an archive media
//! directory and an implementation of [`Storage`]. Both parsing and storage
//! calls are synchronous. Run on a blocking worker in async applications.
//! [`stream_export`] and [`convert_message`] are available independently.
//! An export owner determines direction only. The caller chooses the archive
//! account. New attachments use an account-qualified directory.
//!
//! ```
//! use ta_import::{MemoryStore, Options, import};
//!
//! let export = tempfile::tempdir()?;
//! let root = export.path();
//! std::fs::write(root.join("result.json"), br#"{
//!     "id": 4, "type": "personal_chat",
//!     "messages": [{"id": 1, "date_unixtime": "0", "text": "Hello"}]
//! }"#)?;
//! let mut db = MemoryStore::default();
//! let summary = import(&mut db, root, &root.join("media"), &Options::default())?;
//! assert_eq!(summary.total_messages, 1);
//! # Ok::<(), ta_import::Error>(())
//! ```
//!
//! Regular exports require memory for the current message, a batch of up to
//! 500 converted rows by default, the current chat's sender ids, and summary
//! and checkpoint entries per chat and failed attachment. [`MemoryStore`]
//! also retains all rows. Use durable [`Storage`] across process restarts.
//! Write runs stage result.json in an anonymous file while hashing it.
//! If id or type is absent before messages, an anonymous temporary file
//! holds that chat until the parser can rule out a late identity field.
//! Media copies require hard links within the selected media root. Missing
//! or unsafe files and copy failures contribute to [`ChatSummary::skipped_media`].

mod convert;
mod importer;
pub mod media;
mod storage;
mod stream;

pub use convert::*;
pub use importer::*;
pub use storage::*;
pub use stream::*;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("export I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("truncated or invalid JSON at line {}, column {}. Completed chats were retained", .0.line(), .0.column())]
    Json(#[from] serde_json::Error),
    #[error("storage operation failed: {0}")]
    Storage(#[from] Box<dyn std::error::Error + Send + Sync>),
    #[error("no chats found in export file")]
    NoChats,
    #[error("chat id/type appeared after messages")]
    LateIdentity,
    #[error("missing chat id. Provide a chat ID override with --chat-id")]
    MissingId,
    #[error("chat id is out of range")]
    InvalidId,
    #[error("chat already has messages. Enable merge to import into it")]
    AlreadyImported,
    #[error("expected a regular result.json inside the export directory")]
    MissingExport,
}

pub type Result<T> = std::result::Result<T, Error>;
