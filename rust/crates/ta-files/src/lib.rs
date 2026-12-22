//! Give a finished file its name without ever replacing another one, also on
//! a disk that has neither a rename without replace nor hard links, such as
//! some FUSE mounts and network shares.
use std::{fs, io, path::Path};
use tempfile::TempPath;

/// The disk cannot do this link or rename at all. EPERM is what Linux
/// answers for a hard link on FAT, exFAT and most FUSE mounts. Where it
/// means a missing permission, the claim below fails with it as well.
pub fn refused(e: &io::Error) -> bool {
    #[cfg(unix)]
    let known = {
        use rustix::io::Errno;
        Errno::from_io_error(e).is_some_and(|n| {
            [
                Errno::NOSYS,
                Errno::OPNOTSUPP,
                Errno::NOTSUP,
                Errno::PERM,
                Errno::MLINK,
            ]
            .contains(&n)
        })
    };
    // ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED and ERROR_TOO_MANY_LINKS.
    #[cfg(windows)]
    let known = matches!(e.raw_os_error(), Some(1 | 50 | 1142));
    #[cfg(not(any(unix, windows)))]
    let known = false;
    known || e.kind() == io::ErrorKind::Unsupported
}

/// Move the complete file `staged` to the vacant name `to` on the same disk.
/// An existing `to` is AlreadyExists. On an error `staged` is deleted, unless
/// its cleanup is disabled.
pub fn publish(staged: TempPath, to: &Path) -> io::Result<()> {
    // tempfile renames without replace, then tries a hard link.
    match staged.persist_noclobber(to) {
        Ok(()) => Ok(()),
        Err(mut e) if refused(&e.error) => {
            claim(&e.path, to)?;
            e.path.disable_cleanup(true);
            Ok(())
        }
        Err(e) => Err(e.error),
    }
}

/// The last way: take the vacant name `to` with an empty file, then rename
/// `from` over that file. Only one of several processes gets the name. A kill
/// between the two steps leaves the empty file.
pub fn claim(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return claim_at(rustix::fs::CWD, from, rustix::fs::CWD, to);
    #[cfg(not(unix))]
    {
        drop(fs::File::create_new(to)?);
        let ours = || {
            to.symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.len() == 0)
        };
        let moved = if ours() {
            fs::rename(from, to)
        } else {
            Err(io::ErrorKind::AlreadyExists.into())
        };
        if moved.is_err() && ours() {
            let _ = fs::remove_file(to);
        }
        moved
    }
}

