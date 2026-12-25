// SPDX-License-Identifier: GPL-3.0-or-later
//! Capture per-account avatars and map previews, plus shared custom emoji.
//!
//! Use the same borrowed transport for the dialog and listener. Both can
//! run inside a Send future without spawning a detached download.
//!
//! ```no_run
//! use ta_assets::{avatar::{Avatar, Capture}, emoji};
//! use ta_telegram::{Backup, tl::types::MessageService};
//!
//! fn check(c: &Capture<'_>, avatar: Avatar, event: &MessageService, source: Backup<'_>) {
//!     fn sendable(_: impl Send) {}
//!     sendable(c.dialog(avatar, |req, path| async move { source.download(&req, &path).await }));
//!     sendable(c.chat_action(source, event));
//!     sendable(emoji::listen(c.db, &c.scope.base.media_path, source));
//! }
//! ```
#![forbid(unsafe_code)]

use std::{
    fs, io,
    path::{Path, PathBuf},
};
use ta_telegram::{Download, FileOutcome, Result as Rpc};

// Only create literal subdirectories beneath the configured root. In particular,
// never follow an existing avatars/users, avatars/chats or _emoji symlink.
fn directory(parent: &Path, name: &str) -> io::Result<PathBuf> {
    let dir = parent.join(name);
    match fs::create_dir(&dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    if !dir.symlink_metadata()?.is_dir() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(dir)
}

fn complete(path: &Path, minimum: u64) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() >= minimum.max(1))
}

// ta-telegram already stages a transfer, but publishes on exact length. Our
// destination may require minimum length instead, or contain an empty avatar.
// Validate in a private directory first, then publish without clobbering.
async fn receive<F: Future<Output = Rpc<FileOutcome>>>(
    request: Download,
    path: &Path,
    minimum: u64,
    retry_empty: bool,
    save: impl Fn(Download, PathBuf) -> F,
) -> Rpc<FileOutcome> {
    let dir = path
        .parent()
        .ok_or(ta_telegram::Error::Invalid("asset path"))?;
    // The parent was built from a canonical root and literal subdirectories.
    // Refuse a redirect between discovery and a later batch or publication.
    if dir.canonicalize()? != dir {
        return Err(ta_telegram::Error::Invalid("asset directory"));
    }
    let temp = tempfile::tempdir_in(dir)?;
    let stage = temp.path().join("asset");
    let max_bytes = request.max_bytes;
    save(request, stage.clone()).await?;
    if dir.canonicalize()? != dir
        || !complete(&stage, minimum)
        || stage.symlink_metadata()?.len() > max_bytes
    {
        return Err(ta_telegram::Error::Size);
    }
    if retry_empty
        && path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == 0)
    {
        // Serialize repairs of an empty placeholder. Recheck after locking,
        // with no network await between inspection and replacing the entry.
        let empty = fs::File::open(path)?;
        empty.try_lock().map_err(io::Error::from)?;
        if path
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() == 0)
        {
            fs::remove_file(path)?;
        }
    }
    match ta_media::atomic::place_copy(&stage, path) {
        Ok(()) => Ok(FileOutcome::Saved {
            bytes: stage.metadata()?.len(),
        }),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(FileOutcome::Exists),
        Err(e) => Err(e.into()),
    }
}

macro_rules! with_pool {
    ($db:expr, $pool:ident, $body:expr) => {
        match $db {
            ta_db::Database::Sqlite($pool) => $body,
            ta_db::Database::Postgres($pool) => $body,
        }
    };
    // One write, see [`ta_db::begin_write`].
    ($db:expr, write $tx:ident, $body:expr) => {
        with_pool!($db, pool, {
            let mut $tx = ta_db::begin_write(pool).await?;
            let done = $body;
            $tx.commit().await?;
            done
        })
    };
}

pub mod avatar;
pub mod emoji;
pub mod map;

#[cfg(test)]
mod tests {
    use super::*;
    use ta_db::Database;
    pub async fn archive() -> (Database, sqlx::SqlitePool) {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = db.clone() else {
            unreachable!()
        };
        (db, pool)
    }

    pub async fn unexpected(_: Download, _: PathBuf) -> Rpc<FileOutcome> {
        panic!("unexpected download")
    }

    pub async fn write(_: Download, path: PathBuf) -> Rpc<FileOutcome> {
        fs::write(path, b"test")?;
        Ok(FileOutcome::Saved { bytes: 4 })
    }
}

#[cfg(all(test, unix))]
#[path = "../../ta-backup/tests/refused/cluster.rs"]
mod cluster;
