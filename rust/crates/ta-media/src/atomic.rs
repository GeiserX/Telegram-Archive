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

fn sync_dir(dir: &Path) -> io::Result<()> {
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
    if dir.as_os_str().is_empty() || dir.try_exists()? {
        return Ok(());
    }
    let base = parent(dir)?;
    ensure_dir(base)?;
    match fs::create_dir(dir) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists && dir.is_dir() => (),
        Err(e) => return Err(e),
    }
    sync_dir(base)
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

pub(crate) fn copy_new(source: &Path, dest: &Path) -> io::Result<()> {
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

pub(crate) fn link_relative(source: &Path, dest: &Path) -> io::Result<()> {
    ensure_dir(parent(dest)?)?;
    symlink(relative_to(source, parent(dest)?)?, dest)?;
    sync_dir(parent(dest)?)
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
