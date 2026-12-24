//! Archive media lookup and offline cards. Only generated relative names reach ZIP headers.
use crate::{
    HtmlExportOptions, MAX_FILE_MB_LIMIT, Value, array, flag, nonempty, string, text::esc, zip::Zip,
};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Write},
    path::{Component, Path, PathBuf},
    sync::LazyLock,
    time::{Duration, Instant},
};

pub const POSTER_BUDGET: Duration = Duration::from_secs(60);

/// A trusted resolver must limit reads to the archive and to the exported
/// chat's own files. Posters are optional WebP bytes. With may_generate=false
/// only consult the local cache.
pub trait MediaSource {
    /// The file a media row of chat `chat_id` in account `account_id` names.
    fn resolve(&self, stored: &str, account_id: i64, chat_id: i64) -> Option<PathBuf>;
    /// Whether `file`, the real file at `fallback` in the shared old folder
    /// `X`, is the file a row of the chat names at `stored` (both forward
    /// slashes, under the media root). It decides whether a missing file may
    /// fall back into `X`; see [`legacy_binding`]. A source without the rows
    /// answers no.
    fn confirms(
        &self,
        _account_id: i64,
        _chat_id: i64,
        _stored: &str,
        _fallback: &str,
        _file: &Path,
    ) -> bool {
        false
    }
    fn poster(
        &mut self,
        _media: &Value,
        _source: &Path,
        _may_generate: bool,
    ) -> io::Result<Option<Vec<u8>>> {
        Ok(None)
    }
}
pub struct LocalMedia<'a>(pub Option<&'a Path>);
impl MediaSource for LocalMedia<'_> {
    fn resolve(&self, stored: &str, account_id: i64, chat_id: i64) -> Option<PathBuf> {
        media_source(stored, self.0?, chat_id, |stored, fallback, file| {
            self.confirms(account_id, chat_id, stored, fallback, file)
        })
    }
    fn poster(
        &mut self,
        media: &Value,
        source: &Path,
        _may_generate: bool,
    ) -> io::Result<Option<Vec<u8>>> {
        let Some(root) = self.0 else { return Ok(None) };
        Ok(cached_poster(media, source, root, None))
    }
}

const VIDEO_EXTENSIONS: [&str; 7] = ["mp4", "mkv", "avi", "mov", "webm", "m4v", "3gp"];

fn is_video_name(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| VIDEO_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

/// The viewer's cache file stem for a media file name.
fn poster_key(name: &str) -> String {
    if name.len() > 250 {
        hex::encode(Sha256::digest(name.as_bytes()))
    } else {
        name.into()
    }
}

/// Thumbnail cache directory for `root`: `<configured>/<SHA256(canonical_root)>`
/// when `THUMBNAIL_CACHE_DIR` is set, else `<root>/.thumbs`.
pub fn thumbnail_cache_dir(root: &Path, configured: Option<&Path>) -> PathBuf {
    configured
        .map(|base| {
            let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
            let scope = hex::encode(Sha256::digest(canonical.as_os_str().as_encoded_bytes()));
            base.join(scope)
        })
        .unwrap_or_else(|| root.join(".thumbs"))
}

/// Consult the viewer's current cache and unambiguous legacy stills.
/// Pass `configured_cache` from `THUMBNAIL_CACHE_DIR` (`None` for `<root>/.thumbs`).
pub fn cached_poster(
    media: &Value,
    source: &Path,
    root: &Path,
    configured_cache: Option<&Path>,
) -> Option<Vec<u8>> {
    let relative = relative_path(media["file_path"].as_str()?, root)?;
    let cache = thumbnail_cache_dir(root, configured_cache)
        .canonicalize()
        .ok()?;
    cached_in(
        &relative,
        source,
        root.canonicalize().ok().as_deref(),
        &cache,
    )
}

/// `root` and `cache` are canonical. Every read stays inside `cache`.
fn cached_in(relative: &str, source: &Path, root: Option<&Path>, cache: &Path) -> Option<Vec<u8>> {
    let (folder, name) = relative.rsplit_once('/')?;
    let (stem, _) = name.rsplit_once('.')?;
    if !is_video_name(name) {
        return None;
    }
    let read = |size: &str, key: &str| {
        let path = cache
            .join(size)
            .join(folder)
            .join(format!("{key}.webp"))
            .canonicalize()
            .ok()?;
        if !path.starts_with(cache) || !path.is_file() {
            return None;
        }
        fs::read(path).ok()
    };
    if let Some(still) = read("320", &poster_key(name)) {
        return Some(still);
    }
    let legacy = read("400", stem)?;
    let root = root?;
    let prefix = format!("{stem}.");
    // Look for a same-stem sibling where the file was found, which can be a
    // legacy folder. The cache keys keep the stored folder.
    let parent = source.parent()?.canonicalize().ok()?;
    if !parent.starts_with(root) {
        return None;
    }
    for item in fs::read_dir(parent).ok()? {
        let other = item.ok()?.file_name();
        let other = other.to_string_lossy();
        if other != name
            && let Some(ext) = other.strip_prefix(&prefix)
            && matches!(
                ext.to_ascii_lowercase().as_str(),
                "jpg"
                    | "jpeg"
                    | "png"
                    | "gif"
                    | "webp"
                    | "bmp"
                    | "tiff"
                    | "mp4"
                    | "mkv"
                    | "avi"
                    | "mov"
                    | "webm"
                    | "m4v"
                    | "3gp"
            )
        {
            return None;
        }
    }
    Some(legacy)
}

/// The archive's media root with the viewer's poster cache, for the CLI and
/// the viewer. The root is canonicalized once per export. The cache is the
/// configured dir (`THUMBNAIL_CACHE_DIR`), else `<root>/.thumbs`.
///
/// On a cache miss `generate` turns the video into WebP bytes. The poster is
/// saved where the viewer would save it: a configured dir anywhere, or a
/// `.thumbs` that resolves inside the root. Saving never follows a link
/// below the cache, never replaces an entry, and stops after the cache
/// refuses a write.
pub struct ArchiveMedia<G> {
    root: PathBuf,
    canonical: Option<PathBuf>,
    cache: PathBuf,
    configured: bool,
    readable: Option<PathBuf>,
    writable: Option<Option<StillCache>>,
    generate: G,
}

impl<G: FnMut(&Path) -> Option<Vec<u8>>> ArchiveMedia<G> {
    pub fn new(root: &Path, configured_cache: Option<&Path>, generate: G) -> Self {
        let cache = thumbnail_cache_dir(root, configured_cache);
        Self {
            root: root.to_owned(),
            canonical: root.canonicalize().ok(),
            readable: cache.canonicalize().ok(),
            configured: configured_cache.is_some(),
            cache,
            writable: None,
            generate,
        }
    }

    fn writable(&mut self) -> Option<&StillCache> {
        if self.writable.is_none() {
            let cache = StillCache::create(&self.cache, self.configured, self.canonical.as_deref());
            if self.readable.is_none() {
                self.readable = cache.as_ref().map(|c| c.0.clone());
            }
            self.writable = Some(cache);
        }
        self.writable.as_ref()?.as_ref()
    }

    fn store(&mut self, relative: &str, bytes: &[u8]) {
        let Some(cache) = self.writable() else { return };
        if cache.save(relative, bytes).is_err() {
            self.writable = Some(None);
        }
    }
}

/// The viewer's thumbnail cache, opened for writing 320 px stills. The
/// backup saves a downloaded file's still here, and an export its posters.
/// A configured dir may be anywhere; `<root>/.thumbs` must resolve inside
/// the root. Saving never follows a link below the cache and never
/// replaces an entry.
pub struct StillCache(PathBuf);

impl StillCache {
    /// Create the cache as the viewer does. Pass `configured` from
    /// `THUMBNAIL_CACHE_DIR`, trimmed, `None` when unset or empty.
    pub fn open(root: &Path, configured: Option<&Path>) -> Option<Self> {
        let cache = thumbnail_cache_dir(root, configured);
        let root = root.canonicalize().ok();
        Self::create(&cache, configured.is_some(), root.as_deref())
    }

    /// The cache when it is already there. Creates nothing.
    pub fn find(root: &Path, configured: Option<&Path>) -> Option<Self> {
        let cache = thumbnail_cache_dir(root, configured);
        let root = root.canonicalize().ok();
        Self::checked(&cache, configured.is_some(), root.as_deref())
    }

    fn create(cache: &Path, configured: bool, root: Option<&Path>) -> Option<Self> {
        // An existing cache errors here.
        let _ = if configured {
            fs::create_dir_all(cache)
        } else {
            fs::create_dir(cache)
        };
        Self::checked(cache, configured, root)
    }

    fn checked(cache: &Path, configured: bool, root: Option<&Path>) -> Option<Self> {
        let dir = cache.canonicalize().ok()?;
        (dir.is_dir() && (configured || root.is_some_and(|r| dir.starts_with(r))))
            .then_some(Self(dir))
    }

    /// The canonical cache directory.
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Whether the still for the file at `relative`, a `/`-separated path
    /// below the media root with at least one folder, is already there.
    pub fn has(&self, relative: &str) -> bool {
        let Some((folder, name)) = relative.rsplit_once('/') else {
            return false;
        };
        let dest = self
            .0
            .join("320")
            .join(folder)
            .join(format!("{}.webp", poster_key(name)));
        fs::symlink_metadata(dest).is_ok()
    }

    /// Save the still for the file at `relative`. `Ok(false)` means nothing
    /// was written: the path has no folder, a folder below the cache is not
    /// a real directory, or the entry is already there. An error means the
    /// cache refused the write.
    pub fn save(&self, relative: &str, bytes: &[u8]) -> io::Result<bool> {
        let Some((folder, name)) = relative.rsplit_once('/') else {
            return Ok(false);
        };
        let mut dir = self.0.clone();
        for part in Path::new("320").join(folder).components() {
            let Component::Normal(part) = part else {
                return Ok(false);
            };
            dir.push(part);
            if let Err(e) = fs::create_dir(&dir)
                && e.kind() != io::ErrorKind::AlreadyExists
            {
                return Ok(false);
            }
            if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
                return Ok(false);
            }
        }
        let dest = dir.join(format!("{}.webp", poster_key(name)));
        if fs::symlink_metadata(&dest).is_ok() {
            return Ok(false);
        }
        let published = tempfile::NamedTempFile::new_in(&dir).and_then(|mut temp| {
            temp.write_all(bytes)?;
            ta_files::publish(temp.into_temp_path(), &dest)
        });
        match published {
            Ok(()) => Ok(true),
            // Another writer that published the same entry first is no refusal.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e),
        }
    }
}

