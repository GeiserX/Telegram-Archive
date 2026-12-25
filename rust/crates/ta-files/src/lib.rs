//! Give a finished file its name without ever replacing another one, also on
//! a disk that has neither a rename without replace nor hard links, such as
//! some FUSE mounts and network shares.
use std::{
    fmt, io,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
};
use tempfile::{PathPersistError, TempPath};

/// The disk cannot do this link or rename at all. EPERM is what Linux
/// answers for a hard link on FAT, exFAT and most FUSE mounts. Where it
/// means a missing permission, the last rename fails with it as well.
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

/// The system refused access to a folder of the archive or to a file in it.
/// [denied] puts it into an [io::Error], so the kind stays as it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Denied(PathBuf);

impl Denied {
    pub fn of(e: &io::Error) -> Option<Self> {
        e.get_ref()?.downcast_ref().cloned()
    }
}

impl From<Denied> for io::Error {
    fn from(e: Denied) -> Self {
        Self::new(io::ErrorKind::PermissionDenied, e)
    }
}

impl std::error::Error for Denied {}

/// For the log: never a file name, and never the chat id that names a folder.
impl fmt::Display for Denied {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = |p: &Path| p.file_name().and_then(|n| n.to_str()).map(str::to_owned);
        // A download is staged in a folder of its own inside the chat folder.
        let staged = name(&self.0).is_some_and(|n| n.starts_with(".download-"));
        let dir = self.0.parent().filter(|_| staged).unwrap_or(&self.0);
        let (inside, folder) = match dir.parent() {
            Some(parent)
                if name(dir).is_some_and(|n| n.parse::<i64>().is_ok())
                    && name(parent).as_deref() != Some("_shared") =>
            {
                ("a folder in ", parent)
            }
            _ => ("", dir),
        };
        write!(
            f,
            "I/O error (PermissionDenied) in {inside}{}. ",
            folder.display()
        )?;
        #[cfg(unix)]
        write!(
            f,
            "This program runs as UID {}, and that user",
            rustix::process::geteuid().as_raw()
        )?;
        #[cfg(not(unix))]
        f.write_str("The user this program runs as")?;
        f.write_str(" must be able to read and write this folder and its files.")
    }
}

/// Name the folder in an error of the system about `dir` or a file in it.
/// Where `dir` is not there or not reachable, the nearest folder above it
/// refused. A bare kind is a check of our own and stays as it is.
pub fn denied(dir: &Path, e: io::Error) -> io::Error {
    let ours = e.raw_os_error().is_none() && e.get_ref().is_none();
    if e.kind() != io::ErrorKind::PermissionDenied || ours || Denied::of(&e).is_some() {
        return e;
    }
    let folder = dir.ancestors().find(|d| d.is_dir()).unwrap_or(dir);
    Denied(folder.to_owned()).into()
}

/// A staged file for the archive. It gets the mode of any new file, 0666 less
/// the umask, because the viewer can run as another user. tempfile alone
/// makes it 0600.
pub fn builder() -> tempfile::Builder<'static, 'static> {
    #[allow(unused_mut)]
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    builder
}

/// Move the complete file `staged` to the vacant name `to` on the same disk.
/// An existing `to` is AlreadyExists. On an error `staged` is deleted, unless
/// its cleanup is disabled. Close the file first: Windows and some network
/// shares do not rename an open one.
pub fn publish(staged: TempPath, to: &Path) -> io::Result<()> {
    // tempfile renames without replace, then tries a hard link.
    publish_by(staged, |from| from.persist_noclobber(to), to)
}

fn publish_by(
    staged: TempPath,
    first: impl FnOnce(TempPath) -> Result<(), PathPersistError>,
    to: &Path,
) -> io::Result<()> {
    match first(staged) {
        Err(mut e) if refused(&e.error) => {
            rename_new(&e.path, to)?;
            e.path.disable_cleanup(true);
            Ok(())
        }
        result => result.map_err(|e| e.error),
    }
}

