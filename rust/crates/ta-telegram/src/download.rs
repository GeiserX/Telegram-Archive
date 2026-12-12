use crate::{Backup, Error, Result, tl};
use grammers_client::media::Downloadable;
use std::{io::ErrorKind, path::Path, time::Duration};
use tempfile::{NamedTempFile, TempPath};
use tl::{
    enums::{InputFileLocation, upload::File},
    functions::upload::GetFile,
};
use tokio::{io::AsyncWriteExt, time::timeout};

const CHUNK: i32 = 512 * 1024;

pub struct Download {
    pub location: InputFileLocation,
    pub dc: Option<i32>,
    pub expected_bytes: Option<u64>,
    pub max_bytes: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum FileOutcome {
    Saved {
        bytes: u64,
    },
    /// The caller must validate any pre-existing destination independently.
    Exists,
}

struct Remote<'a>(&'a InputFileLocation, i32);

impl Downloadable for Remote<'_> {
    fn to_raw_input_location(&self) -> Option<InputFileLocation> {
        Some(self.0.clone())
    }
    fn dc_id(&self) -> Option<i32> {
        Some(self.1)
    }
}

impl Backup<'_> {
    /// Stage in the destination directory. The temp path owns cleanup even
    /// when a timeout or a cancelled future interrupts a partial transfer.
    pub async fn download(&self, source: &Download, destination: &Path) -> Result<FileOutcome> {
        if source.max_bytes == 0
            || source.max_bytes > i64::MAX as u64
            || source
                .expected_bytes
                .is_some_and(|n| n == 0 || n > source.max_bytes)
        {
            return Err(Error::Size);
        }
        match destination.symlink_metadata() {
            Ok(_) => return Ok(FileOutcome::Exists),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let parent = destination.parent().ok_or(Error::Invalid("destination"))?;
        let (file, temp) = NamedTempFile::new_in(parent)?.into_parts();
        let mut file = tokio::fs::File::from_std(file);
        let home = self.session.home_dc_id().map_err(|_| Error::Store)?;
        let mut dc = source.dc.unwrap_or(home);
        let mut migrated = false;
        let mut bytes = 0;
        loop {
            let request = GetFile {
                precise: false,
                cdn_supported: false,
                location: source.location.clone(),
                offset: bytes as i64,
                limit: CHUNK,
            };
            let chunk = match self.read_in(dc, &request).await {
                Ok(File::File(file)) => file.bytes,
                Ok(File::CdnRedirect(_)) => return Err(Error::Cdn),
                Err(Error::Rpc {
                    code: 303,
                    name,
                    value: Some(target),
                }) if name == "FILE_MIGRATE" && !migrated => {
                    migrated = true;
                    dc = i32::try_from(target).map_err(|_| Error::Protocol)?;
                    continue;
                }
                // Delegate secondary DC authorization to grammers itself.
                // Bound its internal migration loop and resume at this offset.
                Err(Error::Unauthorized) if dc != home => {
                    let client = &self.account.ok_or(Error::Unauthorized)?.client;
                    self.secondary_chunk(bytes, |index| async move {
                        client
                            .iter_download(&Remote(&source.location, dc))
                            .chunk_size(CHUNK)
                            .skip_chunks(index)
                            .next()
                            .await
                    })
                    .await?
                }
                Err(e) => return Err(e),
            };
            bytes += chunk.len() as u64;
            if chunk.len() > CHUNK as usize
                || bytes > source.expected_bytes.unwrap_or(source.max_bytes)
            {
                return Err(Error::Size);
            }
            file.write_all(&chunk).await?;
            if chunk.len() < CHUNK as usize || Some(bytes) == source.expected_bytes {
                break;
            }
        }
        if bytes == 0 || source.expected_bytes.is_some_and(|n| bytes != n) {
            return Err(Error::Size);
        }
        file.flush().await?;
        file.sync_all().await?;
        drop(file);
        publish(
            temp,
            destination,
            bytes,
            rename_new,
            unlink_temp,
            sync_directory,
        )
        .await
    }

    // An iterator can consume its request on failure. Start each attempt
    // with a fresh iterator at the first chunk not yet written.
    pub(super) async fn secondary_chunk<F>(
        &self,
        bytes: u64,
        mut attempt: impl FnMut(i32) -> F,
    ) -> Result<Vec<u8>>
    where
        F: Future<Output = grammers_client::Result<Option<Vec<u8>>>>,
    {
        let index = i32::try_from(bytes / CHUNK as u64).map_err(|_| Error::Size)?;
        let mut failures = 0;
        loop {
            let failure = match timeout(Duration::from_secs(60), attempt(index)).await {
                Ok(Ok(chunk)) => return Ok(chunk.unwrap_or_default()),
                Ok(Err(error)) => self.read_error(error),
                Err(_) => Error::Disconnected,
            };
            self.retry.wait(failures, failure).await?;
            failures += 1;
        }
    }
}