impl<G: FnMut(&Path) -> Option<Vec<u8>>> MediaSource for ArchiveMedia<G> {
    fn resolve(&self, stored: &str, account_id: i64, chat_id: i64) -> Option<PathBuf> {
        media_source_in(
            stored,
            self.canonical.as_deref()?,
            &self.root,
            chat_id,
            |stored, fallback, file| self.confirms(account_id, chat_id, stored, fallback, file),
        )
    }

    fn poster(
        &mut self,
        media: &Value,
        source: &Path,
        may_generate: bool,
    ) -> io::Result<Option<Vec<u8>>> {
        let Some(relative) = media["file_path"]
            .as_str()
            .and_then(|p| relative_path(p, &self.root))
        else {
            return Ok(None);
        };
        if !is_video_name(relative.rsplit('/').next().unwrap_or_default()) {
            return Ok(None);
        }
        if let Some(cache) = &self.readable
            && let Some(bytes) = cached_in(&relative, source, self.canonical.as_deref(), cache)
        {
            return Ok(Some(bytes));
        }
        if !may_generate {
            return Ok(None);
        }
        let Some(bytes) = (self.generate)(source).filter(|b| !b.is_empty()) else {
            return Ok(None);
        };
        self.store(&relative, &bytes);
        Ok(Some(bytes))
    }
}

fn relative_path(stored: &str, root: &Path) -> Option<String> {
    let path = stored.replace('\\', "/");
    let drive = path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && path.as_bytes().get(1) == Some(&b':');
    let relative = if path.starts_with('/') || drive {
        let prefix = format!("{}/", root.display()).replace('\\', "/");
        let anchor = format!("/{}/", root.file_name()?.to_str()?);
        path.strip_prefix(&prefix)
            .or_else(|| path.rsplit_once(&anchor).map(|(_, s)| s))?
    } else {
        &path
    };
    if relative.is_empty() || relative.starts_with('/') || relative.split('/').any(|p| p == "..") {
        return None;
    }
    Some(relative.to_owned())
}

/// Whether the stored path `stored` names `relative` under `root`, in any
/// stored form (relative, absolute, Windows).
pub fn names_file(stored: &str, root: &Path, relative: &str) -> bool {
    relative_path(stored, root).as_deref() == Some(relative)
}

/// The file a row of chat `chat_id` names, inside `root`. `confirm` decides a
/// fallback into the shared old folder; see [`MediaSource::confirms`].
pub fn media_source(
    stored: &str,
    root: &Path,
    chat_id: i64,
    confirm: impl FnOnce(&str, &str, &Path) -> bool,
) -> Option<PathBuf> {
    resolve_relative(
        &relative_path(stored, root)?,
        &root.canonicalize().ok()?,
        chat_id,
        confirm,
    )
}

