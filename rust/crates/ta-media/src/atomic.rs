//! Atomic filesystem primitives. New entries never overwrite a concurrent winner.
use crate::layout::{parent, relative_to};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::Builder;

#[cfg(unix)]
pub(crate) use std::os::unix::fs::symlink;
#[cfg(windows)]
pub(crate) use std::os::windows::fs::symlink_file as symlink;

pub fn compute_file_hash(path: &Path) -> io::Result<String> {
    if !path.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut chunk = [0; 65536];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        digest.update(&chunk[..read]);
    }
    Ok(format!("{:x}", digest.finalize()))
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

#[cfg(all(test, unix))]
thread_local! {
    static FAIL_SYNC: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(all(test, unix))]
    if FAIL_SYNC.with_borrow_mut(|pending| pending.take_if(|path| path.as_path() == dir).is_some())
    {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    // std::fs cannot open directories for flushing on Windows.
    #[cfg(unix)]
    File::open(if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    })?
    .sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

pub(crate) fn ensure_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    // Another publisher can have created any component without syncing its
    // parent yet. Cover both the path we used and any redirected ancestors.
    #[cfg(unix)]
    {
        let absolute = std::path::absolute(if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        })?;
        let real = absolute.canonicalize()?;
        for ancestor in absolute.ancestors().skip(1) {
            sync_dir(ancestor)?;
        }
        if real != absolute {
            for ancestor in real
                .ancestors()
                .skip(1)
                .take_while(|p| !absolute.starts_with(p))
            {
                sync_dir(ancestor)?;
            }
        }
    }
    Ok(())
}

/// Stage beside the destination, sync and publish without replacing anything.
pub fn write_new(dest: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let dir = parent(dest)?;
    ensure_dir(dir)?;
    let mut tmp = Builder::new().suffix(".part").tempfile_in(dir)?;
    write(tmp.as_file_mut())?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(dest).map_err(|e| e.error)?;
    sync_dir(dir)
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
    let dir = parent(dest)?;
    ensure_dir(dir)?;
    let target = relative_to(source, dir)?;
    match symlink(target, dest) {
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

pub(crate) fn replace_prefix(old: &Path, complete: &Path, minimum: u64) -> io::Result<()> {
    let real = complete.canonicalize()?;
    let dir = parent(old)?;
    let tmp = Builder::new()
        .suffix(".part")
        .make_in(dir, |path| fs::hard_link(&real, path));
    let staged = match tmp {
        Ok(link) => link.into_temp_path(),
        Err(_) => {
            let mut file = Builder::new().suffix(".part").tempfile_in(dir)?;
            io::copy(&mut File::open(real)?, &mut file)?;
            file.as_file().sync_all()?;
            file.into_temp_path()
        }
    };
    // Lock a stable entry shared by all publishers. Locking the old file
    // itself would leave waiters holding a stale inode after the rename.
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
    let current = old.symlink_metadata()?;
    if !current.is_file() || current.len() >= minimum || !is_strict_prefix(old, &staged)? {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    staged.persist(old).map_err(|e| e.error)?;
    sync_dir(dir)
}

pub(crate) fn rename_new(source: &Path, dest: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        renameat_with(CWD, source, CWD, dest, RenameFlags::NOREPLACE)?;
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        fs::hard_link(source, dest)?;
        fs::remove_file(source)
    }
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
        File::open(&path)?.sync_all()?;
        Ok(Self { _dir: dir, path })
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{
        download::{DeclaredSize, Download, DownloadError, store_download},
        migration::migrate_shared_media,
    };

    fn fail_next_sync(dir: &Path) {
        FAIL_SYNC.with_borrow_mut(|pending| *pending = Some(dir.to_owned()));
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
    fn shared_name_reuse_propagates_sync_failure_after_link_creation() {
        let root = tempfile::tempdir().unwrap();
        let shared = root.path().join("_shared");
        fs::create_dir(&shared).unwrap();
        fs::write(shared.join("doc"), b"data").unwrap();
        let chat = root.path().join("7");
        fail_next_sync(&chat);
        let request = Download {
            account_id: 2,
            chat_id: 7,
            name: "doc",
            declared: DeclaredSize::Document(4),
            deduplicate: true,
        };
        assert!(matches!(
            store_download(root.path(), request, |_| panic!(), |_, _| panic!()),
            Err(DownloadError::Io(io::ErrorKind::PermissionDenied))
        ));
        assert!(chat.join("doc").is_symlink());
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
}