/// Rename `from` to the vacant name `to`. Where the disk has no rename
/// without replace, look first and then rename. Another program that takes
/// the name between these two steps loses its file, as with every
/// `os.replace` of 9.x. A kill leaves the file under one of the two names.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(unix)]
    return rename_new_at(rustix::fs::CWD, from, rustix::fs::CWD, to);
    #[cfg(not(unix))]
    {
        let mut source = TempPath::try_from_path(from)?;
        source.disable_cleanup(true);
        match source.persist_noclobber(to) {
            Err(e) if refused(&e.error) => {
                if_vacant(|| to.symlink_metadata(), || std::fs::rename(from, to))
            }
            result => result.map_err(|e| e.error),
        }
    }
}

/// [`rename_new`] below open folders, for a caller that has pinned them.
#[cfg(unix)]
pub fn rename_new_at(
    from_dir: impl std::os::fd::AsFd,
    from: &Path,
    dir: impl std::os::fd::AsFd,
    to: &Path,
) -> io::Result<()> {
    use rustix::fs::{AtFlags, renameat, statat};
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        use rustix::{fs::RenameFlags, io::Errno};
        match rustix::fs::renameat_with(&from_dir, from, &dir, to, RenameFlags::NOREPLACE) {
            // The kernel or the disk does not know the flag.
            Err(Errno::INVAL) => {}
            Err(e) if refused(&e.into()) => {}
            result => return result.map_err(Into::into),
        }
    }
    if_vacant(
        || statat(&dir, to, AtFlags::SYMLINK_NOFOLLOW).map_err(Into::into),
        || renameat(&from_dir, from, &dir, to).map_err(Into::into),
    )
}

fn if_vacant<T>(
    look: impl FnOnce() -> io::Result<T>,
    rename: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    // Two downloads of this process never take the same name between the two
    // steps. exFAT on macOS always comes this way.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    match look() {
        Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => rename(),
        Err(e) => Err(e),
    }
}

#[cfg(all(unix, any(test, feature = "test-hooks")))]
pub mod testing {
    use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