/// [`media_source`] with the root canonicalized once by the caller. The stored
/// path is still matched lexically against `configured_root`.
pub fn media_source_in(
    stored: &str,
    canonical_root: &Path,
    configured_root: &Path,
    chat_id: i64,
    confirm: impl FnOnce(&str, &str, &Path) -> bool,
) -> Option<PathBuf> {
    resolve_relative(
        &relative_path(stored, configured_root)?,
        canonical_root,
        chat_id,
        confirm,
    )
}

// Archives started before v4.0.5 stored group `-X` and channel `-(10^12 + X)`
// under the old positive folder `X`. Migration 013 rewrote their rows to the
// current folder and moved no file, so a row naming `-X/<name>` may have its
// file at `X/<name>`. That folder is also the folder of user chat `X`, whose
// file can carry the same `<name>`. So the fallback takes only the row's own
// `<name>`, and only when `confirm` binds the real file found there to the
// row (it gets the stored path, the fallback path and the file). The chat's
// current folder `-X` is its alone and needs no check.
fn resolve_relative(
    relative: &str,
    root: &Path,
    chat_id: i64,
    confirm: impl FnOnce(&str, &str, &Path) -> bool,
) -> Option<PathBuf> {
    let candidate = root.join(relative);
    if let Ok(resolved) = candidate.canonicalize() {
        return (readable_in(root, &candidate, &resolved) && resolved.is_file())
            .then_some(resolved);
    }
    let (folder, file) = relative.split_once('/')?;
    let other = legacy_folder(folder, chat_id)?;
    let fallback = format!("{other}/{file}");
    let candidate = root.join(&fallback);
    let resolved = candidate.canonicalize().ok()?;
    (readable_in(root, &candidate, &resolved)
        && resolved.is_file()
        && (other.starts_with('-') || confirm(relative, &fallback, &resolved)))
    .then_some(resolved)
}

/// What a `media` or `media_versions` row records about its file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recorded {
    pub size: Option<i64>,
    pub hash: Option<String>,
}

/// How a file in the shared old folder `X` is bound to a row of group `-X` or
/// channel `-(10^12 + X)` that names the same `<name>` in its current folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binding {
    /// The file's SHA-256 is the content hash the row records. It is the
    /// row's file, whoever else names it.
    Hash,
    /// The row records no hash. The name starts with a Telegram file id (12
    /// or more digits, as 9.x and the integrity check require) and the size
    /// is the one the row records. It is the row's file only when no row of
    /// another chat names it.
    NameAndSize,
}

/// The binding of `file`, named `name`, to the strongest of `rows`, the rows
/// of the chat that name the missing current path. `None` when none binds,
/// and then the file is not served: user chat `X` can hold another file of
/// that name.
pub fn legacy_binding(name: &str, file: &Path, rows: &[Recorded]) -> Option<Binding> {
    let len = fs::metadata(file).ok().filter(|m| m.is_file())?.len();
    let mut digest: Option<Option<String>> = None;
    let mut binding = None;
    for row in rows {
        let size = row.size.and_then(|n| u64::try_from(n).ok());
        // An empty file is damage unless the row records an empty attachment.
        if len == 0 && size != Some(0) {
            continue;
        }
        if let Some(hash) = row.hash.as_deref().filter(|h| !h.is_empty()) {
            let digest = digest.get_or_insert_with(|| sha256_file(file).ok());
            if digest
                .as_deref()
                .is_some_and(|d| d.eq_ignore_ascii_case(hash))
            {
                return Some(Binding::Hash);
            }
        } else if size.is_some_and(|n| n > 0 && n == len)
            && name.bytes().take_while(u8::is_ascii_digit).count() >= 12
        {
            binding = Some(Binding::NameAndSize);
        }
    }
    binding
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut chunk = vec![0; 1 << 16];
    loop {
        let read = io::Read::read(&mut file, &mut chunk)?;
        if read == 0 {
            return Ok(hex::encode(digest.finalize()));
        }
        digest.update(&chunk[..read]);
    }
}

/// The `LIKE` pattern (with `ESCAPE '\'`) that narrows rows to paths ending
/// in `name`. Each stored form is then matched exactly.
pub fn name_pattern(name: &str) -> String {
    format!(
        "%{}",
        name.replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
    )
}

/// A row [`LEGACY_ROWS`] reads: its stored path, size and content hash.
pub type LegacyRow = (String, Option<i64>, Option<String>);

/// The size and hash of each row of chat `$2` in account `$1` whose path ends
/// in the pattern `$3`.
pub const LEGACY_ROWS: &str = "SELECT file_path,file_size,content_hash FROM media
    WHERE account_id=$1 AND chat_id=$2 AND file_path LIKE $3 ESCAPE '\\'
    UNION ALL SELECT file_path,file_size,content_hash FROM media_versions
    WHERE account_id=$1 AND chat_id=$2 AND file_path LIKE $3 ESCAPE '\\'";

/// The paths of the rows of chats `$3`, `$4`, `$5` (any account, except chat
/// `$2` of account `$1`) that end in the pattern `$6`.
pub const LEGACY_CLAIMS: &str = "SELECT file_path FROM media
    WHERE chat_id IN ($3,$4,$5) AND NOT (account_id=$1 AND chat_id=$2)
    AND file_path LIKE $6 ESCAPE '\\'
    UNION ALL SELECT file_path FROM media_versions
    WHERE chat_id IN ($3,$4,$5) AND NOT (account_id=$1 AND chat_id=$2)
    AND file_path LIKE $6 ESCAPE '\\'";

/// [`MediaSource::confirms`] for a source that reads the archive's rows in
/// blocking code, with stored paths matched under `root`. `rows` runs
/// [`LEGACY_ROWS`] for the chat with the given pattern, and `claims` runs
/// [`LEGACY_CLAIMS`] with the given chats and pattern. A failed read (`None`)
/// confirms nothing. The viewer runs the same steps in `ta-viewer-media`.
pub fn confirm_legacy(
    root: &Path,
    stored: &str,
    fallback: &str,
    file: &Path,
    rows: impl FnOnce(&str) -> Option<Vec<LegacyRow>>,
    claims: impl FnOnce([i64; 3], &str) -> Option<Vec<String>>,
) -> bool {
    let Some(name) = stored.rsplit('/').next().filter(|n| !n.is_empty()) else {
        return false;
    };
    let pattern = name_pattern(name);
    let Some(rows) = rows(&pattern) else {
        return false;
    };
    let rows: Vec<Recorded> = rows
        .into_iter()
        .filter(|(path, ..)| names_file(path, root, stored))
        .map(|(_, size, hash)| Recorded { size, hash })
        .collect();
    match legacy_binding(name, file, &rows) {
        Some(Binding::Hash) => true,
        Some(Binding::NameAndSize) => folder_chats(fallback)
            .and_then(|chats| claims(chats, &pattern))
            .is_some_and(|claims| !claims.iter().any(|path| names_file(path, root, fallback))),
        None => false,
    }
}

