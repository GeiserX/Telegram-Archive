use crate::{Backup, Error, Options, Result, Retry, tl};
use futures_util::{StreamExt, stream};
use std::{
    io::{ErrorKind, SeekFrom},
    path::Path,
};
#[cfg(test)]
use tempfile::NamedTempFile;
use tempfile::TempPath;
use tl::{
    enums::{InputFileLocation, upload::File},
    functions::upload::GetFile,
};
use tokio::{
    fs::File as Staging,
    io::{AsyncSeekExt, AsyncWriteExt},
};

mod cdn;
#[cfg(test)]
mod tests;

const CHUNK: i32 = 512 * 1024;
const MIB: u64 = 1024 * 1024;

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

/// Opt in to a bounded window of independent GetFile requests on the account pool.
#[derive(Clone, Copy)]
pub struct Parallel {
    pub min_bytes: u64,
    /// The active download window is limited to two through eight requests.
    pub requests: usize,
    pub part_bytes: i32,
}

impl Default for Parallel {
    fn default() -> Self {
        Self {
            min_bytes: 20 * MIB,
            requests: 4,
            part_bytes: CHUNK,
        }
    }
}

impl Parallel {
    fn validate(self) -> Result<()> {
        if !(4096..=CHUNK).contains(&self.part_bytes)
            || self.part_bytes % 4096 != 0
            || MIB as i32 % self.part_bytes != 0
        {
            return Err(Error::Invalid("download part size"));
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct DownloadOptions<'a> {
    pub parallel: Option<Parallel>,
    /// Supply the same application ID and proxy settings used to open the account.
    /// CDN sockets are isolated from the account pool and never inherit its keys.
    pub cdn: Option<&'a Options>,
}

impl Backup<'_> {
    async fn media_read<R: tl::RemoteCall>(&self, dc: i32, request: &R) -> Result<R::Return> {
        if dc <= 0 {
            return Err(Error::Invalid("media DC"));
        }
        match self.read_in(dc, request).await {
            Err(Error::Rpc {
                code: 401, name, ..
            }) if name == "AUTH_KEY_UNREGISTERED" => {}
            result => return result,
        }
        // The session's DcOption drops the CDN flag. Only the authenticated
        // home DC can tell us whether a target may receive account authorization.
        let tl::enums::Config::Config(config) =
            self.read(&tl::functions::help::GetConfig {}).await?;
        let mut regular = false;
        for tl::enums::DcOption::Option(route) in config.dc_options {
            if route.id == dc {
                if route.cdn {
                    return Err(Error::Cdn);
                }
                regular |= !route.media_only && !route.tcpo_only;
            }
        }
        if !regular {
            return Err(Error::Unauthorized);
        }
        let once = self.with_retry(Retry::ONCE);
        let tl::enums::auth::ExportedAuthorization::Authorization(export) = once
            .read(&tl::functions::auth::ExportAuthorization { dc_id: dc })
            .await?;
        let auth = once
            .read_in(
                dc,
                &tl::functions::auth::ImportAuthorization {
                    id: export.id,
                    bytes: export.bytes,
                },
            )
            .await?;
        if !matches!(auth, tl::enums::auth::Authorization::Authorization(ref a)
            if a.user.id() == export.id
                && self.account.is_none_or(|account| account.me().id() == export.id))
        {
            return Err(Error::Unauthorized);
        }
        self.read_in(dc, request).await
    }

    /// Direct, serial downloads by default. Use download_with for CDN or parallel reads.
    pub async fn download(&self, source: &Download, destination: &Path) -> Result<FileOutcome> {
        self.download_with(source, destination, &DownloadOptions::default())
            .await
    }

    /// Read a small file, such as a thumbnail, whole. One plain read, with
    /// no reference refresh and no retry. Any failure is None.
    pub async fn read_small(&self, source: &Download) -> Option<Vec<u8>> {
        let temp = tempfile::tempdir().ok()?;
        let path = temp.path().join("small");
        // A still is optional: one request, never the reader's retry loop.
        match self.with_retry(Retry::ONCE).download(source, &path).await {
            Ok(FileOutcome::Saved { bytes }) if Some(bytes) == source.expected_bytes => {}
            _ => return None,
        }
        let bytes = tokio::fs::read(&path).await.ok()?;
        (Some(bytes.len() as u64) == source.expected_bytes).then_some(bytes)
    }

    /// All transports share one private staging path. Dropping this future
    /// drops outstanding reads and unlinks the staging path before publication.
    pub async fn download_with(
        &self,
        source: &Download,
        destination: &Path,
        options: &DownloadOptions<'_>,
    ) -> Result<FileOutcome> {
        if source.max_bytes == 0
            || source.max_bytes > i64::MAX as u64
            || source.expected_bytes.is_some_and(|n| n > source.max_bytes)
        {
            return Err(Error::Size);
        }
        if let Some(p) = options.parallel {
            p.validate()?;
        }
        if let Some(cdn) = options.cdn {
            // The disposable CDN sender doesn't go through the account pool.
            cdn.validate_proxy()?;
            if let Some(account) = self.account {
                account.validate_cdn_route(cdn)?;
            }
        }
        match destination.symlink_metadata() {
            Ok(_) => return Ok(FileOutcome::Exists),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        let parent = destination.parent().ok_or(Error::Invalid("destination"))?;
        let (file, temp) = tempfile::Builder::new()
            .suffix(".part")
            .tempfile_in(parent)?
            .into_parts();
        let mut file = Staging::from_std(file);
        let dc = source
            .dc
            .unwrap_or(self.session.home_dc_id().map_err(|_| Error::Store)?);
        // As in 9.x, a file declared as 0 bytes is an empty file. There is
        // nothing to read, so Telegram is not asked.
        let mut complete = (source.expected_bytes == Some(0)).then_some(0);
        if let (Some(p), Some(size)) = (options.parallel, source.expected_bytes)
            && size >= p.min_bytes.max(MIB)
        {
            if self
                .parallel(source, dc, size, p, options.cdn.is_some(), &mut file)
                .await?
            {
                complete = Some(size);
            } else {
                // Never let preallocation or out-of-order writes count as serial coverage.
                file.rewind().await?;
                file.set_len(0).await?;
            }
        }
        let bytes = match complete {
            Some(size) => size,
            None => self.serial(source, dc, options.cdn, &mut file).await?,
        };
        file.flush().await?;
        if source.expected_bytes.is_some_and(|n| bytes > n) || file.metadata().await?.len() != bytes
        {
            return Err(Error::Size);
        }
        // An empty transfer of a file with a known size is short, as in 9.x
        // (message_utils.py:562-577), so it is retried like any other.
        if source.expected_bytes.is_some_and(|n| bytes < n) {
            return Err(Error::Short);
        }
        if bytes == 0 && source.expected_bytes != Some(0) {
            return Err(Error::Size);
        }
        file.sync_all().await?;
        drop(file);
        publish(
            temp,
            destination,
            bytes,
            rename_new,
            link_new,
            unlink_temp,
            sync_directory,
        )
        .await
    }

    async fn serial(
        &self,
        source: &Download,
        mut dc: i32,
        mut cdn: Option<&Options>,
        file: &mut Staging,
    ) -> Result<u64> {
        let mut migrated = false;
        let mut bytes = 0;
        loop {
            let request = source.page(bytes, CHUNK, cdn.is_some());
            let chunk = match self.media_read(dc, &request).await {
                Ok(File::File(file)) => file.bytes,
                Ok(File::CdnRedirect(redirect)) => {
                    let options = cdn.ok_or(Error::Cdn)?;
                    match self
                        .redirect(dc, redirect, options, source, file, bytes)
                        .await?
                    {
                        cdn::Fetched::Complete(n) => return Ok(n),
                        cdn::Fetched::Origin(verified) => {
                            // One switch: without cdn_supported, a later
                            // redirect fails above instead of looping.
                            cdn = None;
                            bytes = origin_resume(file, verified).await?;
                            continue;
                        }
                    }
                }
                Err(Error::Rpc {
                    code: 303,
                    name,
                    value: Some(target),
                }) if name == "FILE_MIGRATE" && !migrated => {
                    migrated = true;
                    dc = i32::try_from(target).map_err(|_| Error::Protocol)?;
                    continue;
                }
                Err(e) => return Err(e),
            };
            bytes += chunk.len() as u64;
            if chunk.len() > CHUNK as usize || bytes > source.bound() {
                return Err(Error::Size);
            }
            file.write_all(&chunk).await?;
            if chunk.len() < CHUNK as usize || Some(bytes) == source.expected_bytes {
                return Ok(bytes);
            }
        }
    }

    async fn parallel(
        &self,
        source: &Download,
        dc: i32,
        size: u64,
        p: Parallel,
        cdn_supported: bool,
        file: &mut Staging,
    ) -> Result<bool> {
        let part = p.part_bytes as u64;
        let count = size.div_ceil(part);
        let read = |i: u64| async move {
            let offset = i * part;
            let req = source.page(offset, p.part_bytes, cdn_supported);
            (offset, self.media_read(dc, &req).await)
        };
        // Warm a foreign DC once before pipelining requests. Each offset
        // occurs once. Only full coverage of this finite stream can succeed.
        let foreign = dc != self.session.home_dc_id().map_err(|_| Error::Store)?;
        let first = stream::iter(0..u64::from(foreign)).then(read);
        let pending = stream::iter(u64::from(foreign)..count)
            .map(read)
            .buffer_unordered(p.requests.clamp(2, 8));
        let parts = first.chain(pending);
        tokio::pin!(parts);
        file.set_len(size).await?;
        while let Some((offset, reply)) = parts.next().await {
            let data = match reply {
                Ok(File::File(page)) => page.bytes,
                Ok(File::CdnRedirect(_)) => return Ok(false),
                Err(Error::Rpc {
                    code: 303, name, ..
                }) if name == "FILE_MIGRATE" => return Ok(false),
                Err(e) => return Err(e),
            };
            if data.len() as u64 != part.min(size - offset) {
                return Ok(false);
            }
            file.seek(SeekFrom::Start(offset)).await?;
            file.write_all(&data).await?;
        }
        Ok(true)
    }
}

// Origin pages must not cross a 1 MiB boundary. Keep the trusted prefix up
// to the last page boundary, drop everything after it and refetch from there.
async fn origin_resume(file: &mut Staging, verified: u64) -> Result<u64> {
    let offset = verified - verified % CHUNK as u64;
    file.set_len(offset).await?;
    file.seek(SeekFrom::Start(offset)).await?;
    Ok(offset)
}

impl Download {
    fn bound(&self) -> u64 {
        self.expected_bytes.unwrap_or(self.max_bytes)
    }

    fn page(&self, offset: u64, limit: i32, cdn_supported: bool) -> GetFile {
        GetFile {
            precise: false,
            cdn_supported,
            location: self.location.clone(),
            offset: offset as i64,
            limit,
        }
    }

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

    /// Telegram's own thumbnail for a video, animation or round video: the
    /// largest plain or progressive size at least 200 px on its longer side.
    /// Stripped and smaller sizes are placeholders too soft for a still.
    /// A progressive size's largest byte offset is its length.
    pub fn video_thumb(document: &tl::types::Document) -> Option<Self> {
        use tl::enums::PhotoSize;
        let (_, size, thumb_size) = document
            .thumbs
            .iter()
            .flatten()
            .filter_map(|item| {
                let (w, h, size) = match item {
                    PhotoSize::Size(s) => (s.w, s.h, s.size),
                    PhotoSize::Progressive(s) => (s.w, s.h, *s.sizes.iter().max()?),
                    _ => return None,
                };
                let side = w.max(h);
                (side >= 200 && size > 0).then(|| (side, size as u64, item.r#type()))
            })
            // The first of equal sizes, as 9.x's max() picks it.
            .reduce(|best, next| if next.0 > best.0 { next } else { best })?;
        Some(Self {
            location: tl::types::InputDocumentFileLocation {
                id: document.id,
                access_hash: document.access_hash,
                file_reference: document.file_reference.clone(),
                thumb_size,
            }
            .into(),
            dc: Some(document.dc_id),
            expected_bytes: Some(size),
            max_bytes: size,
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
                    PhotoSize::Progressive(s) => *s.sizes.iter().max()?,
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
        // Telegram Web's fallback for a missing webfile_dc_id.
        Ok(if config.webfile_dc_id > 0 {
            config.webfile_dc_id
        } else {
            4
        })
    }

    /// Read a bounded geographic web-file page, authorizing its regular DC on demand.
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
            .media_read(
                dc,
                &tl::functions::upload::GetWebFile {
                    location: location.clone().into(),
                    offset,
                    limit: CHUNK,
                },
            )
            .await?;
        if !(1..=MAX).contains(&file.size)
            || offset >= file.size
            || file.bytes.len() as i32 != CHUNK.min(file.size - offset)
        {
            return Err(Error::Size);
        }
        Ok(file)
    }
}

#[cfg(unix)]
type Directory = std::fs::File;
#[cfg(not(unix))]
struct Directory;

use publication::{claim_new, link_new, rename_new, unlink_temp};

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
    link: impl FnOnce(&Directory, &Path, &Path) -> std::io::Result<()>,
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
    // Some FUSE mounts have neither: claim the name, then rename over the claim.
    let mut result = rename(&dir, &temp, destination);
    let mut renamed = result.is_ok();
    if matches!(&result, Err(e) if e.kind() == ErrorKind::Unsupported) {
        result = link(&dir, &temp, destination);
        if matches!(&result, Err(e) if ta_files::refused(e)) {
            result = claim_new(&dir, &temp, destination);
            renamed = result.is_ok();
        }
    }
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
        rename_result(renameat_with(
            dir,
            name(src)?,
            dir,
            name(dst)?,
            RenameFlags::NOREPLACE,
        ))
    }

    fn rename_result(result: rustix::io::Result<()>) -> std::io::Result<()> {
        match result {
            // Darwin distinguishes ENOTSUP from EOPNOTSUPP.
            #[cfg(target_vendor = "apple")]
            Err(Errno::NOTSUP) => Err(ErrorKind::Unsupported.into()),
            // The kernel may lack the syscall or the filesystem may reject the flag.
            Err(Errno::NOSYS | Errno::INVAL | Errno::OPNOTSUPP) => {
                Err(ErrorKind::Unsupported.into())
            }
            result => result.map_err(Into::into),
        }
    }

    #[cfg(all(test, target_vendor = "apple"))]
    #[test]
    fn both_darwin_unsupported_codes_allow_fallback_but_collisions_do_not() {
        for errno in [Errno::NOTSUP, Errno::OPNOTSUPP] {
            assert_eq!(
                rename_result(Err(errno)).unwrap_err().kind(),
                ErrorKind::Unsupported
            );
        }
        assert_eq!(
            rename_result(Err(Errno::EXIST)).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
    }

    pub(super) fn claim_new(dir: &Directory, src: &Path, dst: &Path) -> std::io::Result<()> {
        ta_files::claim_at(dir, name(src)?.as_ref(), dir, name(dst)?.as_ref())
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

    #[cfg(windows)]
    pub(super) fn rename_new(_: &Directory, src: &Path, dst: &Path) -> std::io::Result<()> {
        // tempfile passes NUL-terminated paths to MoveFileExW on Windows.
        if src.as_os_str().as_encoded_bytes().contains(&0)
            || dst.as_os_str().as_encoded_bytes().contains(&0)
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        // On Windows persist_noclobber uses MoveFileExW with flags zero.
        // Keep cleanup with publish, including when the destination exists.
        let mut staged = tempfile::TempPath::try_from_path(src)?;
        staged.disable_cleanup(true);
        // tempfile passes long paths to Win32 as-is. Let std's hard-link
        // fallback retry with extended paths when the move cannot publish.
        staged
            .persist_noclobber(dst)
            .map_err(|e| match e.error.kind() {
                ErrorKind::AlreadyExists => e.error,
                _ => ErrorKind::Unsupported.into(),
            })
    }

    #[cfg(not(windows))]
    pub(super) fn rename_new(_: &Directory, _: &Path, _: &Path) -> std::io::Result<()> {
        Err(ErrorKind::Unsupported.into())
    }

    pub(super) fn claim_new(_: &Directory, src: &Path, dst: &Path) -> std::io::Result<()> {
        ta_files::claim(src, dst)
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

#[cfg(windows)]
#[test]
fn windows_publication_does_not_need_hard_links() {
    let parent = tempfile::tempdir().unwrap();
    let src = parent.path().join("staged");
    let dst = parent.path().join("vídeo");
    std::fs::write(&src, b"first").unwrap();
    rename_new(&Directory, &src, &dst).unwrap();
    assert!(!src.exists());
    assert_eq!(std::fs::read(&dst).unwrap(), b"first");

    std::fs::write(&src, b"later").unwrap();
    let err = rename_new(&Directory, &src, &dst).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&dst).unwrap(), b"first");
    assert_eq!(std::fs::read(&src).unwrap(), b"later");

    // Force a failed move even where the OS accepts long paths. The
    // publisher still needs the staged bytes for its hard-link fallback.
    let missing = parent.path().join("missing").join("file");
    let err = rename_new(&Directory, &src, &missing).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Unsupported);
    assert_eq!(std::fs::read(&src).unwrap(), b"later");
}

#[cfg(windows)]
#[tokio::test]
async fn windows_publication_preserves_the_winner_beyond_max_path() {
    use std::os::windows::ffi::OsStrExt;

    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("archive".repeat(6));
    std::fs::create_dir(&parent).unwrap();
    let dest = parent.join("d".repeat(230));
    assert!(dest.as_os_str().encode_wide().count() > 260);

    for (data, expected) in [
        (b"first", FileOutcome::Saved { bytes: 5 }),
        (b"later", FileOutcome::Exists),
    ] {
        let temp = NamedTempFile::new_in(&parent).unwrap().into_temp_path();
        std::fs::write(&temp, data).unwrap();
        let staging = temp.to_path_buf();
        let outcome = publish(
            temp,
            &dest,
            5,
            rename_new,
            link_new,
            unlink_temp,
            sync_directory,
        )
        .await
        .unwrap();
        assert_eq!(outcome, expected);
        assert_eq!(std::fs::read(&dest).unwrap(), b"first");
        assert!(!staging.exists());
    }
}

#[tokio::test]
async fn publication_saves_once_and_preserves_the_winner() {
    for (force_link, force_claim) in [(false, false), (true, false), (true, true)] {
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
                |dir, source, destination| {
                    if force_claim {
                        Err(ErrorKind::Unsupported.into())
                    } else {
                        link_new(dir, source, destination)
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
            link_new,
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
                link_new,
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
            link_new,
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
            link_new,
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

#[tokio::test]
async fn a_full_disk_never_reaches_the_claim_and_leaves_nothing() {
    let parent = tempfile::tempdir().unwrap();
    let temp = NamedTempFile::new_in(parent.path())
        .unwrap()
        .into_temp_path();
    std::fs::write(&temp, b"first").unwrap();
    let result = publish(
        temp,
        &parent.path().join("finished"),
        5,
        |_, _, _| Err(ErrorKind::Unsupported.into()),
        |_, _, _| Err(ErrorKind::StorageFull.into()),
        unlink_temp,
        sync_directory,
    )
    .await;
    assert!(result.is_err());
    assert_eq!(parent.path().read_dir().unwrap().count(), 0);
}