    /// The file has the mode that a plain create gives in its folder.
    pub fn assert_plain_mode(path: &Path) {
        let probe = path.with_file_name("mode-probe");
        fs::File::create_new(&probe).unwrap();
        let mode = |p: &Path| p.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(path), mode(&probe), "{}", path.display());
        fs::remove_file(probe).unwrap();
    }

    /// Run these tests of the calling test program again, each time in a
    /// process with another umask.
    pub fn under_umasks(tests: &[&str]) {
        for umask in ["022", "077"] {
            let run = Command::new("sh")
                .args(["-c", r#"umask "$0" && exec "$@""#, umask])
                .arg(std::env::current_exe().unwrap())
                .arg("--exact")
                .args(tests)
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&run.stdout);
            let ran = text.contains(&format!("{} passed", tests.len()));
            assert!(run.status.success() && ran, "umask {umask}: {text}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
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

    /// What a disk without links and without such a rename answers.
    #[cfg(unix)]
    fn no_such_operation(path: TempPath) -> Result<(), PathPersistError> {
        let error = rustix::io::Errno::PERM.into();
        Err(PathPersistError { error, path })
    }
    #[cfg(not(unix))]
    fn no_such_operation(path: TempPath) -> Result<(), PathPersistError> {
        let error = io::ErrorKind::Unsupported.into();
        Err(PathPersistError { error, path })
    }

    /// Set `TMPDIR` to a folder on such a disk to run the last way for real.
    #[test]
    fn the_last_way_saves_once_and_never_replaces_a_file() {
        let root = tempfile::tempdir().unwrap();
        let to = root.path().join("file");
        let save = |bytes| publish_by(staged(root.path(), bytes), no_such_operation, &to);
        save(b"first").unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"first");
        // An empty file is somebody's file as well.
        for kept in [b"first".as_slice(), b""] {
            fs::write(&to, kept).unwrap();
            let kind = save(b"later").unwrap_err().kind();
            assert_eq!(kind, io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(&to).unwrap(), kept);
            assert_eq!(names(root.path()), ["file"]);
        }
    }

    #[test]
    fn a_kill_before_the_last_rename_leaves_nothing_at_the_final_name() {
        let root = tempfile::tempdir().unwrap();
        let to = root.path().join("to");
        let error = if_vacant(
            || to.symlink_metadata(),
            || {
                assert_eq!(names(root.path()), [""; 0]);
                Err(io::ErrorKind::Interrupted.into())
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        for taken in ["first", ""] {
            fs::write(&to, taken).unwrap();
            let kind = if_vacant(|| to.symlink_metadata(), || unreachable!()).unwrap_err();
            assert_eq!(kind.kind(), io::ErrorKind::AlreadyExists);
        }
        let gone = root.path().join("gone");
        let kind = rename_new(&gone, &root.path().join("new")).unwrap_err();
        assert_eq!(kind.kind(), io::ErrorKind::NotFound);
        assert_eq!(names(root.path()), ["to"]);
    }

    /// Without the turn, the second save renames first and is then replaced.
    #[test]
    fn two_saves_at_once_keep_the_first_file() {
        let root = tempfile::tempdir().unwrap();
        let to = root.path().join("to");
        let first = staged(root.path(), b"first");
        let later = staged(root.path(), b"later");
        std::thread::scope(|scope| {
            let mut second = None;
            if_vacant(
                || to.symlink_metadata(),
                || {
                    second =
                        Some(scope.spawn(|| {
                            if_vacant(|| to.symlink_metadata(), || fs::rename(&later, &to))
                        }));
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    fs::rename(&first, &to)
                },
            )
            .unwrap();
            let kind = second.unwrap().join().unwrap().unwrap_err().kind();
            assert_eq!(kind, io::ErrorKind::AlreadyExists);
        });
        assert_eq!(fs::read(&to).unwrap(), b"first");
    }

    /// EPERM can also be a missing permission. The last way then fails with
    /// the real error.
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
        assert_eq!(rename_new(&from, &to).unwrap_err().kind(), denied);
        assert_eq!(fs::read(&from).unwrap(), b"first");
        let staged = staged(root.path(), b"first");
        let error = publish_by(staged, no_such_operation, &to).unwrap_err();
        assert_eq!(error.kind(), denied);
        assert_eq!(names(&locked), [""; 0]);
        assert_eq!(names(root.path()), ["from", "locked"]);
    }

    #[test]
    fn a_refused_folder_is_named_without_a_file_or_a_chat() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        for dir in [
            "-1001234567890/.download-x.part",
            "_shared/12",
            "_shared/ab",
            "_shared/.download-x.part",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let system = || io::Error::new(io::ErrorKind::PermissionDenied, "the system");
        #[cfg(unix)]
        let who = format!(
            "This program runs as UID {}, and that user",
            rustix::process::geteuid().as_raw()
        );
        #[cfg(not(unix))]
        let who = "The user this program runs as";
        let shown = root.display();
        let shared = root.join("_shared");
        for (dir, place) in [
            ("_shared", format!("{}", shared.display())),
            ("_shared/12", format!("{}", shared.join("12").display())),
            ("_shared/ab", format!("{}", shared.join("ab").display())),
            // A folder that is not there yet: the one above refused it.
            ("_shared/cd", format!("{}", shared.display())),
            ("7", format!("{shown}")),
            ("-1001234567890", format!("a folder in {shown}")),
            (
                "-1001234567890/.download-x.part",
                format!("a folder in {shown}"),
            ),
            ("_shared/.download-x.part", format!("{}", shared.display())),
        ] {
            // One part at a time, so that Windows shows its own separator.
            let path = dir
                .split('/')
                .fold(root.to_path_buf(), |p, part| p.join(part));
            let error = denied(&path, system());
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            // The first folder named stays.
            let error = denied(root, error);
            assert_eq!(
                Denied::of(&error).unwrap().to_string(),
                format!(
                    "I/O error (PermissionDenied) in {place}. {who} must be able to read and write this folder and its files."
                )
            );
        }
        // Another failure, and a check of our own, stay as they are.
        for error in [
            io::Error::new(io::ErrorKind::StorageFull, "the system"),
            io::ErrorKind::PermissionDenied.into(),
        ] {
            assert_eq!(Denied::of(&denied(root, error)), None);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_new_file_gets_the_mode_of_any_new_file() {
        let root = tempfile::tempdir().unwrap();
        let to = root.path().join("file");
        let file = builder().tempfile_in(root.path()).unwrap();
        publish(file.into_temp_path(), &to).unwrap();
        testing::assert_plain_mode(&to);
    }

    #[cfg(unix)]
    #[test]
    fn new_files_follow_the_umask() {
        testing::under_umasks(&["tests::a_new_file_gets_the_mode_of_any_new_file"]);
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