#[cfg(unix)]
type Directory = std::fs::File;
#[cfg(not(unix))]
struct Directory;

use publication::{link_new, rename_new, unlink_temp};

#[cfg(unix)]
fn publication_parent(destination: &Path) -> &Path {
    destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

// Keep ownership until unlink succeeds. persist_noclobber can silently
// discard a failed unlink after its hard-link fallback has published.
async fn publish(
    mut temp: TempPath,
    destination: &Path,
    bytes: u64,
    rename: impl FnOnce(&Directory, &Path, &Path) -> std::io::Result<()>,
    unlink: impl FnOnce(&Directory, &Path) -> std::io::Result<()>,
    sync: impl FnOnce(&Directory) -> std::io::Result<()> + Send + 'static,
) -> Result<FileOutcome> {
    // Rotation can replace the parent path between publication and sync.
    // Pin it before publishing and move that same handle to the worker.
    #[cfg(unix)]
    let dir = Directory::open(publication_parent(destination))?;
    #[cfg(not(unix))]
    let dir = Directory;

    // Keep publication and cleanup synchronous so dropping the download
    // cannot leave a worker about to rename a cancelled transfer.
    // A no-replace rename also works on filesystems without hard links (e.g. VFAT).
    let result = rename(&dir, &temp, destination);
    let renamed = result.is_ok();
    let result = match result {
        Err(e) if e.kind() == ErrorKind::Unsupported => link_new(&dir, &temp, destination),
        result => result,
    };
    let outcome = match result {
        Ok(()) => FileOutcome::Saved { bytes },
        Err(e) if e.kind() == ErrorKind::AlreadyExists => FileOutcome::Exists,
        Err(e) => return Err(e.into()),
    };
    if !renamed
        && let Err(e) = unlink(&dir, &temp)
        && e.kind() != ErrorKind::NotFound
    {
        return Err(Error::CleanupPending(temp));
    }
    temp.disable_cleanup(true);
    if matches!(outcome, FileOutcome::Saved { .. }) {
        tokio::task::spawn_blocking(move || sync(&dir))
            .await
            .map_err(std::io::Error::other)??;
    }
    Ok(outcome)
}

// Syncing the staged file does not persist its name in the directory.
#[cfg(unix)]
fn sync_directory(dir: &Directory) -> std::io::Result<()> {
    dir.sync_all()
}

// The standard library has no portable directory flush operation.
#[cfg(not(unix))]
fn sync_directory(_: &Directory) -> std::io::Result<()> {
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
mod publication {
    use super::{Directory, ErrorKind, Path};
    use rustix::fs::{AtFlags, RenameFlags, linkat, renameat_with, unlinkat};
    use rustix::io::Errno;

    // Both entries are in the staging directory. Absolute paths would
    // bypass the directory descriptor even with the *at calls.
    fn name(path: &Path) -> std::io::Result<&std::ffi::OsStr> {
        // file_name normalizes a trailing slash or "/." into a file target.
        let raw = path.as_os_str().as_encoded_bytes();
        if raw.ends_with(b"/") || raw.ends_with(b"/.") {
            return Err(ErrorKind::InvalidInput.into());
        }
        path.file_name()
            .ok_or_else(|| ErrorKind::InvalidInput.into())
    }

    pub(super) fn rename_new(dir: &Directory, src: &Path, dst: &Path) -> std::io::Result<()> {
        match renameat_with(dir, name(src)?, dir, name(dst)?, RenameFlags::NOREPLACE) {
            // The kernel may lack the syscall or the filesystem may reject the flag.
            Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => {
                Err(ErrorKind::Unsupported.into())
            }
            result => result.map_err(Into::into),
        }
    }

    pub(super) fn link_new(dir: &Directory, src: &Path, dst: &Path) -> std::io::Result<()> {
        linkat(dir, name(src)?, dir, name(dst)?, AtFlags::empty()).map_err(Into::into)
    }

    pub(super) fn unlink_temp(dir: &Directory, src: &Path) -> std::io::Result<()> {
        unlinkat(dir, name(src)?, AtFlags::empty()).map_err(Into::into)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
mod publication {
    use super::{Directory, ErrorKind, Path};

    pub(super) fn rename_new(_: &Directory, _: &Path, _: &Path) -> std::io::Result<()> {
        Err(ErrorKind::Unsupported.into())
    }

    pub(super) fn link_new(_dir: &Directory, src: &Path, dst: &Path) -> std::io::Result<()> {
        std::fs::hard_link(src, dst)?;
        // Without rustix, reject a detectable parent swap during the path-based link.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let opened = _dir.metadata()?;
            let current = super::publication_parent(dst).metadata()?;
            if (opened.dev(), opened.ino()) != (current.dev(), current.ino()) {
                return Err(ErrorKind::InvalidInput.into());
            }
        }
        Ok(())
    }

    pub(super) fn unlink_temp(_: &Directory, src: &Path) -> std::io::Result<()> {
        std::fs::remove_file(src)
    }
}

#[tokio::test]
async fn publication_saves_once_and_preserves_the_winner() {
    for force_link in [false, true] {
        let parent = tempfile::tempdir().unwrap();
        let dest = parent.path().join("finished");
        for (data, expected) in [
            (b"first", FileOutcome::Saved { bytes: 5 }),
            (b"later", FileOutcome::Exists),
        ] {
            let temp = NamedTempFile::new_in(parent.path())
                .unwrap()
                .into_temp_path();
            std::fs::write(&temp, data).unwrap();
            let staging = temp.to_path_buf();
            let mut attempted_rename = false;
            let outcome = publish(
                temp,
                &dest,
                5,
                |dir, source, destination| {
                    attempted_rename = true;
                    if force_link {
                        Err(ErrorKind::Unsupported.into())
                    } else {
                        rename_new(dir, source, destination)
                    }
                },
                |dir, path| {
                    assert!(path.exists(), "rename already consumed the staging path");
                    unlink_temp(dir, path)
                },
                sync_directory,
            )
            .await
            .unwrap();
            assert!(attempted_rename);
            assert_eq!(outcome, expected);
            assert!(!staging.exists());
            assert_eq!(std::fs::read(&dest).unwrap(), b"first");
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
#[tokio::test]
async fn publication_preserves_directory_only_destinations() {
    let root = tempfile::tempdir().unwrap();
    for suffix in ["missing/", "missing/."] {
        let temp = NamedTempFile::new_in(root.path()).unwrap().into_temp_path();
        std::fs::write(&temp, b"first").unwrap();
        let result = publish(
            temp,
            &root.path().join(suffix),
            5,
            rename_new,
            unlink_temp,
            sync_directory,
        )
        .await;
        assert!(result.is_err());
        assert!(!root.path().join("missing").exists());
    }
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
#[tokio::test]
async fn publication_and_sync_follow_the_open_directory_across_rotation() {
    use std::{fs, os::unix::fs::MetadataExt};

    for force_link in [false, true] {
        for rotate_before in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let live = root.path().join("live");
            let moved = root.path().join("moved");
            fs::create_dir(&live).unwrap();
            let original = live.metadata().unwrap();
            let temp = NamedTempFile::new_in(&live).unwrap().into_temp_path();
            fs::write(&temp, b"first").unwrap();
            let staging = temp.to_path_buf();
            let rotate = || {
                fs::rename(&live, &moved).unwrap();
                fs::create_dir(&live).unwrap();
                fs::write(&staging, b"replacement").unwrap();
            };
            let result = publish(
                temp,
                &live.join("finished"),
                5,
                |dir, from, to| {
                    if rotate_before {
                        rotate();
                    }
                    if force_link {
                        return Err(ErrorKind::Unsupported.into());
                    }
                    rename_new(dir, from, to)?;
                    if !rotate_before {
                        rotate();
                    }
                    Ok(())
                },
                |dir, path| {
                    if !rotate_before {
                        rotate();
                    }
                    unlink_temp(dir, path)
                },
                move |dir| {
                    let synced = dir.metadata()?;
                    assert_eq!(
                        (synced.dev(), synced.ino()),
                        (original.dev(), original.ino())
                    );
                    sync_directory(dir)
                },
            )
            .await
            .unwrap();
            assert_eq!(result, FileOutcome::Saved { bytes: 5 });
            assert_eq!(fs::read(moved.join("finished")).unwrap(), b"first");
            assert!(!moved.join(staging.file_name().unwrap()).exists());
            assert!(!live.join("finished").exists());
            assert_eq!(fs::read(&staging).unwrap(), b"replacement");
        }
    }
}

#[tokio::test]
async fn publication_requires_a_durable_directory_entry() {
    for force_link in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("complete");
        let temp = NamedTempFile::new_in(dir.path()).unwrap().into_temp_path();
        std::fs::write(&temp, b"first").unwrap();
        let staging = temp.to_path_buf();
        let runtime_thread = std::thread::current().id();
        let expected_dest = dest.clone();
        let (sent, received) = std::sync::mpsc::channel();
        let result = publish(
            temp,
            &dest,
            5,
            |dir, from, to| {
                if force_link {
                    Err(ErrorKind::Unsupported.into())
                } else {
                    rename_new(dir, from, to)
                }
            },
            unlink_temp,
            move |_| {
                assert!(!staging.exists());
                assert_eq!(std::fs::read(&expected_dest).unwrap(), b"first");
                sent.send(std::thread::current().id()).unwrap();
                Err(ErrorKind::PermissionDenied.into())
            },
        )
        .await;
        assert_ne!(received.try_recv().unwrap(), runtime_thread);
        assert!(result.is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"first");
    }
}

#[tokio::test]
async fn publication_retains_cleanup_on_unlink_failure_and_never_replaces() {
    let parent = tempfile::tempdir().unwrap();
    let dest = parent.path().join("finished");
    for bytes in [b"first", b"later"] {
        let temp = NamedTempFile::new_in(parent.path())
            .unwrap()
            .into_temp_path();
        std::fs::write(&temp, bytes).unwrap();
        let staging = temp.to_path_buf();
        let result = publish(
            temp,
            &dest,
            5,
            |_, _, _| Err(ErrorKind::Unsupported.into()),
            |_, _| Err(ErrorKind::PermissionDenied.into()),
            sync_directory,
        )
        .await;
        assert!(matches!(result, Err(Error::CleanupPending(_))));
        assert!(staging.exists());
        drop(result);
        assert!(!staging.exists());
        assert_eq!(std::fs::read(&dest).unwrap(), b"first");
    }
}

impl Download {
    pub fn document(document: &tl::types::Document, max_bytes: u64) -> Result<Self> {
        let size = u64::try_from(document.size).map_err(|_| Error::Size)?;
        Ok(Self {
            location: tl::types::InputDocumentFileLocation {
                id: document.id,
                access_hash: document.access_hash,
                file_reference: document.file_reference.clone(),
                thumb_size: String::new(),
            }
            .into(),
            dc: Some(document.dc_id),
            expected_bytes: Some(size),
            max_bytes,
        })
    }

    /// Select the largest remotely downloadable size. A progressive size
    /// stores cumulative byte offsets, with the final offset giving its length.
    pub fn photo(photo: &tl::types::Photo, max_bytes: u64) -> Result<Self> {
        use tl::enums::PhotoSize;
        let (size, thumb_size) = photo
            .sizes
            .iter()
            .filter_map(|item| {
                let size = match item {
                    PhotoSize::Size(s) => s.size,
                    PhotoSize::Progressive(s) => *s.sizes.last()?,
                    _ => return None,
                };
                (size > 0).then(|| (size as u64, item.r#type()))
            })
            .max_by_key(|(size, _)| *size)
            .ok_or(Error::Size)?;
        Ok(Self {
            location: tl::types::InputPhotoFileLocation {
                id: photo.id,
                access_hash: photo.access_hash,
                file_reference: photo.file_reference.clone(),
                thumb_size,
            }
            .into(),
            dc: Some(photo.dc_id),
            expected_bytes: Some(size),
            max_bytes,
        })
    }
}

impl Backup<'_> {
    /// Data center for Telegram-rendered map previews.
    pub async fn webfile_dc(&self) -> Result<i32> {
        let tl::enums::Config::Config(config) =
            self.read(&tl::functions::help::GetConfig {}).await?;
        if config.webfile_dc_id <= 0 {
            return Err(Error::Reply("missing web file DC"));
        }
        Ok(config.webfile_dc_id)
    }

    /// Raw bounded web-file page for the map renderer. An unauthorized
    /// secondary DC is surfaced to the caller.
    pub async fn map_chunk(
        &self,
        dc: i32,
        location: &tl::types::InputWebFileGeoPointLocation,
        offset: i32,
    ) -> Result<tl::types::upload::WebFile> {
        const MAX: i32 = 4 * 1024 * 1024;
        if dc <= 0 || !(0..MAX).contains(&offset) || offset % CHUNK != 0 {
            return Err(Error::Invalid("map page"));
        }
        let tl::enums::upload::WebFile::File(file) = self
            .read_in(
                dc,
                &tl::functions::upload::GetWebFile {
                    location: location.clone().into(),
                    offset,
                    limit: CHUNK,
                },
            )
            .await?;
        if !(1..=MAX).contains(&file.size)
            || file.bytes.len() as i32 != CHUNK.min(file.size - offset)
        {
            return Err(Error::Size);
        }
        Ok(file)
    }
}
