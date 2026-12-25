//! Blocking, offline operations on an archive's media directory. Run these on
//! a worker thread. The caller owns database access, pagination and transactions.

use std::path::PathBuf;
pub use ta_files::{Denied, denied};

/// A storage ID is unique only within its account.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MediaKey {
    pub account_id: i64,
    pub id: String,
}

/// Projection of a current media row. Imported paths may be root-relative.
#[derive(Clone, Debug)]
pub struct MediaRow {
    pub key: MediaKey,
    pub chat_id: i64,
    pub kind: String,
    pub file_name: Option<String>,
    pub file_path: Option<PathBuf>,
    pub file_size: Option<u64>,
    pub content_hash: Option<String>,
    pub downloaded: bool,
    pub skip_reason: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

impl MediaRow {
    pub fn hash(&self) -> Option<&str> {
        self.content_hash.as_deref().filter(|hash| !hash.is_empty())
    }

    pub fn is_placeholder(&self) -> bool {
        matches!(
            self.kind.as_str(),
            "contact"
                | "geo"
                | "poll"
                | "venue"
                | "dice"
                | "invoice"
                | "story"
                | "giveaway"
                | "giveaway_results"
                | "geo_live"
                | "game"
                | "unsupported"
        )
    }
}

/// Apply only to the current row identified by the supplied key.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StorageAction {
    /// Clear downloaded and download date, reset attempts and retain the path.
    RefetchKeepingPath,
    /// Set downloaded only, leaving history and other metadata intact.
    MarkDownloaded,
    /// Conditional update where both dimensions are still null.
    FillDimensions {
        width: u32,
        height: u32,
    },
    Repoint(PathBuf),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteOutcome {
    Changed,
    Unchanged,
    Failed,
}
pub mod atomic;
pub mod download;
pub mod extensions;
pub mod headers;
pub mod integrity;
pub mod layout;
pub mod migration;
