//! Backup verification, distinct from the all-account check-media command.
use crate::{Error, Result, rows, wait, worker};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
    path::Path,
};
use ta_db::Database;
use ta_media::{
    MediaKey, MediaRow, WriteOutcome,
    atomic::{
        Replaced, compute_file_hash, ensure_dir, publish_new, replace_committed, staged_in,
        sync_dir,
    },
    integrity::{RepairOutcome, missing_under_root, repair_media_row, visible_media_root},
    layout::{
        SHARED, broken_shared_link_target, chat_folder_alternates, resolve_stored_media_path,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fetch {
    /// The callback wrote a complete replacement for the same attachment.
    Complete,
    /// Transfer attempted but failed. Only proven losses can become pending.
    Failed,
    /// Inaccessible chat, deleted message, missing attachment or changed identity.
    Unavailable,
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct VerifyReport {
    pub media_root_not_visible: bool,
    pub checked: usize,
    pub skipped_symlinks: usize,
    pub broken_links: usize,
    pub restored: usize,
    pub missing: usize,
    pub corrupted: usize,
    pub redownloaded: usize,
    pub failed: usize,
    pub refetch: usize,
    pub refetch_failed: usize,
    /// Rows whose file a download replaced and the archive accepted, by
    /// digest or size, in the order they were repaired.
    pub repaired: Vec<MediaKey>,
}

/// SHA-256 of zero bytes. No complete attachment has this digest.
const EMPTY_DIGEST: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn suspect(size: u64, expected: Option<u64>) -> bool {
    size == 0 || expected.is_some_and(|n| n != 0 && size.abs_diff(n) > n / 100)
}

/// Run when VERIFY_MEDIA is enabled. The synchronous callback runs on a
/// blocking worker and receives the current row, message ID and a private
/// staging file. Return Unavailable for edits requiring a new version.
/// The callback applies the current download policy (size and media type),
/// as Python's _process_media does, and returns Unavailable for a row that
/// policy would skip. No transport is opened by this crate.
pub async fn verify_media(
    db: &Database,
    root: &Path,
    account: i64,
    skip_chats: BTreeSet<i64>,
    mut fetch: impl FnMut(&MediaRow, i64, &mut File) -> Fetch + Send + 'static,
) -> Result<VerifyReport> {
    worker(db, root, move |db, root| {
        let mut report = VerifyReport::default();
        let Some(visible) = visible_media_root(root) else {
            report.media_root_not_visible = true;
            return Ok(report);
        };
        let shared = root.join(SHARED);
        let mut missing = Vec::new();
        let mut corrupt = Vec::new();
        for record in rows::scan(db, Some(account), None) {
            let record = record?;
            let row = &record.row;
            report.checked += 1;
            if row.is_placeholder() {
                continue;
            }
            let Some(path) = row
                .file_path
                .as_deref()
                .and_then(|p| resolve_stored_media_path(root, p))
            else {
                continue;
            };
            match path.symlink_metadata() {
                Ok(m) if m.is_symlink() => {
                    if let Some(target) = broken_shared_link_target(&path, &shared) {
                        report.broken_links += 1;
                        missing.push((record, path, Some(target)));
                    } else {
                        report.skipped_symlinks += 1;
                    }
                }
                Ok(m) if m.is_file() && suspect(m.len(), row.file_size) => {
                    corrupt.push((record, path, None));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => missing.push((record, path, None)),
                _ => (),
            }
        }
        missing.retain(|(record, _, _)| {
            let outcome = repair_media_row(
                root,
                &record.row,
                false,
                |hash| rows::twins(db, hash),
                |_, _| WriteOutcome::Unchanged,
            );
            if matches!(outcome, RepairOutcome::Present | RepairOutcome::Restored) {
                report.restored += 1;
                false
            } else {
                true
            }
        });
        report.missing = missing.len();
        report.corrupted = corrupt.len();
        let issues = missing
            .into_iter()
            .map(|r| (r, false))
            .chain(corrupt.into_iter().map(|r| (r, true)));
        for ((record, path, broken), replace) in issues {
            let row = &record.row;
            let Some(message) = record.message_id.filter(|&id| id != 0) else {
                continue;
            };
            if row.chat_id == 0 || skip_chats.contains(&row.chat_id) {
                continue;
            }
            let dest = broken.as_deref().unwrap_or(&path);
            let mut fetched = false;
            let result = replace_file(db, &visible, row, dest, replace, |file| {
                let state = fetch(row, message, file);
                fetched = state == Fetch::Complete;
                state
            });
            // The callback logs its own failures. These are the ones of a
            // complete download, at the levels of 9.16.2
            // (telegram_backup.py:2878-2883).
            match &result {
                Ok(Fetch::Failed) if fetched => ta_say::say!(
                    Warn,
                    "telegram_backup",
                    "Failed to re-download media for message"
                ),
                Err(e) => ta_say::say!(
                    Error,
                    "telegram_backup",
                    "Error re-downloading media for message: {e}"
                ),
                Ok(_) => {}
            }
            match result {
                Ok(Fetch::Complete) => {
                    report.redownloaded += 1;
                    report.repaired.push(row.key.clone());
                }
                Ok(Fetch::Unavailable) => report.failed += 1,
                _ => {
                    report.failed += 1;
                    if !replace
                        && visible_media_root(root).as_ref() == Some(&visible)
                        && missing_under_root(&path, &visible)
                        && broken_shared_link_target(&path, &shared) == broken
                        && (broken.is_some()
                            || path
                                .symlink_metadata()
                                .is_err_and(|e| e.kind() == io::ErrorKind::NotFound))
                    {
                        match wait(mark_missing(db, row, broken.is_some())) {
                            Ok(true) => report.refetch += 1,
                            Ok(false) => (),
                            Err(_) => report.refetch_failed += 1,
                        }
                    }
                }
            }
        }
        Ok(report)
    })
    .await
}

/// Give a repaired file its shared copy, as DEDUPLICATE_MEDIA does for every
/// other download. On an error the file stays as it is.
pub async fn share_repaired(db: &Database, root: &Path, row: &MediaRow) -> Result<()> {
    let row = row.clone();
    worker(db, root, move |db, root| {
        let Some(path) = resolve_stored_media_path(root, Path::new(stored_path(&row)?)) else {
            return Ok(());
        };
        let account = row.key.account_id;
        ta_media::download::share(root, &path, |hash| rows::names(db, account, hash))
            .map_err(|_| Error::Storage)
    })
    .await
}

async fn mark_missing(db: &Database, row: &MediaRow, keep: bool) -> Result<bool> {
    let path = stored_path(row)?;
    Ok(with_pool!(
        db,
        pool,
        sqlx::query(
            "UPDATE media SET downloaded = 0, download_date = NULL, download_attempts = 0,
         file_path = $3 WHERE account_id = $1 AND id = $2 AND file_path = $4
         AND content_hash IS NOT DISTINCT FROM $5"
        )
        .bind(row.key.account_id)
        .bind(&row.key.id)
        .bind(keep.then_some(path))
        .bind(path)
        .bind(&row.content_hash)
        .execute(pool)
        .await?
        .rows_affected()
            == 1
    ))
}

fn stored_path(row: &MediaRow) -> Result<&str> {
    row.file_path
        .as_deref()
        .and_then(Path::to_str)
        .ok_or(Error::Storage)
}

async fn save(db: &Database, row: &MediaRow, size: u64, hash: &str) -> Result<()> {
    let size = i64::try_from(size).map_err(|_| Error::Storage)?;
    const SQL: &str = "UPDATE media SET downloaded = 1, download_date = CURRENT_TIMESTAMP,
        file_size = $3, content_hash = $4, skip_reason = NULL WHERE account_id = $1 AND id = $2
        AND file_path = $5 AND content_hash IS NOT DISTINCT FROM $6";
    let updated = with_pool!(
        db,
        pool,
        sqlx::query(SQL)
            .bind(row.key.account_id)
            .bind(&row.key.id)
            .bind(size)
            .bind(hash)
            .bind(stored_path(row)?)
            .bind(&row.content_hash)
            .execute(pool)
            .await?
            .rows_affected()
    );
    if updated != 1 {
        return Err(Error::Database);
    }
    Ok(())
}

// A chat folder removed by hand is created again, one level directly under
// the media root and named for the row's chat. The folder is removed again
// if no file landed in it, so a failed fetch never turns into proof of loss.
fn replace_file(
    db: &Database,
    visible: &Path,
    row: &MediaRow,
    dest: &Path,
    replace: bool,
    fetch: impl FnOnce(&mut File) -> Fetch,
) -> Result<Fetch> {
    let parent = dest.parent().ok_or(Error::Storage)?;
    let created = prepare_parent(visible, row, dest, parent)?;
    let result = stage(db, visible, row, dest, parent, replace, fetch);
    if created && !matches!(result, Ok(Fetch::Complete)) {
        // Fails without effect when another writer already used the folder.
        let _ = fs::remove_dir(parent);
    }
    result
}

fn prepare_parent(visible: &Path, row: &MediaRow, dest: &Path, parent: &Path) -> Result<bool> {
    if parent.try_exists()? {
        // An earlier run can have created this folder and failed to sync
        // its entry. Sync the whole chain again; it costs a few fsyncs.
        if parent.canonicalize()?.starts_with(visible) {
            ensure_dir(parent)?;
        }
        return Ok(false);
    }
    // A dangling shared link can point into a missing bucket. Only create
    // a directory for a target resolved by broken_shared_link_target.
    if parent.starts_with(visible.join(SHARED)) {
        let link = resolve_stored_media_path(visible, Path::new(stored_path(row)?))
            .ok_or(Error::Storage)?;
        if broken_shared_link_target(&link, &visible.join(SHARED)).as_deref() != Some(dest) {
            return Err(Error::Storage);
        }
        ensure_dir(parent)?;
        return Ok(false);
    }
    let chat = row.chat_id.to_string();
    let named = parent
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| {
            row.chat_id != 0
                && (name == chat || chat_folder_alternates(&chat).iter().any(|a| a == name))
        });
    let at_root = parent
        .parent()
        .is_some_and(|p| p.canonicalize().is_ok_and(|p| p == visible));
    if !named || !at_root {
        // The canonicalize check in stage reports the missing parent.
        return Ok(false);
    }
    match fs::create_dir(parent) {
        // The new chat folder must be durable before a file lands in it.
        Ok(()) => sync_dir(visible).map(|()| true).map_err(|e| {
            let _ = fs::remove_dir(parent);
            e.into()
        }),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e.into()),
    }
}

// Stage before touching the original. Publication goes through ta-media's
// primitives: a vacant name gets a no-clobber publish, an existing file is
// replaced under the directory's publish lock and restored only before the
// SQL commit succeeds and only while it is still the file this pass wrote.
fn stage(
    db: &Database,
    visible: &Path,
    row: &MediaRow,
    dest: &Path,
    parent: &Path,
    replace: bool,
    fetch: impl FnOnce(&mut File) -> Fetch,
) -> Result<Fetch> {
    if !parent.canonicalize()?.starts_with(visible) {
        return Err(Error::Storage);
    }
    // The stored digest of a damaged file can describe the damage itself:
    // the digest of the empty file, or the digest of the bytes now on disk.
    // Python records the digest from disk at download time.
    let before = if replace {
        let meta = dest.symlink_metadata()?;
        let damaged = meta.is_file()
            && row
                .hash()
                .is_some_and(|stored| compute_file_hash(dest).is_ok_and(|disk| disk == stored));
        Some((meta, damaged))
    } else {
        None
    };
    let mut tmp = staged_in(parent)?;
    let status = fetch(tmp.as_file_mut());
    if status != Fetch::Complete {
        return Ok(status);
    }
    tmp.as_file().sync_all()?;
    let size = tmp.as_file().metadata()?.len();
    let hash = compute_file_hash(tmp.path())?;
    // A digest that records the damage cannot vouch for new bytes. Then
    // the size rule decides, as for a row without a digest. The save CAS
    // still requires the old digest, so a concurrent writer wins.
    let damaged =
        row.hash() == Some(EMPTY_DIGEST) || before.as_ref().is_some_and(|(_, damaged)| *damaged);
    // A document Telegram declares empty is complete with no bytes, and 9.x
    // stores its re-download like any other (telegram_backup.py
    // `_verify_and_redownload_media`). Any other row still refuses them.
    let declared_empty = size == 0 && row.file_size == Some(0);
    let rejected = match row.hash() {
        Some(stored) if !damaged => stored != hash,
        _ => !declared_empty && suspect(size, row.file_size),
    };
    if (size == 0 && !declared_empty) || rejected {
        return Ok(Fetch::Failed);
    }
    let Some((before, _)) = before else {
        publish_new(tmp, dest).map_err(|_| Error::Storage)?;
        wait(save(db, row, size, &hash))?;
        return Ok(Fetch::Complete);
    };
    // Only a file still damaged in the same way is replaced.
    if !suspect(before.len(), row.file_size) {
        return Err(Error::Storage);
    }
    match replace_committed(dest, tmp, &before, || wait(save(db, row, size, &hash)))? {
        Replaced::Committed => Ok(Fetch::Complete),
        Replaced::RolledBack(e) => Err(e),
        // A missed CAS can mean another writer replaced the row and its
        // file. Its file stays; the old bytes never go over it.
        Replaced::NotRestored(_) => Ok(Fetch::Failed),
        Replaced::Changed | Replaced::BackupKept => Err(Error::Storage),
    }
}