/// [`claim`] below open folders, for a caller that has pinned them.
#[cfg(unix)]
pub fn claim_at(
    from_dir: impl std::os::fd::AsFd,
    from: &Path,
    dir: impl std::os::fd::AsFd,
    to: &Path,
) -> io::Result<()> {
    use rustix::fs::{AtFlags, Mode, OFlags, fstat, openat, renameat, statat, unlinkat};
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file: fs::File = openat(&dir, to, flags, Mode::RUSR | Mode::WUSR)?.into();
    let claimed = fstat(&file)?;
    // Never touch a file somebody else put at this name meanwhile.
    let ours = || {
        statat(&dir, to, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|s| (s.st_dev, s.st_ino, s.st_size) == (claimed.st_dev, claimed.st_ino, 0))
    };
    let moved = if ours() {
        renameat(from_dir, from, &dir, to).map_err(Into::into)
    } else {
        Err(io::ErrorKind::AlreadyExists.into())
    };
    if moved.is_err() && ours() {
        let _ = unlinkat(&dir, to, AtFlags::empty());
    }
    moved
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn staged(dir: &Path, bytes: &[u8]) -> TempPath {
        let file = NamedTempFile::new_in(dir).unwrap();
        fs::write(file.path(), bytes).unwrap();
        file.into_temp_path()
    }

    /// Set `TMPDIR` to a folder on such a disk to run the last way for real.
    #[test]
    fn publish_saves_once_and_leaves_no_staged_file() {
        let root = tempfile::tempdir().unwrap();
        let to = root.path().join("file");
        publish(staged(root.path(), b"first"), &to).unwrap();
        let again = publish(staged(root.path(), b"later"), &to).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&to).unwrap(), b"first");
        assert_eq!(names(root.path()), ["file"]);
    }

    #[test]
    fn a_claim_moves_the_file_and_never_replaces_one() {
        let root = tempfile::tempdir().unwrap();
        let (from, to) = (root.path().join("from"), root.path().join("to"));
        fs::write(&from, b"first").unwrap();
        claim(&from, &to).unwrap();
        fs::write(&from, b"later").unwrap();
        // An empty file is somebody's file as well.
        let empty = root.path().join("empty");
        fs::write(&empty, b"").unwrap();
        for taken in [&to, &empty] {
            let kind = claim(&from, taken).unwrap_err().kind();
            assert_eq!(kind, io::ErrorKind::AlreadyExists);
        }
        assert_eq!(fs::read(&to).unwrap(), b"first");
        assert_eq!(fs::read(&empty).unwrap(), b"");
        assert_eq!(names(root.path()), ["empty", "from", "to"]);
    }

    #[test]
    fn a_failed_move_removes_the_claim() {
        let root = tempfile::tempdir().unwrap();
        let to = root.path().join("to");
        let kind = claim(&root.path().join("gone"), &to).unwrap_err().kind();
        assert_eq!(kind, io::ErrorKind::NotFound);
        assert_eq!(names(root.path()), [""; 0]);
    }

    /// EPERM and EACCES can also be a missing permission. The claim then fails
    /// with that error.
    #[cfg(unix)]
    #[test]
    fn a_folder_without_write_permission_is_an_error_and_stays_as_it_was() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let locked = root.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let probe = locked.join("probe");
        if fs::write(&probe, b"").is_ok() {
            fs::remove_file(probe).unwrap();
            return; // root, or a disk without permissions
        }
        let to = locked.join("to");
        let from = root.path().join("from");
        fs::write(&from, b"first").unwrap();
        let denied = io::ErrorKind::PermissionDenied;
        assert_eq!(claim(&from, &to).unwrap_err().kind(), denied);
        assert_eq!(fs::read(&from).unwrap(), b"first");
        let staged = staged(root.path(), b"first");
        assert_eq!(publish(staged, &to).unwrap_err().kind(), denied);
        assert_eq!(names(&locked), [""; 0]);
        assert_eq!(names(root.path()), ["from", "locked"]);
    }

    #[test]
    fn one_of_many_claims_of_a_name_wins_with_its_whole_file() {
        let root = tempfile::tempdir().unwrap();
        let to = root.path().join("to");
        let start = std::sync::Barrier::new(8);
        let won: Vec<u8> = std::thread::scope(|scope| {
            let all: Vec<_> = (0..8u8)
                .map(|n| {
                    let (to, start) = (&to, &start);
                    let from = root.path().join(format!("from{n}"));
                    scope.spawn(move || {
                        fs::write(&from, [n; 4096]).unwrap();
                        start.wait();
                        claim(&from, to).is_ok().then_some(n)
                    })
                })
                .collect();
            all.into_iter().filter_map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(won.len(), 1);
        assert_eq!(fs::read(&to).unwrap(), [won[0]; 4096]);
        assert_eq!(names(root.path()).len(), 8);
    }

    #[test]
    fn only_a_disk_that_cannot_do_it_is_refused() {
        #[cfg(unix)]
        {
            use rustix::io::Errno;
            for n in [Errno::NOSYS, Errno::OPNOTSUPP, Errno::PERM, Errno::MLINK] {
                assert!(refused(&n.into()), "{n:?}");
            }
            for n in [
                Errno::EXIST,
                Errno::NOSPC,
                Errno::ACCESS,
                Errno::IO,
                Errno::ROFS,
            ] {
                assert!(!refused(&n.into()), "{n:?}");
            }
        }
        assert!(refused(&io::ErrorKind::Unsupported.into()));
        assert!(!refused(&io::ErrorKind::AlreadyExists.into()));
    }
}
