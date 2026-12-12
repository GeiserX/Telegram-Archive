//! Atomic filesystem primitives. New entries never overwrite a concurrent winner.
use crate::layout::{entry, parent, relative_to};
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

/// Stage beside the destination, sync and publish without replacing anything.
pub fn write_new(dest: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let dir = parent(dest)?;
    fs::create_dir_all(dir)?;
    let mut tmp = Builder::new().suffix(".part").tempfile_in(dir)?;
    write(tmp.as_file_mut())?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(dest).map_err(|e| e.error)?;
    Ok(())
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
    fs::create_dir_all(parent(dest)?)?;
    match fs::hard_link(&real, dest) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => copy_new(&real, dest),
        result => result,
    }
}

pub(crate) fn link_relative(source: &Path, dest: &Path) -> io::Result<()> {
    fs::create_dir_all(parent(dest)?)?;
    symlink(relative_to(source, parent(dest)?)?, dest)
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

pub(crate) fn replace_prefix(old: &Path, complete: &Path) -> io::Result<()> {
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
    if !old.symlink_metadata()?.is_file() || !is_strict_prefix(old, &staged)? {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    staged.persist(old).map_err(|e| e.error)?;
    Ok(())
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
        fs::create_dir_all(dir)?;
        let dir = Builder::new()
            .prefix(".download-")
            .suffix(".part")
            .tempdir_in(dir)?;
        let requested = dir.path().join("media.part");
        let actual = download(&requested)?;
        let path = match actual {
            Some(actual) if entry(&actual)?.is_some() => actual,
            _ => requested,
        };
        if parent(&path)?.canonicalize()? != dir.path().canonicalize()?
            || !path.symlink_metadata()?.is_file()
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        File::open(&path)?.sync_all()?;
        Ok(Self { _dir: dir, path })
    }
}
