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
            |path| std::fs::remove_file(path),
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

// Keep ownership until unlink succeeds. persist_noclobber can silently
// discard a failed unlink after its hard-link fallback has published.
async fn publish(
    mut temp: TempPath,
    destination: &Path,
    bytes: u64,
    rename: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
    unlink: impl FnOnce(&Path) -> std::io::Result<()>,
    sync: impl FnOnce(&Path) -> std::io::Result<()> + Send + 'static,
) -> Result<FileOutcome> {
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // Keep publication and cleanup synchronous so dropping the download
    // cannot leave a worker about to rename a cancelled transfer. Only the
    // durability barrier runs on the blocking pool, after publication.
    let flush = || {
        let parent = parent.to_path_buf();
        tokio::task::spawn_blocking(move || sync(&parent))
    };
    // A no-replace rename also works on filesystems without hard links (e.g. VFAT).
    let result = match rename(&temp, destination) {
        Ok(()) => {
            temp.disable_cleanup(true);
            flush().await.map_err(std::io::Error::other)??;
            return Ok(FileOutcome::Saved { bytes });
        }
        Err(e) if e.kind() == ErrorKind::Unsupported => std::fs::hard_link(&temp, destination),
        Err(e) => Err(e),
    };
    let outcome = match result {
        Ok(()) => FileOutcome::Saved { bytes },
        Err(e) if e.kind() == ErrorKind::AlreadyExists => FileOutcome::Exists,
        Err(e) => return Err(e.into()),
    };
    if let Err(e) = unlink(&temp)
        && e.kind() != ErrorKind::NotFound
    {
        return Err(Error::CleanupPending(temp));
    }
    temp.disable_cleanup(true);
    if matches!(outcome, FileOutcome::Saved { .. }) {
        flush().await.map_err(std::io::Error::other)??;
    }
    Ok(outcome)
}

// Syncing the staged file does not persist its name in the directory.
#[cfg(unix)]
fn sync_directory(parent: &Path) -> std::io::Result<()> {
    std::fs::File::open(parent)?.sync_all()
}

// The standard library has no portable directory flush operation.
#[cfg(not(unix))]
fn sync_directory(_: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn rename_new(source: &Path, destination: &Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use rustix::io::Errno;

    match renameat_with(CWD, source, CWD, destination, RenameFlags::NOREPLACE) {
        // The kernel may lack the syscall or the filesystem may reject the flag.
        Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => Err(ErrorKind::Unsupported.into()),
        result => result.map_err(Into::into),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn rename_new(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(ErrorKind::Unsupported.into())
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
                |source, destination| {
                    attempted_rename = true;
                    if force_link {
                        Err(ErrorKind::Unsupported.into())
                    } else {
                        rename_new(source, destination)
                    }
                },
                |path| {
                    assert!(path.exists(), "rename already consumed the staging path");
                    std::fs::remove_file(path)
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

#[tokio::test]
async fn publication_requires_a_durable_directory_entry() {
    for force_link in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("complete");
        let temp = NamedTempFile::new_in(dir.path()).unwrap().into_temp_path();
        std::fs::write(&temp, b"first").unwrap();
        let staging = temp.to_path_buf();
        let runtime_thread = std::thread::current().id();
        let expected_dir = dir.path().to_owned();
        let expected_dest = dest.clone();
        let (sent, received) = std::sync::mpsc::channel();
        let result = publish(
            temp,
            &dest,
            5,
            |from, to| {
                if force_link {
                    Err(ErrorKind::Unsupported.into())
                } else {
                    std::fs::rename(from, to)
                }
            },
            |path| std::fs::remove_file(path),
            move |parent| {
                assert_eq!(parent, expected_dir);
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
            |_, _| Err(ErrorKind::Unsupported.into()),
            |_| Err(ErrorKind::PermissionDenied.into()),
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