/// The chats that write or once wrote to the old folder of `fallback`
/// (`X/<name>`): user chat `X`, group `-X` and channel `-(10^12 + X)`. They
/// are the only chats whose rows name files in `X`.
pub fn folder_chats(fallback: &str) -> Option<[i64; 3]> {
    let folder = fallback.split(['/', '\\']).next()?;
    let id = folder
        .parse::<i64>()
        .ok()
        .filter(|&id| id > 0 && folder.bytes().all(|b| b.is_ascii_digit()))?;
    Some([id, -id, -(1_000_000_000_000_i64.checked_add(id)?)])
}

/// Whether `resolved`, the real path of `candidate` below the real media
/// folder `root`, may be read. It must lie in `root`, with one exception: a
/// chat folder directly in `root` may be a link to another disk, because the
/// backup and the listener write through it, as 9.x does. A `chat/name` file
/// there may lie directly in that folder's real path. Every other link, a link
/// to a single file included, stays inside `root`.
pub fn readable_in(root: &Path, candidate: &Path, resolved: &Path) -> bool {
    if resolved.starts_with(root) {
        return true;
    }
    let Ok(rest) = candidate.strip_prefix(root) else {
        return false;
    };
    let parts: Vec<_> = rest.components().collect();
    let [Component::Normal(folder), Component::Normal(_)] = parts[..] else {
        return false;
    };
    if folder.to_str().is_none_or(|f| f.parse::<i64>().is_err()) {
        return false;
    }
    let folder = root.join(folder);
    folder
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
        && candidate.symlink_metadata().is_ok_and(|m| m.is_file())
        && folder
            .canonicalize()
            .is_ok_and(|real| resolved.parent() == Some(real.as_path()))
}

/// The other name of the chat's own folder, if `folder` is one of its two
/// names. A group or channel `-X` or `-(10^12 + X)` was once stored under the
/// old positive folder `X`; a user's folder never changed. Fallback file names
/// repeat across chats, so any other folder could hold another chat's file.
pub fn legacy_folder(folder: &str, chat_id: i64) -> Option<String> {
    const MARK: i64 = 1_000_000_000_000;
    if chat_id >= 0 {
        return None;
    }
    let stale = if chat_id < -MARK {
        -(chat_id + MARK)
    } else {
        -chat_id
    };
    let (current, stale) = (chat_id.to_string(), stale.to_string());
    if folder == current {
        Some(stale)
    } else if folder == stale {
        Some(current)
    } else {
        None
    }
}

pub fn display_filename(name: &str) -> &str {
    static PREFIX: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:import_-?[0-9]+_[0-9]+_|[0-9]+_)").unwrap());
    PREFIX
        .find(name)
        .map(|m| &name[m.end()..])
        .filter(|s| !s.is_empty())
        .unwrap_or(name)
}

pub fn media_entry_name(folder: &str, id: i64, n: usize, stored: &str) -> String {
    let mut name = format!("{folder}/{id}_{n}");
    let base = stored.rsplit(['/', '\\']).next().unwrap_or_default();
    if let Some((stem, ext)) = base.rsplit_once('.')
        && !stem.trim_matches('.').is_empty()
        && (1..=8).contains(&ext.len())
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
        && !matches!(
            ext.to_ascii_lowercase().as_str(),
            "html"
                | "htm"
                | "xhtml"
                | "xht"
                | "shtml"
                | "svg"
                | "svgz"
                | "xml"
                | "mht"
                | "mhtml"
                | "js"
                | "mjs"
        )
    {
        name.push('.');
        name.push_str(ext);
    }
    name
}
struct Kind {
    selector: &'static str,
    folder: &'static str,
    class: &'static str,
    label: &'static str,
}
fn kind(ty: &str) -> Option<Kind> {
    let (selector, folder, class, label) = match ty {
        "photo" => ("photo", "photos", "media_photo", "Photo"),
        "video" => ("video", "video_files", "media_video", "Video"),
        "voice" => (
            "voice",
            "voice_messages",
            "media_voice_message",
            "Voice message",
        ),
        "video_note" => (
            "video_note",
            "round_video_messages",
            "media_video_message",
            "Video message",
        ),
        "animation" => ("gif", "animations", "media_animation", "GIF"),
        "sticker" => ("sticker", "stickers", "media_sticker", "Sticker"),
        "audio" => ("file", "files", "media_audio_file", "Audio file"),
        "document" => ("file", "files", "media_file", "File"),
        _ => return None,
    };
    Some(Kind {
        selector,
        folder,
        class,
        label,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Player {
    Image,
    Audio,
    Video,
}
/// The audio types of Python's `mimetypes` in 9.x, by lower-case extension.
/// The viewer serves these files with them, and the export draws a player.
pub fn audio_type(extension: &str) -> Option<&'static str> {
    Some(match extension {
        "3gp" | "3gpp" => "audio/3gpp",
        "3g2" | "3gpp2" => "audio/3gpp2",
        "aac" | "adts" | "ass" | "loas" => "audio/aac",
        "au" | "snd" => "audio/basic",
        "flac" => "audio/flac",
        "mka" => "audio/matroska",
        "mp2" | "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "opus" => "audio/opus",
        "wav" => "audio/wav",
        "weba" => "audio/webm",
        "aif" | "aifc" | "aiff" => "audio/x-aiff",
        "m4a" => "audio/x-m4a",
        "ra" => "audio/x-pn-realaudio",
        _ => return None,
    })
}

fn player(kind: &str, media: &Value, enabled: bool) -> Option<Player> {
    let name = nonempty(&media["file_name"]).unwrap_or(string(&media["file_path"]));
    // Only a voice note or a file: a video can be named .3gp too.
    let audio = matches!(kind, "voice" | "file")
        .then(|| Path::new(name).extension()?.to_str())
        .flatten()
        .map(str::to_ascii_lowercase)
        .and_then(|extension| match extension.as_str() {
            // Telethon registers this one, so only the 9.x backup image has it.
            "amr" => Some("audio/amr"),
            other => audio_type(other),
        });
    let mime = audio
        .or_else(|| mime_guess::from_path(name).first_raw())
        .unwrap_or(string(&media["mime_type"]));
    if mime == "image/svg+xml" {
        return None;
    }
    match (kind, mime.split('/').next()?) {
        ("photo" | "sticker" | "gif", "image") => Some(Player::Image),
        ("video" | "video_note" | "gif" | "sticker", "video") if enabled => Some(Player::Video),
        ("voice" | "file", "audio") if enabled => Some(Player::Audio),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Ord, PartialOrd)]
pub enum Skip {
    NotIncluded,
    TooLarge,
    NotDownloaded,
    Missing,
}
impl Skip {
    pub(crate) fn label(self, options: &HtmlExportOptions) -> String {
        match self {
            Self::NotIncluded => "Not included in this export".into(),
            Self::TooLarge => format!(
                "Larger than the {} MB limit of this export",
                options.max_file_bytes >> 20
            ),
            Self::NotDownloaded => "Not downloaded to the archive".into(),
            Self::Missing => "Missing from the archive's storage".into(),
        }
    }
}

#[cfg(unix)]
type Identity = (u64, u64);
#[cfg(unix)]
fn identity(stat: &fs::Metadata, _path: &Path) -> Identity {
    use std::os::unix::fs::MetadataExt;
    (stat.dev(), stat.ino())
}
#[cfg(not(unix))]
type Identity = PathBuf;
#[cfg(not(unix))]
fn identity(_stat: &fs::Metadata, path: &Path) -> Identity {
    path.to_owned()
}

struct Source {
    path: PathBuf,
    key: Identity,
    size: u64,
}
pub(crate) struct Plan<'a> {
    media: &'a Value,
    kind: Kind,
    name: &'a str,
    file: Result<Source, Skip>,
    size: Option<u64>,
    entry: String,
    player: Option<Player>,
}
impl Plan<'_> {
    pub fn has_player(&self) -> bool {
        matches!(self.player, Some(Player::Video | Player::Audio))
    }
}
pub(crate) fn plan<'a>(
    msg: &'a Value,
    id: i64,
    account_id: i64,
    chat_id: i64,
    options: &HtmlExportOptions,
    source: &dyn MediaSource,
) -> Vec<Plan<'a>> {
    array(&msg["media"])
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            let kind = kind(string(&m["type"]))?;
            let path = string(&m["file_path"]);
            let stored = nonempty(&m["file_name"])
                .unwrap_or_else(|| path.rsplit(['/', '\\']).next().unwrap_or_default());
            let mut size = m["file_size"].as_u64();
            let file = (|| {
                if !options.media.contains(kind.selector) {
                    return Err(Skip::NotIncluded);
                }
                if !flag(&m["downloaded"]) {
                    return Err(Skip::NotDownloaded);
                }
                let path = nonempty(&m["file_path"])
                    .and_then(|p| source.resolve(p, account_id, chat_id))
                    .ok_or(Skip::Missing)?;
                let stat = path.metadata().map_err(|_| Skip::Missing)?;
                if !stat.is_file() {
                    return Err(Skip::Missing);
                }
                size = Some(stat.len());
                if stat.len() > options.max_file_bytes.min(MAX_FILE_MB_LIMIT << 20) {
                    return Err(Skip::TooLarge);
                }
                Ok(Source {
                    key: identity(&stat, &path),
                    path,
                    size: stat.len(),
                })
            })();
            let player = file
                .as_ref()
                .ok()
                .and_then(|_| player(kind.selector, m, options.players));
            let entry = media_entry_name(kind.folder, id, i + 1, stored);
            Some(Plan {
                media: m,
                kind,
                name: display_filename(stored),
                file,
                size,
                entry,
                player,
            })
        })
        .collect()
}

