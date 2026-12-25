//! Atomic filesystem primitives. New entries never overwrite a concurrent winner.
use crate::layout::{entry, parent, relative_to};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::{Builder, NamedTempFile};

#[cfg(unix)]
pub(crate) use std::os::unix::fs::symlink;
#[cfg(windows)]
pub(crate) use std::os::windows::fs::symlink_file as symlink;

pub fn compute_file_hash(path: &Path) -> io::Result<String> {
    if !path.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    hash_file(&mut File::open(path)?)
}

pub(crate) fn hash_file(file: &mut File) -> io::Result<String> {
    let mut digest = Sha256::new();
    let mut chunk = [0; 65536];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        digest.update(&chunk[..read]);
    }
    // digest 0.11 output no longer implements LowerHex.
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

pub fn is_strict_prefix(old: &Path, complete: &Path) -> io::Result<bool> {
    let mut old = File::open(old)?;
    let mut new = File::open(complete)?;
    if old.metadata()?.len() >= new.metadata()?.len() {
        return Ok(false);
    }
    let mut a = [0; 65536];
    let mut b = [0; 65536];
    loop {
        let n = old.read(&mut a)?;
        if n == 0 {
            return Ok(true);
        }
        new.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            return Ok(false);
        }
    }
}

// Process-wide, so a test can fail a sync that runs on a worker thread.
// Paths are unique per test, so parallel tests do not see each other's.
#[cfg(all(unix, any(test, feature = "test-hooks")))]
static FAIL_SYNC: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Test hook: the next sync of exactly `path` (a directory or a staged
/// file) fails with PermissionDenied.
#[cfg(all(unix, any(test, feature = "test-hooks")))]
#[doc(hidden)]
pub fn fail_next_sync(path: &Path) {
    let mut pending = FAIL_SYNC.lock().unwrap();
    if !pending.iter().any(|p| p == path) {
        pending.push(path.to_owned());
    }
}

fn injected_failure(path: &Path) -> io::Result<()> {
    #[cfg(all(unix, any(test, feature = "test-hooks")))]
    {
        let mut pending = FAIL_SYNC.lock().unwrap();
        if let Some(i) = pending.iter().position(|p| p == path) {
            pending.remove(i);
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    let _ = path;
    Ok(())
}

fn sync_file(file: &File, path: &Path) -> io::Result<()> {
    injected_failure(path)?;
    file.sync_all()
}

pub fn sync_dir(dir: &Path) -> io::Result<()> {
    injected_failure(dir)?;
    // std::fs cannot open directories for flushing on Windows.
    #[cfg(unix)]
    File::open(if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    })
    .map_err(|e| ta_files::denied(dir, e))?
    .sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// Create `dir` and make every new entry on its path durable.
pub fn ensure_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    sync_parents(dir)
}

// Another publisher can have created any component without syncing its
// parent yet. A link's target can traverse directories that appear in
// neither the requested path nor the final canonical path.
#[cfg(unix)]
pub(crate) fn sync_parents(path: &Path) -> io::Result<()> {
    let absolute = std::path::absolute(if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    })?;
    let real = absolute.canonicalize()?;
    if real == absolute {
        return absolute.ancestors().skip(1).try_for_each(sync_dir);
    }

    // A trailing slash or "/." makes lstat follow the final link. Strip
    // these on every queued path, retaining ".." for physical traversal.
    let mut pending = vec![real, absolute.components().collect()];
    let mut visited = std::collections::HashSet::new();
    while let Some(path) = pending.pop() {
        for child in path.ancestors() {
            let Some(dir) = child.parent() else { break };
            // Track entries, since two links can share the same parent.
            if !visited.insert(child.to_owned()) {
                break;
            }
            if child.symlink_metadata()?.is_symlink() {
                pending.push(dir.join(fs::read_link(child)?).components().collect());
            }
            sync_dir(dir)?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub(crate) fn sync_parents(_: &Path) -> io::Result<()> {
    Ok(())
}

/// A new archive file, still under a temporary name in `dir`.
pub fn staged_in(dir: &Path) -> io::Result<NamedTempFile> {
    ta_files::builder().suffix(".part").tempfile_in(dir)
}

/// Stage beside the destination, sync and publish without replacing anything.
pub fn write_new(dest: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let dir = parent(dest)?;
    ensure_dir(dir)?;
    let mut tmp = staged_in(dir)?;
    write(tmp.as_file_mut())?;
    publish_new(tmp, dest)
}

/// Sync a file staged in the destination directory and publish it at a
/// vacant name. The directory entry is durable when this returns Ok.
pub fn publish_new(staged: NamedTempFile, dest: &Path) -> io::Result<()> {
    sync_file(staged.as_file(), staged.path())?;
    ta_files::publish(staged.into_temp_path(), dest)?;
    sync_dir(parent(dest)?)
}

fn copy_new(source: &Path, dest: &Path) -> io::Result<()> {
    write_new(dest, |file| {
        io::copy(&mut File::open(source)?, file)?;
        Ok(())
    })
}

pub fn place_copy(source: &Path, dest: &Path) -> io::Result<()> {
    let real = source.canonicalize()?;
    if !real.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    ensure_dir(parent(dest)?)?;
    match fs::hard_link(&real, dest) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => copy_new(&real, dest),
        Ok(()) => sync_dir(parent(dest)?),
        Err(e) => Err(e),
    }
}

pub(crate) fn link_relative(source: &Path, dest: &Path, copy_on_failure: bool) -> io::Result<()> {
    publish_link(source, dest, copy_on_failure, |target, path| {
        symlink(target, path)
    })
}

fn publish_link(
    source: &Path,
    dest: &Path,
    copy_on_failure: bool,
    create: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let dir = parent(dest)?;
    ensure_dir(dir)?;
    let target = relative_to(source, dir)?;
    match create(&target, dest) {
        Ok(()) => sync_dir(dir),
        Err(e) if copy_on_failure && e.kind() != io::ErrorKind::AlreadyExists => {
            copy_new(source, dest)
        }
        Err(e) => Err(e),
    }
}

pub(crate) fn swap_link(link: &Path, expected: &Path, target: &Path) -> io::Result<()> {
    let tmp = Builder::new()
        .suffix(".relink")
        .make_in(parent(link)?, |path| symlink(target, path))?;
    if fs::read_link(link)? != expected {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    tmp.persist(link).map_err(|e| e.error)?;
    Ok(())
}

/// A relative link to `target`, still under a temporary name in `dir`.
pub(crate) fn staged_link(target: &Path, dir: &Path) -> io::Result<NamedTempFile<()>> {
    let target = relative_to(target, dir)?;
    Builder::new()
        .suffix(".relink")
        .make_in(dir, |path| symlink(&target, path))
}

/// Put `link` in the place of `path` while that still is the file `seen`.
pub(crate) fn swap_file(path: &Path, seen: &Metadata, link: NamedTempFile<()>) -> io::Result<()> {
    let dir = parent(path)?;
    let _lock = publish_lock(dir)?;
    if !same_file(&path.symlink_metadata()?, seen)? {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    link.into_temp_path().persist(path).map_err(|e| e.error)?;
    sync_dir(dir)
}

/// Atomically replace a short regular file only if all its bytes match the
/// beginning of a verified file. Recheck the prefix under the directory lock.
pub fn replace_prefix(old: &Path, complete: &Path, minimum: u64) -> io::Result<()> {
    let real = complete.canonicalize()?;
    let dir = parent(old)?;
    let tmp = Builder::new()
        .suffix(".part")
        .make_in(dir, |path| fs::hard_link(&real, path));
    let staged = match tmp {
        Ok(link) => link.into_temp_path(),
        Err(_) => {
            let mut file = staged_in(dir)?;
            io::copy(&mut File::open(real)?, &mut file)?;
            file.as_file().sync_all()?;
            file.into_temp_path()
        }
    };
    let _lock = publish_lock(dir)?;
    let current = old.symlink_metadata()?;
    if !current.is_file() || current.len() >= minimum || !is_strict_prefix(old, &staged)? {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    staged.persist(old).map_err(|e| e.error)?;
    sync_dir(dir)
}

// Lock a stable entry shared by all publishers that replace a file in
// `dir`. Locking the old file itself would leave waiters holding a stale
// inode after the rename. The lock is released when the File drops.
fn publish_lock(dir: &Path) -> io::Result<File> {
    #[cfg(unix)]
    let lock = File::open(dir)?;
    #[cfg(windows)]
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(".ta-publish.lock"))?;
    lock.lock()?;
    Ok(lock)
}

#[cfg(unix)]
fn identity(meta: &Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn identity(_: &Metadata) -> Option<(u64, u64)> {
    None
}

fn same_file(a: &Metadata, b: &Metadata) -> io::Result<bool> {
    Ok(a.is_file()
        && b.is_file()
        && identity(a) == identity(b)
        && a.len() == b.len()
        && a.modified()? == b.modified()?)
}

/// Outcome of [`replace_committed`]. `E` is the commit's own error.
#[derive(Debug)]
pub enum Replaced<E> {
    /// The new bytes are published, durable and committed.
    Committed,
    /// Nothing changed: the destination no longer matches `expected`.
    Changed,
    /// Nothing changed: an earlier interrupted replacement left a backup
    /// with other bytes. It may be the only copy of the original, so it
    /// stays for an operator.
    BackupKept,
    /// The commit failed and the original bytes are back in place.
    RolledBack(E),
    /// The commit failed and the original could not be restored safely:
    /// another writer replaced the destination, or the platform cannot
    /// prove ownership. Dest keeps its current file; the original stays
    /// under [`replace_backup`].
    NotRestored(E),
}

/// The name an interrupted [`replace_committed`] leaves beside `dest`.
pub fn replace_backup(dest: &Path) -> PathBuf {
    let mut backup = dest.as_os_str().to_owned();
    backup.push(".verify-bak");
    PathBuf::from(backup)
}

/// Replace `dest` with `staged` and run `commit`, as one step for every
/// other publisher that replaces files in the same directory.
///
/// `staged` must live in `dest`'s directory. `expected` is the metadata the
/// caller inspected; the replacement happens only while `dest` still is that
/// file. The new entry is durable before `commit` runs. If `commit` fails,
/// the original is restored only while `dest` is still the file this call
/// published. The backup is a hard link, or a copy where the disk has none,
/// so a crash at any point leaves the original bytes under `dest` or under [`replace_backup`].
pub fn replace_committed<E>(
    dest: &Path,
    staged: NamedTempFile,
    expected: &Metadata,
    commit: impl FnOnce() -> Result<(), E>,
) -> io::Result<Replaced<E>> {
    replace_by(dest, staged, expected, |a, b| fs::hard_link(a, b), commit)
}

fn replace_by<E>(
    dest: &Path,
    staged: NamedTempFile,
    expected: &Metadata,
    link: impl FnOnce(&Path, &Path) -> io::Result<()>,
    commit: impl FnOnce() -> Result<(), E>,
) -> io::Result<Replaced<E>> {
    let dir = parent(dest)?;
    // The new bytes are durable before any name points at them.
    sync_file(staged.as_file(), staged.path())?;
    let _lock = publish_lock(dir)?;
    let backup = replace_backup(dest);
    let current = dest.symlink_metadata()?;
    match entry(&backup)? {
        None => (),
        // A second name for the bytes still at dest: nothing to recover.
        // Known limit: a real attachment named `<x>.verify-bak` that is a
        // hard link to `<x>` is taken for such a leftover. 9.x uses the
        // same backup name.
        // Where the disk has no hard links it is a copy with the same bytes. So
        // another file of that name goes only when dest holds the same bytes;
        // 9.x replaces it whatever it holds.
        Some(old)
            if identity(&old).is_some() && same_file(&old, &current)?
                || old.is_file()
                    && current.is_file()
                    && old.len() == current.len()
                    && compute_file_hash(&backup)? == compute_file_hash(dest)? =>
        {
            fs::remove_file(&backup)?;
            sync_dir(dir)?;
        }
        Some(_) => return Ok(Replaced::BackupKept),
    }
    if !same_file(&current, expected)? {
        return Ok(Replaced::Changed);
    }
    match link(dest, &backup) {
        // Copy, not rename: the original stays at dest until it is replaced.
        Err(e) if ta_files::refused(&e) => copy_new(dest, &backup).inspect_err(|e| {
            if e.kind() != io::ErrorKind::AlreadyExists {
                let _ = fs::remove_file(&backup);
            }
        })?,
        linked => linked?,
    }
    let ours = match staged.persist(dest) {
        Ok(file) => identity(&file.metadata()?),
        Err(e) => {
            let _ = fs::remove_file(&backup);
            return Err(e.error);
        }
    };
    // Known limit: a writer that renames over dest without taking the
    // directory lock can still land between this identity check and the
    // rename. Every publisher in this workspace takes the lock; a running
    // 9.x must be stopped first (9.x itself restores with no check at all).
    let restore = || -> io::Result<bool> {
        let current = entry(dest)?.as_ref().and_then(identity);
        if ours.is_none() || current != ours {
            return Ok(false);
        }
        fs::rename(&backup, dest)?;
        sync_dir(dir)?;
        Ok(true)
    };
    // A publication that is not durable is undone like a failed commit.
    if let Err(e) = sync_dir(dir) {
        restore()?;
        return Err(e);
    }
    if let Err(e) = commit() {
        // When the restore does not happen, the backup can be the only copy
        // of the original bytes. It stays beside dest for an operator.
        return Ok(if restore()? {
            Replaced::RolledBack(e)
        } else {
            Replaced::NotRestored(e)
        });
    }
    // The backup holds the replaced bytes only. A crash before this removal
    // leaves it beside a committed file; a later replacement keeps it.
    let _ = fs::remove_file(&backup).and_then(|()| sync_dir(dir));
    Ok(Replaced::Committed)
}

pub(crate) fn rename_new(source: &Path, dest: &Path) -> io::Result<()> {
    let mut source = tempfile::TempPath::try_from_path(source)?;
    // It is an archived file: keep it when it cannot get the new name.
    source.disable_cleanup(true);
    ta_files::publish(source, dest)
}

pub(crate) fn marker(path: &Path, text: &[u8]) -> io::Result<()> {
    write_new(path, |f| f.write_all(text))
}

/// Own all downloader artifacts until the operation succeeds or is abandoned.
pub(crate) struct Staged {
    _dir: tempfile::TempDir,
    pub path: PathBuf,
}

impl Staged {
    pub fn receive(
        dir: &Path,
        download: impl FnOnce(&Path) -> io::Result<Option<PathBuf>>,
    ) -> io::Result<Self> {
        ensure_dir(dir)?;
        let dir = Builder::new()
            .prefix(".download-")
            .suffix(".part")
            .tempdir_in(dir)?;
        let requested = dir.path().join("media.part");
        let path = download(&requested)?.unwrap_or(requested);
        if parent(&path)?.canonicalize()? != dir.path().canonicalize()?
            || !path.symlink_metadata()?.is_file()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // Windows flushes only a handle opened for writing.
        File::options().write(true).open(&path)?.sync_all()?;
        Ok(Self { _dir: dir, path })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        MediaKey, MediaRow, StorageAction, WriteOutcome,
        download::{
            DeclaredSize, Download, DownloadError, DownloadOutcome, Publication, StoredFile,
            store_download,
        },
        extensions::repair_media_extensions,
        migration::migrate_shared_media,
    };

    #[test]
    fn unsupported_links_copy_without_replacing_a_concurrent_winner() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("blob");
        let dest = root.path().join("chat/item");
        fs::write(&source, b"verified").unwrap();
        super::publish_link(&source, &dest, true, |_, _| {
            Err(io::ErrorKind::Unsupported.into())
        })
        .unwrap();
        assert!(!dest.is_symlink());
        assert_eq!(fs::read(&dest).unwrap(), b"verified");
        fs::remove_file(&dest).unwrap();
        let err = super::publish_link(&source, &dest, true, |_, path| {
            fs::write(path, b"winner")?;
            Err(io::ErrorKind::PermissionDenied.into())
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(dest).unwrap(), b"winner");
    }

    #[test]
    fn visible_copy_retries_directory_sync_before_either_repair_accepts_it() {
        use crate::integrity::{CheckOptions, RepairOutcome, check_media, repair_media_row};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let chat = root.join("7");
        let source = root.join("_shared/item");
        let dest = chat.join("item");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, b"verified").unwrap();
        fail_next_sync(&chat);
        let error = publish_link(&source, &dest, true, |_, _| {
            Err(io::ErrorKind::Unsupported.into())
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&dest).unwrap(), b"verified");
        let row = MediaRow {
            key: MediaKey {
                account_id: 1,
                id: "attachment".into(),
            },
            chat_id: 7,
            kind: "document".into(),
            file_name: Some("item".into()),
            file_path: Some(dest.clone()),
            file_size: Some(8),
            content_hash: Some(compute_file_hash(&source).unwrap()),
            downloaded: true,
            skip_reason: None,
            width: None,
            height: None,
        };
        let single = || repair_media_row(&root, &row, true, |_| panic!(), |_, _| panic!());
        let scan = |downloaded, repair| {
            check_media(
                &root,
                [Ok::<_, ()>(MediaRow {
                    downloaded,
                    ..row.clone()
                })],
                CheckOptions {
                    repair,
                    chat_id: None,
                },
                |_| panic!(),
                |_, _| panic!(),
            )
            .unwrap()
        };
        fail_next_sync(&chat);
        assert_eq!(single(), RepairOutcome::Kept);
        fail_next_sync(&chat);
        assert_eq!(scan(true, false).present, 1);
        let failed = scan(true, true);
        assert_eq!(
            (
                failed.present,
                failed.restore_failed,
                failed.exit_code(true)
            ),
            (0, 1, 1)
        );
        fail_next_sync(&chat);
        assert_eq!(scan(false, true).recover_failed, 1);
        assert_eq!(single(), RepairOutcome::Present);
        assert_eq!(scan(true, true).present, 1);
        assert_eq!(fs::read(source).unwrap(), b"verified");
        assert_eq!(fs::read(dest).unwrap(), b"verified");
    }

    fn replacement(dir: &Path, old: &[u8], new: &[u8]) -> (PathBuf, Metadata, NamedTempFile) {
        let dest = dir.join("item");
        fs::write(&dest, old).unwrap();
        let mut staged = Builder::new().suffix(".part").tempfile_in(dir).unwrap();
        staged.write_all(new).unwrap();
        (dest.clone(), dest.symlink_metadata().unwrap(), staged)
    }

    #[test]
    fn replacement_is_durable_before_commit_and_rolls_back_a_failed_sync() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let (dest, expected, staged) = replacement(dir, b"old", b"new");
        fail_next_sync(dir);
        let error = replace_committed(&dest, staged, &expected, || -> Result<(), ()> {
            panic!("commit before the new entry is durable")
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&dest).unwrap(), b"old");
        assert!(!replace_backup(&dest).exists());
    }

    #[test]
    fn replacement_syncs_the_staged_file_before_publishing_it() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let (dest, expected, staged) = replacement(dir, b"old", b"new");
        fail_next_sync(staged.path());
        let error = replace_committed(&dest, staged, &expected, || -> Result<(), ()> {
            panic!("commit with bytes that are not durable")
        })
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&dest).unwrap(), b"old");
        assert!(!replace_backup(&dest).exists());
    }

    #[test]
    fn replacement_recovers_a_leftover_link_and_keeps_a_foreign_backup() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        // Interrupted after the backup link, before the publication.
        let (dest, expected, staged) = replacement(dir, b"old", b"new");
        fs::hard_link(&dest, replace_backup(&dest)).unwrap();
        let outcome = replace_committed(&dest, staged, &expected, || Ok::<_, ()>(())).unwrap();
        assert!(matches!(outcome, Replaced::Committed));
        assert_eq!(fs::read(&dest).unwrap(), b"new");
        assert!(!replace_backup(&dest).exists());
        // Interrupted after the publication: the backup is the only original.
        let (dest, expected, staged) = replacement(dir, b"new", b"newer");
        fs::write(replace_backup(&dest), b"original").unwrap();
        let outcome = replace_committed(&dest, staged, &expected, || -> Result<(), ()> {
            panic!("commit with an unrecovered backup")
        })
        .unwrap();
        assert!(matches!(outcome, Replaced::BackupKept));
        assert_eq!(fs::read(&dest).unwrap(), b"new");
        assert_eq!(fs::read(replace_backup(&dest)).unwrap(), b"original");
    }

    #[test]
    fn replacement_keeps_a_backup_copy_on_a_disk_without_links() {
        let root = tempfile::tempdir().unwrap();
        // The second round finds the copy of a run that was killed.
        for left in [None, Some(b"old")] {
            for fails in [false, true] {
                let (dest, expected, staged) = replacement(root.path(), b"old", b"new");
                let backup = replace_backup(&dest);
                if let Some(left) = left {
                    fs::write(&backup, left).unwrap();
                }
                let no_link = |_: &Path, _: &Path| Err(io::ErrorKind::Unsupported.into());
                let outcome = replace_by(&dest, staged, &expected, no_link, || {
                    assert_eq!(fs::read(&dest).unwrap(), b"new");
                    assert_eq!(fs::read(&backup).unwrap(), b"old");
                    if fails { Err(()) } else { Ok(()) }
                })
                .unwrap();
                assert_eq!(matches!(outcome, Replaced::Committed), !fails);
                // Without a file identity nothing is restored over dest.
                if !fails || matches!(outcome, Replaced::RolledBack(())) {
                    let kept = if fails { b"old" } else { b"new" };
                    assert_eq!(fs::read(&dest).unwrap(), kept);
                    assert!(!backup.exists());
                }
                let _ = fs::remove_file(&backup);
            }
        }
    }

    #[test]
    fn failed_commit_restores_only_after_locked_publishers_wait() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().to_owned();
        let (dest, expected, staged) = replacement(&dir, b"a", b"ab");
        let complete = dir.join("complete");
        fs::write(&complete, b"abc").unwrap();
        let (done, finished) = std::sync::mpsc::channel();
        let mut publisher = None;
        let outcome = replace_committed(&dest, staged, &expected, || {
            let (dest, complete) = (dest.clone(), complete.clone());
            publisher = Some(std::thread::spawn(move || {
                let result = replace_prefix(&dest, &complete, 3);
                done.send(()).unwrap();
                result
            }));
            std::thread::sleep(std::time::Duration::from_millis(300));
            // The prefix publisher must not run between publication and restore.
            assert!(finished.try_recv().is_err());
            Err("commit failed")
        })
        .unwrap();
        assert!(matches!(outcome, Replaced::RolledBack("commit failed")));
        publisher.unwrap().join().unwrap().unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"abc");
        assert!(!replace_backup(&dest).exists());
    }

    #[test]
    fn failed_commit_never_restores_over_another_writer_or_a_changed_file() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let (dest, expected, staged) = replacement(dir, b"old", b"new");
        let outcome = replace_committed(&dest, staged, &expected, || {
            fs::write(dir.join("winner"), b"winner").unwrap();
            fs::rename(dir.join("winner"), &dest).unwrap();
            Err(())
        })
        .unwrap();
        assert!(matches!(outcome, Replaced::NotRestored(())));
        assert_eq!(fs::read(&dest).unwrap(), b"winner");
        // The backup is the only copy of the original left.
        assert_eq!(fs::read(replace_backup(&dest)).unwrap(), b"old");
        fs::remove_file(replace_backup(&dest)).unwrap();
        let (dest, expected, staged) = replacement(dir, b"old", b"new");
        fs::write(dir.join("other"), b"other").unwrap();
        fs::rename(dir.join("other"), &dest).unwrap();
        let outcome = replace_committed(&dest, staged, &expected, || -> Result<(), ()> {
            panic!("commit over a changed file")
        })
        .unwrap();
        assert!(matches!(outcome, Replaced::Changed));
        assert_eq!(fs::read(&dest).unwrap(), b"other");
    }

    #[cfg(unix)]
    #[test]
    fn a_new_copy_gets_the_mode_of_any_new_file() {
        let root = tempfile::tempdir().unwrap();
        let (from, to) = (root.path().join("from"), root.path().join("to"));
        fs::write(&from, b"data").unwrap();
        copy_new(&from, &to).unwrap();
        ta_files::testing::assert_plain_mode(&to);
    }

    #[cfg(unix)]
    #[test]
    fn new_files_follow_the_umask() {
        ta_files::testing::under_umasks(&[
            "atomic::tests::a_new_copy_gets_the_mode_of_any_new_file",
        ]);
    }

    #[test]
    fn existing_tree_still_requires_grandparent_sync() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("already/created/here");
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("file");
        fail_next_sync(root.path());
        assert_eq!(
            write_new(&dest, |f| f.write_all(b"data"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(!dest.exists());
    }

    #[test]
    fn intermediate_symlink_parent_must_sync_before_publication() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let staging = root.join("staging");
        fs::create_dir(&staging).unwrap();
        fs::create_dir(root.join("objects")).unwrap();
        symlink("../objects", staging.join("hop")).unwrap();
        symlink("staging/hop", root.join("media")).unwrap();
        fail_next_sync(&staging);
        let path = root.join("media/file");
        assert_eq!(
            write_new(&path, |_| panic!()).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(!path.exists());
        write_new(&path, |f| f.write_all(b"data")).unwrap();
        assert_eq!(fs::read(root.join("objects/file")).unwrap(), b"data");
    }

    #[test]
    fn directory_suffix_on_link_target_does_not_hide_an_intermediate_hop() {
        for target in ["staging/hop/.", "staging/hop/"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            for name in ["staging", "other", "objects"] {
                fs::create_dir(root.join(name)).unwrap();
            }
            symlink("../objects", root.join("other/bridge")).unwrap();
            symlink("../other/bridge", root.join("staging/hop")).unwrap();
            symlink(target, root.join("media")).unwrap();
            fail_next_sync(&root.join("staging/../other"));
            let dest = root.join("media/file");
            assert_eq!(
                write_new(&dest, |_| panic!()).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(!dest.exists());
            write_new(&dest, |file| file.write_all(b"data")).unwrap();
            assert_eq!(fs::read(root.join("objects/file")).unwrap(), b"data");
        }
    }

    #[test]
    fn retry_must_sync_both_existing_link_and_managed_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let chat = root.join("7");
        let request = || Download {
            account_id: 2,
            chat_id: 7,
            name: "doc",
            declared: DeclaredSize::Document(4),
            deduplicate: true,
        };
        let download = || {
            store_download(
                &root,
                request(),
                |tmp| {
                    fs::write(tmp, b"data")?;
                    Ok(None)
                },
                |_, _| None,
            )
        };
        fail_next_sync(&chat);
        assert!(matches!(
            download(),
            Err(DownloadError::Io(io::ErrorKind::PermissionDenied))
        ));
        let link = chat.join("doc");
        assert!(link.is_symlink());
        let target = link.canonicalize().unwrap();
        let retry = || store_download(&root, request(), |_| panic!(), |_, _| panic!());
        for failed_dir in [chat.as_path(), target.parent().unwrap()] {
            fail_next_sync(failed_dir);
            assert!(matches!(
                retry(),
                Err(DownloadError::Io(io::ErrorKind::PermissionDenied))
            ));
        }
        assert!(matches!(
            retry().unwrap(),
            DownloadOutcome::Stored(StoredFile {
                publication: Publication::Existing,
                ..
            })
        ));

        // An identical blob left by a concurrent publisher also needs a sync
        // before we can attach it to a new chat entry.
        fs::remove_file(&link).unwrap();
        fail_next_sync(target.parent().unwrap());
        assert!(matches!(
            download(),
            Err(DownloadError::Io(io::ErrorKind::PermissionDenied))
        ));
        assert!(!link.is_symlink());
    }

    #[test]
    fn private_extension_rename_and_adoption_sync_before_repoint() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        symlink("offline", root.join("_shared")).unwrap();
        let chat = root.join("7");
        fs::create_dir(&chat).unwrap();
        fs::write(chat.join("a.jpg.3.1234"), b"photo").unwrap();
        let item = MediaRow {
            key: MediaKey {
                account_id: 2,
                id: "synthetic".into(),
            },
            chat_id: 7,
            kind: "photo".into(),
            file_name: Some("a.jpg".into()),
            file_path: Some("7/a.jpg.3.1234".into()),
            file_size: None,
            content_hash: None,
            downloaded: true,
            skip_reason: None,
            width: None,
            height: None,
        };
        for _ in 0..2 {
            fail_next_sync(&chat);
            let report =
                repair_media_extensions(root, [Ok::<_, ()>(item.clone())], |_, _| panic!());
            // One deferral for offline storage, one for the failed sync.
            assert_eq!((report.deferred, report.repaired), (2, 0));
            assert_eq!(fs::read(chat.join("a.jpg")).unwrap(), b"photo");
            assert!(!chat.join("a.jpg.3.1234").exists());
        }
        let report = repair_media_extensions(root, [Ok::<_, ()>(item)], |_, action| {
            assert_eq!(action, StorageAction::Repoint("7/a.jpg".into()));
            WriteOutcome::Changed
        });
        assert_eq!((report.deferred, report.repaired), (1, 1));
    }

    #[test]
    fn extension_swap_and_already_repointed_retry_must_sync_before_sealing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let chat = root.join("7");
        let shared = root.join("_shared");
        fs::create_dir(&chat).unwrap();
        fs::create_dir(&shared).unwrap();
        let old = shared.join("photo.jpg.3.1234");
        fs::write(&old, b"photo").unwrap();
        let link = chat.join("photo.jpg");
        symlink("../_shared/photo.jpg.3.1234", &link).unwrap();
        let repair = || {
            repair_media_extensions(
                &root,
                std::iter::empty::<Result<MediaRow, ()>>(),
                |_, _| panic!(),
            )
        };
        for _ in 0..2 {
            fail_next_sync(&chat);
            let report = repair();
            assert_eq!(
                (report.deferred, report.repaired, report.marker_written),
                (1, 0, false)
            );
            assert_eq!(
                fs::read_link(&link).unwrap(),
                Path::new("../_shared/photo.jpg")
            );
            assert_eq!(fs::read(&link).unwrap(), b"photo");
            assert!(old.exists());
        }
        assert!(repair().marker_written);
    }

    #[test]
    fn migration_keeps_flat_source_until_shard_and_link_directories_sync() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let chat = root.join("7");
        let shared = root.join("_shared");
        fs::create_dir(&chat).unwrap();
        fs::create_dir(&shared).unwrap();
        let flat = shared.join("file");
        fs::write(&flat, b"data").unwrap();
        let bucket = shared.join(&compute_file_hash(&flat).unwrap()[..2]);
        fs::create_dir(&bucket).unwrap();
        let dest = bucket.join("file");
        fs::hard_link(&flat, &dest).unwrap();
        let link = chat.join("doc");
        symlink("../_shared/file", &link).unwrap();
        for failed_dir in [&bucket, &chat] {
            fail_next_sync(failed_dir);
            let report = migrate_shared_media(&root);
            assert_eq!((report.deferred, report.marker_written), (1, false));
            assert_eq!(fs::read(&flat).unwrap(), b"data");
            assert_eq!(fs::read_link(&link).unwrap(), Path::new("../_shared/file"));
        }
        // Resume after a prior process stopped between rename and directory sync.
        fs::remove_file(&link).unwrap();
        symlink(&dest, &link).unwrap();
        fail_next_sync(&chat);
        assert_eq!(migrate_shared_media(&root).deferred, 1);
        assert!(flat.exists());
        assert!(migrate_shared_media(&root).marker_written);
        assert!(!flat.exists());
        assert_eq!(fs::read(&link).unwrap(), b"data");
    }

    #[test]
    fn a_marker_that_cannot_be_written_is_an_error_in_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let shared = root.join("_shared");
        fs::create_dir(&shared).unwrap();
        let log = ta_say::capture();
        fail_next_sync(&shared);
        assert_eq!(migrate_shared_media(&root).deferred, 1);
        let said = log.take();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].starts_with(
            "ERROR - telegram_archive.migrate_shared_media - Failed to write migration marker: I/O error ("
        ));
        fail_next_sync(&shared);
        let report = repair_media_extensions(
            &root,
            std::iter::empty::<Result<MediaRow, ()>>(),
            |_, _| panic!(),
        );
        assert_eq!(report.deferred, 1);
        let said = log.take();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].starts_with(
            "ERROR - telegram_archive.repair_media_extensions - Failed to write repair marker (I/O error ("
        ));
    }
}