struct Written {
    entry: String,
    poster: Option<String>,
}

#[derive(Default)]
pub(crate) struct Files {
    written: HashMap<Identity, Written>,
    spent: Duration,
}
impl Files {
    pub fn count(&self) -> usize {
        self.written.len()
    }

    fn include(
        &mut self,
        plan: &Plan<'_>,
        source: &mut dyn MediaSource,
        zip: &mut Zip<impl Write>,
        failed: &mut std::collections::HashSet<Identity>,
    ) -> io::Result<Result<&Written, Skip>> {
        use std::collections::hash_map::Entry;
        let file = match &plan.file {
            Err(reason) => return Ok(Err(*reason)),
            Ok(file) if failed.contains(&file.key) => return Ok(Err(Skip::Missing)),
            Ok(file) => file,
        };
        let vacant = match self.written.entry(file.key.to_owned()) {
            Entry::Occupied(e) => return Ok(Ok(e.into_mut())),
            Entry::Vacant(e) => e,
        };
        // Check the opened file still matches the plan. A failure before
        // the entry starts is a missing card for every alias in this row.
        let handle = File::open(&file.path).ok().filter(|h| {
            h.metadata().is_ok_and(|m| {
                m.is_file() && identity(&m, &file.path) == file.key && m.len() == file.size
            })
        });
        let Some(handle) = handle else {
            failed.insert(file.key.to_owned());
            return Ok(Err(Skip::Missing));
        };
        zip.store(&plan.entry, handle, file.size)?;
        let mut poster = None;
        if plan.player == Some(Player::Video)
            && matches!(plan.kind.selector, "video" | "video_note")
        {
            let start = Instant::now();
            let data = source.poster(plan.media, &file.path, self.spent < POSTER_BUDGET);
            self.spent += start.elapsed();
            if let Ok(Some(data)) = data
                && !data.is_empty()
            {
                let base = plan.entry.split('.').next().unwrap();
                let name = format!("{base}_thumb.webp");
                zip.store(&name, data.as_slice(), data.len() as u64)?;
                poster = Some(name);
            }
        }
        Ok(Ok(vacant.insert(Written {
            entry: plan.entry.clone(),
            poster,
        })))
    }

    pub fn copy(
        &mut self,
        plans: Vec<Plan<'_>>,
        msg: &Value,
        options: &HtmlExportOptions,
        source: &mut dyn MediaSource,
        zip: &mut Zip<impl Write>,
        skips: &mut std::collections::BTreeMap<Skip, usize>,
    ) -> io::Result<String> {
        let mut html = String::new();
        let mut failed = std::collections::HashSet::new();
        for plan in plans {
            let (href, poster, skip) = match self.include(&plan, source, zip, &mut failed)? {
                Ok(file) => (Some(file.entry.as_str()), file.poster.as_deref(), None),
                Err(reason) => {
                    *skips.entry(reason).or_default() += 1;
                    (None, None, Some(reason.label(options)))
                }
            };
            html.push_str(&plan.card(href, poster, skip));
            if let Some(t) = array(&msg["transcripts"])
                .iter()
                .filter(|t| t.is_object() && t["media_id"] == plan.media["media_id"])
                .filter_map(|t| t["text"].as_str())
                .find(|s| !s.trim().is_empty())
            {
                html.push_str(&format!(
                    r#"<div class="transcript details">{}</div>"#,
                    esc(t)
                ));
            }
        }
        Ok(html)
    }
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut size = bytes as f64;
    for unit in ["KB", "MB", "GB"] {
        size /= 1024.;
        if size < 1024. || unit == "GB" {
            return format!("{size:.1} {unit}");
        }
    }
    unreachable!()
}
impl Plan<'_> {
    fn card(&self, href: Option<&str>, poster: Option<&str>, skip: Option<String>) -> String {
        let name = esc(self.name);
        let ty = string(&self.media["type"]);
        let label = self.kind.label;
        if let (Some(h), Some(Player::Image), "photo") = (href, self.player, ty) {
            return format!(
                r#"<div class="media_wrap"><a class="photo_wrap" href="{h}"><img class="photo" loading="lazy" src="{h}" alt="{label}"></a></div>"#
            );
        }
        let skipped = if href.is_none() { " skipped" } else { "" };
        let mut html = format!(
            r#"<div class="media_wrap"><div class="media {}{skipped}">"#,
            self.kind.class
        );
        if let (Some(h), Some(player)) = (href, self.player) {
            html.push_str(&match player {
                Player::Image => {
                    format!(r#"<img class="sticker" loading="lazy" src="{h}" alt="{label}">"#)
                }
                Player::Audio => format!(r#"<audio controls preload="none" src="{h}"></audio>"#),
                Player::Video => {
                    let attrs = match ty {
                        "animation" | "sticker" => {
                            r#"loop muted playsinline controls preload="metadata""#
                        }
                        "video_note" => r#"class="round" controls preload="none""#,
                        _ => r#"controls preload="none""#,
                    };
                    let poster = poster
                        .map(|p| format!(r#" poster="{p}""#))
                        .unwrap_or_default();
                    format!(r#"<video {attrs}{poster} src="{h}"></video>"#)
                }
            });
        }
        let animated = self.name.to_ascii_lowercase().ends_with(".tgs")
            || self.media["mime_type"] == "application/x-tgsticker";
        let title = if ty == "sticker" && animated {
            "Animated sticker"
        } else {
            label
        };
        let mut status = Vec::new();
        let shown = if name.is_empty() {
            title
        } else {
            status.push(title.into());
            &name
        };
        let mut card = format!(r#"<div class="title bold">{shown}</div>"#);
        if let Some(t) = self.media["duration"].as_u64() {
            let duration = if t >= 3600 {
                format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
            } else {
                format!("{}:{:02}", t / 60, t % 60)
            };
            card.push_str(&format!(r#"<div class="description">{duration}</div>"#));
        }
        if let Some(size) = self.size {
            status.push(format_size(size));
        }
        if let Some(skip) = skip {
            status.push(esc(&skip));
        }
        card.push_str(&format!(
            r#"<div class="status details">{}</div>"#,
            status.join(" · ")
        ));
        if let Some(h) = href {
            html.push_str(&format!(
                r#"<a class="media_link" href="{h}" download="{name}">{card}</a>"#
            ));
        } else {
            html.push_str(&format!(r#"<div class="media_card">{card}</div>"#));
        }
        html.push_str("</div></div>");
        html
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_legacy_copy_binds_by_hash_or_by_file_id_name_and_size() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        fs::write(&file, "bytes").unwrap();
        let hash = hex::encode(Sha256::digest("bytes"));
        let row = |size: Option<i64>, hash: Option<&str>| Recorded {
            size,
            hash: hash.map(str::to_owned),
        };
        let id = "5432109876543_photo.jpg";
        // The hash decides alone: any name, any recorded size, in any case.
        for rows in [
            vec![row(None, Some(&hash))],
            vec![row(Some(99), Some(&hash.to_uppercase()))],
            vec![row(Some(5), Some("00")), row(None, Some(&hash))],
        ] {
            assert_eq!(legacy_binding("x", &file, &rows), Some(Binding::Hash));
        }
        // Without a hash the name must carry a Telegram file id, and the size
        // must be recorded and match.
        assert_eq!(
            legacy_binding(id, &file, &[row(Some(5), None)]),
            Some(Binding::NameAndSize)
        );
        for (name, rows) in [
            (id, vec![row(Some(5), Some("00"))]),
            (id, vec![row(Some(4), None)]),
            (id, vec![row(None, None)]),
            (id, vec![row(Some(0), None)]),
            (id, vec![]),
            ("543210987654", vec![row(Some(4), None)]),
            ("12345678901_photo.jpg", vec![row(Some(5), None)]),
            ("100_20200102_030405.jpg", vec![row(Some(5), None)]),
            ("None.jpg", vec![row(Some(5), None)]),
        ] {
            assert_eq!(legacy_binding(name, &file, &rows), None, "{name} {rows:?}");
        }
        // A hash row that matches wins over a name and size row.
        assert_eq!(
            legacy_binding(id, &file, &[row(Some(5), None), row(None, Some(&hash))]),
            Some(Binding::Hash)
        );
        // An empty file binds only to a row that records an empty attachment.
        let empty = dir.path().join("empty");
        fs::write(&empty, "").unwrap();
        let none = hex::encode(Sha256::digest(""));
        assert_eq!(legacy_binding(id, &empty, &[row(None, Some(&none))]), None);
        assert_eq!(
            legacy_binding(id, &empty, &[row(Some(0), Some(&none))]),
            Some(Binding::Hash)
        );
        assert_eq!(
            legacy_binding(id, &dir.path().join("gone"), &[row(None, Some(&hash))]),
            None
        );
        assert_eq!(
            legacy_binding(id, dir.path(), &[row(None, Some(&hash))]),
            None
        );
    }

    #[test]
    fn only_the_three_chats_of_an_old_folder_claim_its_files() {
        assert_eq!(folder_chats("7/a.jpg"), Some([7, -7, -1_000_000_000_007]));
        assert_eq!(folder_chats(r"7\a.jpg"), Some([7, -7, -1_000_000_000_007]));
        for bad in [
            "-7/a.jpg",
            "+7/a.jpg",
            "0/a.jpg",
            "x/a.jpg",
            "/7/a.jpg",
            "99999999999999999999/a",
        ] {
            assert_eq!(folder_chats(bad), None, "{bad}");
        }
        assert_eq!(folder_chats(&format!("{}/a", i64::MAX)), None);
    }

    #[test]
    fn exhausted_budget_still_requests_cached_posters() {
        struct Cached(PathBuf);
        impl MediaSource for Cached {
            fn resolve(&self, _: &str, _: i64, _: i64) -> Option<PathBuf> {
                Some(self.0.clone())
            }
            fn poster(
                &mut self,
                _: &Value,
                _: &Path,
                may_generate: bool,
            ) -> io::Result<Option<Vec<u8>>> {
                assert!(!may_generate);
                Ok(Some(b"cached".to_vec()))
            }
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut source = Cached(file.path().into());
        let mut files = Files {
            spent: POSTER_BUDGET,
            ..Default::default()
        };
        let opts = HtmlExportOptions {
            media: ["video"].into(),
            ..Default::default()
        };
        let msg =
            json!({"id":1,"media":[{"type":"video","file_path":"video.mp4","downloaded":true}]});
        let plans = plan(&msg, 1, 1, -7, &opts, &source);
        let mut zip = Zip::new(io::sink(), "top/".into());
        let card = files
            .copy(
                plans,
                &msg,
                &opts,
                &mut source,
                &mut zip,
                &mut Default::default(),
            )
            .unwrap();
        assert!(card.contains(r#"poster="video_files/1_1_thumb.webp""#));
    }

    const POSTER: &[u8] = b"RIFF\x04\0\0\0WEBP";

    fn no_generator(_: &Path) -> Option<Vec<u8>> {
        panic!("a cached or non-video row must not start ffmpeg")
    }

    /// `<base>/media/-7/clip.mp4`, with `-7` a chat folder.
    fn archive(base: &Path, name: &str) -> (PathBuf, PathBuf, Value) {
        let root = base.join("media");
        fs::create_dir_all(root.join("-7")).unwrap();
        let file = root.join("-7").join(name);
        fs::write(&file, b"video").unwrap();
        (root, file, json!({"file_path": format!("-7/{name}")}))
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_thumbs_poster_reaches_zip_without_generating() {
        let base = tempfile::tempdir().unwrap();
        let (root, _, _) = archive(base.path(), "clip.mp4");
        let thumbs = base.path().join("thumbs");
        fs::create_dir_all(thumbs.join("320/-7")).unwrap();
        fs::write(thumbs.join("320/-7/clip.mp4.webp"), POSTER).unwrap();
        std::os::unix::fs::symlink(&thumbs, root.join(".thumbs")).unwrap();
        let mut source = ArchiveMedia::new(&root, None, no_generator);
        let opts = HtmlExportOptions {
            media: ["video"].into(),
            ..Default::default()
        };
        let msg =
            json!({"id":1,"media":[{"type":"video","file_path":"-7/clip.mp4","downloaded":true}]});
        let plans = plan(&msg, 1, 1, -7, &opts, &source);
        let mut out = Vec::new();
        let mut zip = Zip::new(&mut out, "top/".into());
        let card = Files::default()
            .copy(
                plans,
                &msg,
                &opts,
                &mut source,
                &mut zip,
                &mut Default::default(),
            )
            .unwrap();
        drop(zip);
        assert!(card.contains(r#"poster="video_files/1_1_thumb.webp""#));
        assert!(out.windows(26).any(|w| w == b"video_files/1_1_thumb.webp"));
    }

    #[test]
    fn generated_poster_is_cached_and_reused_by_the_next_export() {
        let base = tempfile::tempdir().unwrap();
        let (root, file, media) = archive(base.path(), "clip.MP4");
        let mut calls = 0;
        let mut first = ArchiveMedia::new(&root, None, |_: &Path| {
            calls += 1;
            Some(POSTER.to_vec())
        });
        assert_eq!(first.poster(&media, &file, false).unwrap(), None);
        assert_eq!(first.poster(&media, &file, true).unwrap().unwrap(), POSTER);
        drop(first);
        assert_eq!(calls, 1);
        let saved = root.join(".thumbs/320/-7/clip.MP4.webp");
        assert_eq!(fs::read(saved).unwrap(), POSTER);
        let mut next = ArchiveMedia::new(&root, None, no_generator);
        assert_eq!(next.poster(&media, &file, false).unwrap().unwrap(), POSTER);
    }

    #[test]
    fn configured_cache_outside_root_is_created_and_written() {
        let base = tempfile::tempdir().unwrap();
        let (root, file, media) = archive(base.path(), "clip.webm");
        let cache = base.path().join("cache/thumbs");
        let mut source = ArchiveMedia::new(&root, Some(cache.as_path()), |_: &Path| {
            Some(POSTER.to_vec())
        });
        assert!(source.poster(&media, &file, true).unwrap().is_some());
        let scoped = thumbnail_cache_dir(&root, Some(cache.as_path()));
        assert_eq!(
            fs::read(scoped.join("320/-7/clip.webm.webp")).unwrap(),
            POSTER
        );
        assert!(!root.join(".thumbs").exists());
    }

    #[test]
    fn long_names_use_the_viewer_hash_key() {
        let base = tempfile::tempdir().unwrap();
        let name = format!("{}.mp4", "v".repeat(250));
        let (root, file, media) = archive(base.path(), &name);
        let mut source = ArchiveMedia::new(&root, None, |_: &Path| Some(POSTER.to_vec()));
        source.poster(&media, &file, true).unwrap();
        let key = hex::encode(Sha256::digest(name.as_bytes()));
        assert!(root.join(format!(".thumbs/320/-7/{key}.webp")).is_file());
    }

    #[cfg(unix)]
    #[test]
    fn writes_never_follow_links_out_of_the_cache() {
        use std::os::unix::fs::symlink;
        let base = tempfile::tempdir().unwrap();
        let (root, file, media) = archive(base.path(), "clip.mp4");
        let outside = base.path().join("outside");
        fs::create_dir(&outside).unwrap();
        // A .thumbs link out of the root is read, as Python does, never written.
        symlink(&outside, root.join(".thumbs")).unwrap();
        let mut source = ArchiveMedia::new(&root, None, |_: &Path| Some(POSTER.to_vec()));
        assert!(source.poster(&media, &file, true).unwrap().is_some());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        // A linked segment below a configured cache is not followed.
        let cache = base.path().join("cache");
        let scoped = thumbnail_cache_dir(&root, Some(cache.as_path()));
        fs::create_dir_all(scoped.join("320")).unwrap();
        symlink(&outside, scoped.join("320/-7")).unwrap();
        let mut source = ArchiveMedia::new(&root, Some(cache.as_path()), |_: &Path| {
            Some(POSTER.to_vec())
        });
        assert!(source.poster(&media, &file, true).unwrap().is_some());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        // An existing entry, even a dangling link, is never replaced.
        fs::remove_file(scoped.join("320/-7")).unwrap();
        fs::create_dir(scoped.join("320/-7")).unwrap();
        let dest = scoped.join("320/-7/clip.mp4.webp");
        symlink(outside.join("target"), &dest).unwrap();
        let mut source = ArchiveMedia::new(&root, Some(cache.as_path()), |_: &Path| {
            Some(POSTER.to_vec())
        });
        assert!(source.poster(&media, &file, true).unwrap().is_some());
        assert!(fs::symlink_metadata(&dest).unwrap().is_symlink());
        assert!(!outside.join("target").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_write_stops_cache_writes() {
        let base = tempfile::tempdir().unwrap();
        let (root, file, media) = archive(base.path(), "clip.mp4");
        let mut source = ArchiveMedia::new(&root, None, |_: &Path| Some(POSTER.to_vec()));
        // The cache cannot publish a name with a NUL byte; the poster still reaches the export.
        let refused = json!({"file_path": "-7/bad\0.mp4"});
        assert!(source.poster(&refused, &file, true).unwrap().is_some());
        assert!(source.poster(&media, &file, true).unwrap().is_some());
        assert!(!root.join(".thumbs/320/-7/clip.mp4.webp").exists());
        assert_eq!(
            fs::read_dir(root.join(".thumbs/320/-7")).unwrap().count(),
            0
        );
    }

    #[test]
    fn legacy_still_ambiguity_is_checked_where_the_file_was_found() {
        let base = tempfile::tempdir().unwrap();
        let (root, _, _) = archive(base.path(), "v.mp4");
        // The stored folder `7` exists but holds no copy; the file resolves to `-7`.
        fs::create_dir(root.join("7")).unwrap();
        fs::create_dir_all(root.join(".thumbs/400/7")).unwrap();
        fs::write(root.join(".thumbs/400/7/v.webp"), POSTER).unwrap();
        let media = json!({"file_path": "7/v.mp4"});
        let mut source = LocalMedia(Some(&root));
        let file = source.resolve("7/v.mp4", 1, -7).unwrap();
        assert_eq!(file, root.join("-7/v.mp4").canonicalize().unwrap());
        assert_eq!(
            source.poster(&media, &file, false).unwrap().unwrap(),
            POSTER
        );
        fs::write(root.join("-7/v.jpg"), b"photo").unwrap();
        assert_eq!(source.poster(&media, &file, false).unwrap(), None);
    }

    #[test]
    fn non_video_names_never_generate() {
        let base = tempfile::tempdir().unwrap();
        let (root, file, media) = archive(base.path(), "clip.bin");
        let mut source = ArchiveMedia::new(&root, None, no_generator);
        assert_eq!(source.poster(&media, &file, true).unwrap(), None);
        assert!(!root.join(".thumbs").exists());
    }

    #[cfg(unix)]
    #[test]
    fn root_is_canonicalized_once_per_export() {
        use std::os::unix::fs::symlink;
        let base = tempfile::tempdir().unwrap();
        for dir in ["one", "two"] {
            fs::create_dir_all(base.path().join(dir).join("-7")).unwrap();
            fs::write(base.path().join(dir).join("-7/a.jpg"), dir).unwrap();
        }
        let root = base.path().join("media");
        symlink(base.path().join("one"), &root).unwrap();
        let source = ArchiveMedia::new(&root, None, no_generator);
        // Repointing the root mid-export does not change where rows resolve.
        fs::remove_file(&root).unwrap();
        symlink(base.path().join("two"), &root).unwrap();
        for _ in 0..3 {
            let path = source.resolve("-7/a.jpg", 1, -7).unwrap();
            assert_eq!(fs::read(path).unwrap(), b"one");
        }
        assert_eq!(
            fs::read(media_source("-7/a.jpg", &root, -7, |_, _, _| false).unwrap()).unwrap(),
            b"two"
        );
    }

    #[test]
    fn missing_shared_file_counted_for_each_alias() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        let root = file.path().parent().unwrap().to_owned();
        let mut source = LocalMedia(Some(&root));
        let media = json!({"type":"photo","file_path":path,"downloaded":true});
        let msg = json!({"id":1,"media":[media,media]});
        let opts = HtmlExportOptions {
            media: ["photo"].into(),
            ..Default::default()
        };
        let plans = plan(&msg, 1, 1, -7, &opts, &source);
        assert!(plans.iter().all(|p| p.file.is_ok()));
        drop(file);
        let mut zip = Zip::new(io::sink(), "top/".into());
        let mut skips = Default::default();
        let card = Files::default()
            .copy(plans, &msg, &opts, &mut source, &mut zip, &mut skips)
            .unwrap();
        assert_eq!(skips[&Skip::Missing], 2);
        assert!(!card.contains("href="));
    }

    #[test]
    fn configured_cache_hits_viewer_warmed_root_scoped_poster() {
        let base = tempfile::tempdir().unwrap();
        let (root, file, media) = archive(base.path(), "clip.mp4");
        let cache = base.path().join("shared-cache");
        let canonical = root.canonicalize().unwrap();
        let scope = hex::encode(Sha256::digest(canonical.as_os_str().as_encoded_bytes()));
        let warmed = cache.join(&scope).join("320/-7/clip.mp4.webp");
        fs::create_dir_all(warmed.parent().unwrap()).unwrap();
        fs::write(&warmed, POSTER).unwrap();

        assert_eq!(
            cached_poster(&media, &file, &root, Some(&cache)).as_deref(),
            Some(POSTER),
            "cached_poster must hit the viewer's root-scoped cache"
        );
        let mut source = ArchiveMedia::new(&root, Some(cache.as_path()), no_generator);
        assert_eq!(
            source.poster(&media, &file, false).unwrap().as_deref(),
            Some(POSTER),
            "ArchiveMedia must hit the viewer's root-scoped cache without generating"
        );
    }

    #[test]
    fn configured_cache_matching_default_thumbs_path_still_uses_root_scope() {
        let base = tempfile::tempdir().unwrap();
        let (root, file, media) = archive(base.path(), "clip.mp4");
        let default_thumbs = root.join(".thumbs");
        let canonical = root.canonicalize().unwrap();
        let scope = hex::encode(Sha256::digest(canonical.as_os_str().as_encoded_bytes()));
        let warmed = default_thumbs.join(&scope).join("320/-7/clip.mp4.webp");
        fs::create_dir_all(warmed.parent().unwrap()).unwrap();
        fs::write(&warmed, POSTER).unwrap();

        let normalized = PathBuf::from(format!("{}/./.thumbs/", root.display()));
        for configured in [default_thumbs.as_path(), normalized.as_path()] {
            assert_eq!(
                cached_poster(&media, &file, &root, Some(configured)).as_deref(),
                Some(POSTER),
                "cached_poster must keep root scoping for configured {}",
                configured.display()
            );
            let mut source = ArchiveMedia::new(&root, Some(configured), no_generator);
            assert_eq!(
                source.poster(&media, &file, false).unwrap().as_deref(),
                Some(POSTER),
                "ArchiveMedia must keep root scoping for configured {}",
                configured.display()
            );
        }
    }
}
