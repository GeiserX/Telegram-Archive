//! Media helpers and maintenance commands.
//!
//! Mirrors `telegram_archive/media_integrity.py`, `repair_media_extensions.py`,
//! `migrate_shared_media.py`, the media half of `message_utils.py`, avatar
//! naming from `avatar_utils.py` and the offline parts of `map_preview.py`.
//!
//! Safety rule: every path this module writes or follows is resolved against
//! `cfg.media_path` and must stay inside it. A stored absolute path from
//! another mount, a `..` segment, or a symlink pointing out of the archive is
//! never used as a write target; such a row is reported as not provable.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, watch};

use crate::config::Config;
use crate::db::{Bind, Database};
use crate::error::{Error, Result};
use crate::util;

pub const SHARED_DIR_NAME: &str = "_shared";
pub const STATE_PRESENT: &str = "present";
pub const STATE_RESTORED: &str = "restored";
pub const STATE_RESTORABLE: &str = "restorable";
pub const STATE_REFETCH: &str = "refetch";
pub const STATE_MISSING: &str = "missing";
pub const STATE_KEPT: &str = "kept";
pub const STATE_PLACEHOLDER: &str = "placeholder";
pub const STATE_NOT_VISIBLE: &str = "not_visible";
pub const CUT_TRUNCATED: &str = "truncated";
pub const CUT_SUSPICIOUS: &str = "suspicious";

pub const ISO_BMFF_EXTENSIONS: &[&str] = &["mp4", "m4v", "m4a", "mov", "3gp"];
pub const CUT_SHORT_GRAIN: u64 = 128 * 1024;
pub const CHANNEL_ID_OFFSET: i64 = 1_000_000_000_000;

// A store keyed by document id, shared by every chat and account. These live
// in the same media root as the archive's chat folders.
pub const THUMB_SIZE: u32 = 320;
pub const ALLOWED_THUMB_SIZES: &[u32] = &[200, THUMB_SIZE, 400];
pub const THUMB_QUALITY: u8 = 80;
pub const MAX_THUMB_SOURCE_BYTES: u64 = 50 * 1024 * 1024;
pub const MAX_THUMB_SOURCE_PIXELS: u64 = 25_000_000;

pub const MAP_WIDTH: u32 = 320;
pub const MAP_HEIGHT: u32 = 240;
pub const MAP_ZOOM: i32 = 15;
pub const MAP_SCALE: u32 = 2;

pub use crate::util::{build_media_filename, sanitize_media_filename};

// ---------------------------------------------------------------------------
// Filename helpers
// ---------------------------------------------------------------------------

const FALLBACK_MEDIA_EXTENSIONS: &[(&str, &str)] = &[
    ("photo", "jpg"),
    ("video", "mp4"),
    ("video_note", "mp4"),
    ("animation", "mp4"),
    ("voice", "ogg"),
    ("audio", "mp3"),
    ("sticker", "webp"),
    ("document", "bin"),
    ("webpage", "jpg"),
];

/// A deterministic name for media with no usable original document name.
pub fn fallback_media_filename(
    telegram_file_id: Option<&str>,
    media_type: &str,
    mime_type: Option<&str>,
    message_id: Option<i64>,
) -> String {
    let guessed: Option<&str> = mime_type.and_then(|mime| {
        mime_guess::get_mime_extensions_str(mime).and_then(|exts| exts.first().copied())
    });
    let extension = match guessed {
        Some("jpe") => "jpg".to_string(),
        Some(ext) => ext.to_string(),
        None => FALLBACK_MEDIA_EXTENSIONS
            .iter()
            .find(|(kind, _)| *kind == media_type)
            .map(|(_, ext)| ext.to_string())
            .unwrap_or_else(|| "bin".to_string()),
    };
    if let Some(file_id) = telegram_file_id.filter(|value| !value.is_empty()) {
        let safe_id = file_id.replace(['/', '\\'], "_");
        return format!("{safe_id}.{extension}");
    }
    let message = message_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    format!("{message}_{media_type}.{extension}")
}

// ---------------------------------------------------------------------------
// Hashing
// ---------------------------------------------------------------------------

/// Whole-file SHA-256, `None` when the file cannot be read.
pub fn compute_file_hash(path: &Path) -> Option<String> {
    util::sha256_file_chunked(path)
}

/// The awaitable form capture paths should use; the hash runs off the reactor.
pub async fn compute_file_hash_async(path: &Path) -> Option<String> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || compute_file_hash_cached(&path))
        .await
        .ok()
        .flatten()
}

struct HashCacheEntry {
    mtime: std::time::SystemTime,
    size: u64,
    hash: String,
}

fn hash_cache() -> &'static Mutex<HashMap<PathBuf, HashCacheEntry>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, HashCacheEntry>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `compute_file_hash` with an `(mtime, size)`-validated memo.
pub fn compute_file_hash_cached(path: &Path) -> Option<String> {
    let metadata = std::fs::metadata(path).ok()?;
    let mtime = metadata.modified().ok()?;
    let size = metadata.len();
    if let Ok(cache) = hash_cache().lock() {
        if let Some(hit) = cache.get(path) {
            if hit.mtime == mtime && hit.size == size {
                return Some(hit.hash.clone());
            }
        }
    }
    let hash = compute_file_hash(path)?;
    if let Ok(mut cache) = hash_cache().lock() {
        if cache.len() >= 4096 {
            cache.clear();
        }
        cache.insert(
            path.to_path_buf(),
            HashCacheEntry {
                mtime,
                size,
                hash: hash.clone(),
            },
        );
    }
    Some(hash)
}

/// The hash of a buffer, hex encoded.
pub fn hash_bytes(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

// ---------------------------------------------------------------------------
// Path handling
// ---------------------------------------------------------------------------

/// Lexical `..`/`.` normalization, like `os.path.normpath` (no filesystem call).
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::Normal(name) => out.push(name),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// `os.path.realpath` for a path that may not exist yet: resolve the nearest
/// existing ancestor and append the remainder lexically.
fn realpath_lenient(path: &Path) -> Option<PathBuf> {
    let normalized = normalize_lexical(path);
    let mut candidate = normalized.clone();
    let mut tail = Vec::new();
    loop {
        if let Ok(real) = std::fs::canonicalize(&candidate) {
            let mut out = real;
            for part in tail.iter().rev() {
                out.push(part);
            }
            return Some(normalize_lexical(&out));
        }
        {
            let name = candidate.file_name()?;
            tail.push(name.to_os_string());
            if !candidate.pop() {
                return None;
            }
        }
    }
}

fn path_starts_with(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

/// Absolute or media-root-relative stored path, matching Python's
/// `resolve_stored_media_path` contract.
///
/// Absolute values are returned unchanged: modern archives store them,
/// including rows written under another root before the archive was moved. A
/// relative value is joined to the media root and must stay inside it; callers
/// that write or replace what this returns rely on that bound.
pub fn resolve_stored_media_path(file_path: Option<&str>, media_root: &Path) -> Option<PathBuf> {
    let file_path = file_path.filter(|value| !value.is_empty())?;
    let stored = Path::new(file_path);
    if stored.is_absolute() {
        return Some(normalize_lexical(stored));
    }
    let root = normalize_lexical(media_root);
    let candidate = normalize_lexical(&root.join(stored));
    if candidate != root && path_starts_with(&candidate, &root) {
        Some(candidate)
    } else {
        None
    }
}

/// The real media root when the archive's disk is visibly mounted, else `None`.
///
/// A missing, unreadable, or empty root means the process cannot tell a
/// missing file from an unmounted volume; on that evidence nothing is marked.
pub fn visible_media_root(media_root: &Path) -> Option<PathBuf> {
    let metadata = std::fs::metadata(media_root).ok()?;
    if !metadata.is_dir() {
        return None;
    }
    let mut entries = std::fs::read_dir(media_root).ok()?;
    let first = entries.next()?;
    let _entry = first.ok()?;
    std::fs::canonicalize(media_root).ok()
}

/// True when `path` is gone (or a dangling link) with its parent inside `root`.
pub fn missing_under_root(path: Option<&Path>, root: &Path) -> bool {
    let Some(path) = path else {
        return false;
    };
    match std::fs::metadata(path) {
        Ok(_) => return false,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return false,
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    if !std::fs::metadata(parent)
        .map(|meta| meta.is_dir())
        .unwrap_or(false)
    {
        return false;
    }
    let Some(real_parent) = realpath_lenient(parent) else {
        return false;
    };
    path_starts_with(&real_parent, root)
}

fn create_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(not(unix))]
    {
        let _ = (target, link);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symlinks are not supported on this platform",
        ))
    }
}

/// Relative path from one directory to a target, both absolute.
pub fn relative_path(from_dir: &Path, target: &Path) -> PathBuf {
    let from: Vec<_> = normalize_lexical(from_dir)
        .components()
        .map(|c| c.as_os_str().to_owned())
        .collect();
    let to: Vec<_> = normalize_lexical(target)
        .components()
        .map(|c| c.as_os_str().to_owned())
        .collect();
    let common = from
        .iter()
        .zip(to.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let mut out = PathBuf::new();
    for _ in common..from.len() {
        out.push("..");
    }
    for part in &to[common..] {
        out.push(part);
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

// ---------------------------------------------------------------------------
// Shared store / dedup links
// ---------------------------------------------------------------------------

/// The sharded path for a file in `_shared`: `<hash[:2]>/<name>` when known.
pub fn get_shared_file_path(
    shared_dir: &Path,
    file_name: &str,
    content_hash: Option<&str>,
) -> PathBuf {
    let name = Path::new(file_name)
        .file_name()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("file"));
    if let Some(hash) = content_hash.filter(|hash| hash.len() >= 2) {
        let bucket = &hash[..2];
        return shared_dir.join(bucket).join(name);
    }
    shared_dir.join(name)
}

fn lexists(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Find an existing file in `_shared`, sharded first, then flat. Symlinks count.
pub fn resolve_shared_file_path(
    shared_dir: &Path,
    file_name: &str,
    content_hash: Option<&str>,
) -> Option<PathBuf> {
    let name = Path::new(file_name).file_name()?;
    if let Some(hash) = content_hash.filter(|hash| hash.len() >= 2) {
        let sharded = shared_dir.join(&hash[..2]).join(name);
        if lexists(&sharded) {
            return Some(sharded);
        }
    } else if let Ok(entries) = std::fs::read_dir(shared_dir) {
        for entry in entries.flatten() {
            let entry_name = entry.file_name();
            if entry_name.to_string_lossy().chars().count() == 2
                && entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
            {
                let candidate = entry.path().join(name);
                if lexists(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    let flat = shared_dir.join(name);
    if lexists(&flat) {
        return Some(flat);
    }
    None
}

/// The `_shared` path a chat-folder symlink names, or `None` when the link
/// leaves the shared store. Only the link's own text is read.
pub fn shared_link_target(path: &Path, shared_dir: &Path) -> Option<PathBuf> {
    let target = std::fs::read_link(path).ok()?;
    let target = if target.is_absolute() {
        target
    } else {
        path.parent()?.join(target)
    };
    let target = normalize_lexical(&target);
    let parent = realpath_lenient(target.parent()?)?;
    let root = realpath_lenient(shared_dir)?;
    if !path_starts_with(&parent, &root) {
        return None;
    }
    Some(parent.join(target.file_name()?))
}

/// The missing `_shared` entry behind a broken chat-folder link, or `None`.
pub fn broken_shared_link_target(path: &Path, shared_dir: &Path) -> Option<PathBuf> {
    let target = shared_link_target(path, shared_dir)?;
    if lexists(&target) {
        return None;
    }
    Some(target)
}

/// Make `dest` hold the bytes of `source`, never replacing an existing entry.
pub fn place_copy(source: &Path, dest: &Path) -> std::io::Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let real_source = realpath_lenient(source)
        .filter(|path| path.exists())
        .unwrap_or_else(|| source.to_path_buf());
    match std::fs::hard_link(&real_source, dest) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Err(error),
        Err(_) => {}
    }
    let token = rand::random::<u64>();
    let temporary = dest.with_file_name(format!(
        "{}.{}.{}.part",
        dest.file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("file"),
        std::process::id(),
        token
    ));
    let result = (|| -> std::io::Result<()> {
        std::fs::copy(&real_source, &temporary)?;
        if lexists(dest) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "destination exists",
            ));
        }
        std::fs::rename(&temporary, dest)
    })();
    if lexists(&temporary) {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Remove a newly downloaded duplicate when the same bytes already live in
/// `_shared`; returns `(resolved_path, content_hash, reused_existing)`.
pub async fn deduplicate_shared_file(
    database: &Database,
    shared_file_path: &Path,
    shared_dir: &Path,
    account_id: i64,
) -> (PathBuf, Option<String>, bool) {
    let Some(content_hash) = compute_file_hash_cached(shared_file_path) else {
        return (shared_file_path.to_path_buf(), None, false);
    };
    let existing = database
        .fetch_one(
            "SELECT file_name, content_hash FROM media WHERE account_id = ? AND content_hash = ? AND downloaded = 1 AND file_name IS NOT NULL LIMIT 1",
            &[Bind::I64(account_id), Bind::text(content_hash.clone())],
        )
        .await
        .ok()
        .flatten();
    let Some(existing) = existing else {
        return (shared_file_path.to_path_buf(), Some(content_hash), false);
    };
    let Some(file_name) = existing.get("file_name").and_then(Value::as_str) else {
        return (shared_file_path.to_path_buf(), Some(content_hash), false);
    };
    let existing_hash = existing
        .get("content_hash")
        .and_then(Value::as_str)
        .unwrap_or(&content_hash);
    let Some(existing_shared) =
        resolve_shared_file_path(shared_dir, file_name, Some(existing_hash))
    else {
        return (shared_file_path.to_path_buf(), Some(content_hash), false);
    };
    let Some(real_shared_dir) = realpath_lenient(shared_dir) else {
        return (shared_file_path.to_path_buf(), Some(content_hash), false);
    };
    let Some(real_existing) = realpath_lenient(&existing_shared) else {
        return (shared_file_path.to_path_buf(), Some(content_hash), false);
    };
    if !path_starts_with(&real_existing, &real_shared_dir) {
        return (shared_file_path.to_path_buf(), Some(content_hash), false);
    }
    if !existing_shared.exists() || existing_shared == shared_file_path {
        return (shared_file_path.to_path_buf(), Some(content_hash), false);
    }
    let _ = std::fs::remove_file(shared_file_path);
    (existing_shared, Some(content_hash), true)
}

// ---------------------------------------------------------------------------
// Integrity primitives
// ---------------------------------------------------------------------------

/// The other id forms of a chat's media folder: `N`, `-N`, and `-100N`.
pub fn chat_folder_alternates(folder: &str) -> Vec<String> {
    let Ok(value) = folder.parse::<i64>() else {
        return Vec::new();
    };
    let mut raw = value.unsigned_abs() as i128;
    if raw > CHANNEL_ID_OFFSET as i128 {
        raw -= CHANNEL_ID_OFFSET as i128;
    }
    if raw == 0 {
        return Vec::new();
    }
    let forms = [
        raw.to_string(),
        (-raw).to_string(),
        (-(CHANNEL_ID_OFFSET as i128 + raw)).to_string(),
    ];
    forms.into_iter().filter(|form| form != folder).collect()
}

/// Alternate folder names for legacy positive/negative id paths (web layout).
pub fn legacy_folder_alternates(folder: &str) -> Vec<String> {
    let Ok(value) = folder.parse::<i64>() else {
        return Vec::new();
    };
    if value >= 0 {
        if value == 0 {
            return Vec::new();
        }
        return vec![
            format!("-{value}"),
            format!("-{}", CHANNEL_ID_OFFSET as i128 + value as i128),
        ];
    }
    let raw = value.unsigned_abs() as i128;
    if raw > CHANNEL_ID_OFFSET as i128 {
        vec![(raw - CHANNEL_ID_OFFSET as i128).to_string()]
    } else {
        vec![raw.to_string()]
    }
}

/// Whether an MP4-family file ends before its own top-level boxes do.
///
/// `None` when the file cannot be read, is empty, does not start with `ftyp`,
/// or holds a malformed box: such a file is not judged.
pub fn iso_bmff_incomplete(path: &Path) -> Option<bool> {
    let mut file = std::fs::File::open(path).ok()?;
    let end = file.metadata().ok()?.len();
    if end == 0 {
        return None;
    }
    let mut offset: u64 = 0;
    let mut seen_moov = false;
    while offset < end {
        file.seek(SeekFrom::Start(offset)).ok()?;
        let mut header = [0u8; 8];
        if file.read_exact(&mut header).is_err() {
            return if offset == 0 { None } else { Some(true) };
        }
        let size32 = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
        let kind = &header[4..8];
        if offset == 0 && kind != b"ftyp" {
            return None;
        }
        let mut header_len: u64 = 8;
        let mut size = u64::from(size32);
        if size32 == 1 {
            let mut large = [0u8; 8];
            if file.read_exact(&mut large).is_err() {
                return Some(true);
            }
            size = u64::from_be_bytes(large);
            header_len = 16;
        }
        if kind == b"moov" {
            seen_moov = true;
        }
        if size == 0 {
            break;
        }
        if size < header_len {
            return None;
        }
        if offset
            .checked_add(size)
            .map(|sum| sum > end)
            .unwrap_or(true)
        {
            return Some(true);
        }
        offset += size;
    }
    Some(!seen_moov)
}

/// The state of an MP4-family file that may have been cut short by a download.
pub fn cut_short_state(path: Option<&Path>) -> Option<&'static str> {
    let path = path?;
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| ext.to_ascii_lowercase())?;
    if !ISO_BMFF_EXTENSIONS.contains(&extension.as_str()) {
        return None;
    }
    if iso_bmff_incomplete(path) != Some(true) {
        return None;
    }
    let size = std::fs::metadata(path).ok()?.len();
    if size % CUT_SHORT_GRAIN == 0 {
        Some(CUT_TRUNCATED)
    } else {
        Some(CUT_SUSPICIOUS)
    }
}

/// The width and height a picture is drawn at, from its header (EXIF-aware).
pub fn image_header_size(path: Option<&Path>) -> Option<(u32, u32)> {
    let path = path?;
    let reader = image::ImageReader::open(path).ok()?;
    let reader = reader.with_guessed_format().ok()?;
    let (mut width, mut height) = reader.into_dimensions().ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    if let Some(orientation) = jpeg_exif_orientation(path) {
        if (5..=8).contains(&orientation) {
            std::mem::swap(&mut width, &mut height);
        }
    }
    Some((width, height))
}

/// EXIF orientation from a JPEG's APP1 segment, without decoding pixels.
fn jpeg_exif_orientation(path: &Path) -> Option<u16> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut magic = [0u8; 2];
    file.read_exact(&mut magic).ok()?;
    if magic != [0xFF, 0xD8] {
        return None;
    }
    loop {
        let mut marker = [0u8; 2];
        if file.read_exact(&mut marker).is_err() {
            return None;
        }
        if marker[0] != 0xFF {
            return None;
        }
        let code = marker[1];
        if code == 0xD9 || code == 0xDA {
            return None;
        }
        if (0xD0..=0xD8).contains(&code) || code == 0x01 {
            continue;
        }
        let mut length = [0u8; 2];
        file.read_exact(&mut length).ok()?;
        let length = u16::from_be_bytes(length) as usize;
        if length < 2 {
            return None;
        }
        let payload_len = length - 2;
        if code == 0xE1 {
            let mut payload = vec![0u8; payload_len];
            file.read_exact(&mut payload).ok()?;
            if payload.starts_with(b"Exif\0\0") {
                return tiff_orientation(&payload[6..]);
            }
            return None;
        }
        file.seek(SeekFrom::Current(payload_len as i64)).ok()?;
    }
}

fn tiff_orientation(tiff: &[u8]) -> Option<u16> {
    if tiff.len() < 8 {
        return None;
    }
    let little = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let read_u16 = |bytes: &[u8]| -> u16 {
        if little {
            u16::from_le_bytes([bytes[0], bytes[1]])
        } else {
            u16::from_be_bytes([bytes[0], bytes[1]])
        }
    };
    let read_u32 = |bytes: &[u8]| -> u32 {
        if little {
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        } else {
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        }
    };
    if read_u16(&tiff[2..4]) != 42 {
        return None;
    }
    let offset = read_u32(&tiff[4..8]) as usize;
    if tiff.len() < offset + 2 {
        return None;
    }
    let entries = read_u16(&tiff[offset..offset + 2]) as usize;
    for index in 0..entries {
        let start = offset + 2 + index * 12;
        if tiff.len() < start + 12 {
            return None;
        }
        let tag = read_u16(&tiff[start..start + 2]);
        if tag == 0x0112 {
            return Some(read_u16(&tiff[start + 8..start + 10]));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Row inspection
// ---------------------------------------------------------------------------

/// What one row's path holds, and where a copy of its file is.
#[derive(Debug, Clone, Default)]
pub struct MediaInspection {
    pub state: String,
    pub path: Option<PathBuf>,
    pub restore_to: Option<PathBuf>,
    pub broken_link: bool,
    pub source: Option<PathBuf>,
    pub candidates_checked: Vec<PathBuf>,
}

fn row_str<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn row_i64(row: &Value, key: &str) -> Option<i64> {
    row.get(key).and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    })
}

fn telegram_file_name(name: &str) -> bool {
    let base = Path::new(name)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(name);
    let bytes = base.as_bytes();
    let mut digits = 0;
    for byte in bytes {
        if !byte.is_ascii_digit() {
            break;
        }
        digits += 1;
    }
    digits >= 12
}

fn candidate_matches(
    candidate: &Path,
    file_name: Option<&str>,
    content_hash: Option<&str>,
    file_size: Option<i64>,
) -> bool {
    if !candidate.is_file() {
        return false;
    }
    if let Some(hash) = content_hash.filter(|hash| !hash.is_empty()) {
        return compute_file_hash(candidate).as_deref() == Some(hash);
    }
    let Some(name) = file_name else {
        return false;
    };
    if !telegram_file_name(name) {
        return false;
    }
    match std::fs::metadata(candidate) {
        Ok(metadata) => {
            if let Some(expected) = file_size.filter(|size| *size > 0) {
                metadata.len() == expected as u64
            } else {
                metadata.len() > 0
            }
        }
        Err(_) => false,
    }
}

fn local_candidates(
    media_root: &Path,
    path: &Path,
    file_name: Option<&str>,
    content_hash: Option<&str>,
) -> Vec<PathBuf> {
    let shared_dir = media_root.join(SHARED_DIR_NAME);
    let mut candidates = Vec::new();
    let name = file_name.map(ToString::to_string).or_else(|| {
        path.file_name()
            .and_then(|value| value.to_str())
            .map(ToString::to_string)
    });
    if let Some(name) = name.as_deref() {
        if let Some(hash) = content_hash.filter(|hash| !hash.is_empty()) {
            if let Some(found) = resolve_shared_file_path(&shared_dir, name, Some(hash)) {
                candidates.push(found);
            }
        }
        if let Some(found) = resolve_shared_file_path(&shared_dir, name, None) {
            candidates.push(found);
        }
    }
    let folder = path
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|value| value.to_str())
        .unwrap_or("");
    let parent = path.parent().and_then(|parent| parent.parent());
    if let Some(parent) = parent {
        for alternate in chat_folder_alternates(folder) {
            if let Some(base) = path.file_name() {
                candidates.push(parent.join(&alternate).join(base));
            }
            if let Some(name) = file_name {
                let current = path.file_name().unwrap_or_else(|| std::ffi::OsStr::new(""));
                if std::ffi::OsStr::new(name) != current {
                    candidates.push(parent.join(&alternate).join(name));
                }
            }
        }
    }
    candidates
}

fn unique_paths(paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for path in paths {
        if seen.insert(path.clone()) {
            out.push(path);
        }
    }
    out
}

/// Classify one media row and find a copy of its file. Writes nothing.
pub fn inspect_media_row(
    row: &Value,
    media_root: &Path,
    extra_candidates: &[PathBuf],
) -> MediaInspection {
    let media_type = row_str(row, "type").unwrap_or("");
    if crate::message_utils::is_metadata_only_media_type(media_type) {
        return MediaInspection {
            state: STATE_PLACEHOLDER.to_string(),
            ..Default::default()
        };
    }
    let Some(path) = resolve_stored_media_path(row_str(row, "file_path"), media_root) else {
        return MediaInspection {
            state: STATE_MISSING.to_string(),
            ..Default::default()
        };
    };
    if path.is_file() {
        return MediaInspection {
            state: STATE_PRESENT.to_string(),
            path: Some(path),
            ..Default::default()
        };
    }
    let shared_dir = media_root.join(SHARED_DIR_NAME);
    let (restore_to, broken_link) = if lexists(&path) {
        match broken_shared_link_target(&path, &shared_dir) {
            Some(target) => (Some(target), true),
            None => {
                return MediaInspection {
                    state: STATE_KEPT.to_string(),
                    path: Some(path),
                    ..Default::default()
                };
            }
        }
    } else {
        (Some(path.clone()), false)
    };
    let file_name = row_str(row, "file_name")
        .map(ToString::to_string)
        .or_else(|| {
            path.file_name()
                .and_then(|value| value.to_str())
                .map(ToString::to_string)
        });
    let content_hash = row_str(row, "content_hash");
    let file_size = row_i64(row, "file_size");
    let mut candidates = local_candidates(media_root, &path, file_name.as_deref(), content_hash);
    candidates.extend(extra_candidates.iter().cloned());
    let mut checked = Vec::new();
    for candidate in unique_paths(candidates) {
        if let Some(target) = &restore_to {
            if realpath_lenient(&candidate) == realpath_lenient(target) {
                continue;
            }
        }
        let Some(candidate_real) = realpath_lenient(&candidate) else {
            continue;
        };
        checked.push(candidate.clone());
        if candidate_matches(
            &candidate_real,
            file_name.as_deref(),
            content_hash,
            file_size,
        ) {
            return MediaInspection {
                state: STATE_RESTORABLE.to_string(),
                path: Some(path),
                restore_to,
                broken_link,
                source: Some(candidate),
                candidates_checked: checked,
            };
        }
    }
    MediaInspection {
        state: STATE_MISSING.to_string(),
        path: Some(path),
        restore_to,
        broken_link,
        source: None,
        candidates_checked: checked,
    }
}

async fn hash_twin_paths(database: &Database, row: &Value, media_root: &Path) -> Vec<PathBuf> {
    let Some(content_hash) = row_str(row, "content_hash") else {
        return Vec::new();
    };
    let Ok(rows) = database
        .fetch_all(
            "SELECT file_path FROM media WHERE content_hash = ? AND file_path IS NOT NULL \
             UNION SELECT file_path FROM media_versions WHERE content_hash = ? AND file_path IS NOT NULL \
             LIMIT 20",
            &[Bind::text(content_hash), Bind::text(content_hash)],
        )
        .await
    else {
        return Vec::new();
    };
    rows.iter()
        .filter_map(|value| value.get("file_path").and_then(Value::as_str))
        .filter_map(|stored| resolve_stored_media_path(Some(stored), media_root))
        .collect()
}

/// `inspect_media_row`, also trying the paths of rows with the same hash.
pub async fn inspect_media_row_with_db(
    database: &Database,
    row: &Value,
    media_root: &Path,
) -> MediaInspection {
    let inspection = inspect_media_row(row, media_root, &[]);
    if inspection.state != STATE_MISSING
        || inspection.restore_to.is_none()
        || row_str(row, "content_hash").is_none()
    {
        return inspection;
    }
    let twins = hash_twin_paths(database, row, media_root).await;
    if twins.is_empty() {
        return inspection;
    }
    inspect_media_row(row, media_root, &twins)
}

/// Put the copy an inspection found where the row expects it.
pub fn restore_from_copy(inspection: &MediaInspection, media_root: &Path) -> bool {
    if inspection.state != STATE_RESTORABLE {
        return false;
    }
    let (Some(source), Some(target)) = (&inspection.source, &inspection.restore_to) else {
        return false;
    };
    let Some(root) = realpath_lenient(media_root) else {
        return false;
    };
    let Some(source_real) = realpath_lenient(source).filter(|path| path.is_file()) else {
        return false;
    };
    if !path_starts_with(&source_real, &root) {
        return false;
    }
    if let Some(parent) = target.parent() {
        let Some(real_parent) = realpath_lenient(parent) else {
            return false;
        };
        if !path_starts_with(&real_parent, &root) {
            return false;
        }
    } else {
        return false;
    }
    let shared_real = match realpath_lenient(&media_root.join(SHARED_DIR_NAME)) {
        Some(path) => path,
        None => return false,
    };
    let result = if !inspection.broken_link && path_starts_with(&source_real, &shared_real) {
        let Some(parent) = target.parent() else {
            return false;
        };
        if std::fs::create_dir_all(parent).is_err() {
            return false;
        }
        let relative = relative_path(parent, source);
        create_symlink(&relative, target)
    } else {
        place_copy(&source_real, target)
    };
    match result {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            inspection
                .path
                .as_ref()
                .map(|path| path.is_file())
                .unwrap_or(false)
                || target.is_file()
        }
        Err(error) => {
            tracing::warn!(
                "Could not restore a media file from its copy: {}",
                classify_io_error(&error)
            );
            false
        }
    }
}

fn classify_io_error(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::AlreadyExists => "FileExistsError",
        std::io::ErrorKind::PermissionDenied => "PermissionError",
        _ => "OSError",
    }
}

async fn mark_for_refetch(
    database: &Database,
    row: &Value,
    account_id: i64,
    keep_path: bool,
) -> bool {
    let Some(media_id) = row_str(row, "id") else {
        return false;
    };
    if keep_path {
        database
            .execute(
                "UPDATE media SET downloaded = 0, download_date = NULL, download_attempts = 0 \
                 WHERE account_id = ? AND id = ?",
                &[Bind::I64(account_id), Bind::text(media_id)],
            )
            .await
            .is_ok()
    } else {
        database
            .execute(
                "UPDATE media SET downloaded = 0, download_date = NULL, download_attempts = 0, file_path = NULL \
                 WHERE account_id = ? AND id = ?",
                &[Bind::I64(account_id), Bind::text(media_id)],
            )
            .await
            .is_ok()
    }
}

/// Make one row's path hold its file again, or hand it back to the download.
pub async fn repair_media_row(
    database: &Database,
    row: &Value,
    media_root: &Path,
    account_id: i64,
    refetch: bool,
) -> String {
    let Some(root) = visible_media_root(media_root) else {
        return STATE_NOT_VISIBLE.to_string();
    };
    let inspection = inspect_media_row_with_db(database, row, media_root).await;
    if [STATE_PRESENT, STATE_KEPT, STATE_PLACEHOLDER].contains(&inspection.state.as_str()) {
        return inspection.state;
    }
    if inspection.state == STATE_RESTORABLE && restore_from_copy(&inspection, media_root) {
        return STATE_RESTORED.to_string();
    }
    if !refetch
        || row_str(row, "id").is_none()
        || !missing_under_root(inspection.path.as_deref(), &root)
    {
        return STATE_MISSING.to_string();
    }
    if mark_for_refetch(database, row, account_id, true).await {
        STATE_REFETCH.to_string()
    } else {
        STATE_MISSING.to_string()
    }
}

/// Whether a row marked not downloaded has its own file at its path after all.
pub fn file_in_place(row: &Value, media_root: &Path) -> bool {
    if crate::message_utils::is_metadata_only_media_type(row_str(row, "type").unwrap_or(""))
        || row_str(row, "skip_reason").is_some()
    {
        return false;
    }
    let Some(path) = resolve_stored_media_path(row_str(row, "file_path"), media_root) else {
        return false;
    };
    let Ok(metadata) = std::fs::metadata(&path) else {
        return false;
    };
    if !metadata.is_file() || metadata.len() == 0 {
        return false;
    }
    if cut_short_state(Some(&path)) == Some(CUT_TRUNCATED) {
        return false;
    }
    if let Some(expected) = row_str(row, "content_hash") {
        return compute_file_hash(&path).as_deref() == Some(expected);
    }
    if let Some(expected) = row_i64(row, "file_size").filter(|size| *size > 0) {
        return (metadata.len() as f64 - expected as f64).abs() <= expected as f64 * 0.01;
    }
    true
}

// ---------------------------------------------------------------------------
// check-media
// ---------------------------------------------------------------------------

/// The counters of one media check (field names follow the Python report).
#[derive(Debug, Clone, Default)]
pub struct MediaCheckReport {
    pub checked: i64,
    pub present: i64,
    pub broken_links: i64,
    pub missing_files: i64,
    pub restorable: i64,
    pub refetch: i64,
    pub refetch_failed: i64,
    pub restored: i64,
    pub restore_failed: i64,
    pub kept: i64,
    pub placeholders: i64,
    pub not_provable: i64,
    pub recoverable: i64,
    pub recovered: i64,
    pub recover_failed: i64,
    pub media_root_not_visible: i64,
    pub truncated: i64,
    pub suspicious: i64,
    pub dimensions_missing: i64,
    pub dimensions_unreadable: i64,
    pub dimensions_filled: i64,
    pub dimensions_fill_failed: i64,
    // The Rust CLI's --verify counters.
    pub verified: i64,
    pub verify_failed: i64,
    pub verify_unreadable: i64,
}

pub type CheckMediaReport = MediaCheckReport;

impl MediaCheckReport {
    pub fn has_issues(&self) -> bool {
        self.media_root_not_visible > 0
            || self.broken_links > 0
            || self.missing_files > 0
            || self.recoverable > 0
            || self.truncated > 0
            || self.verify_failed > 0
    }

    pub fn repair_failed(&self) -> bool {
        self.restore_failed > 0
            || self.refetch_failed > 0
            || self.recover_failed > 0
            || self.dimensions_fill_failed > 0
            || self.verify_failed > 0
    }
}

fn downloaded(row: &Value) -> bool {
    row_i64(row, "downloaded").unwrap_or(0) != 0
}

async fn check_photo_size(
    database: &Database,
    row: &Value,
    path: Option<&Path>,
    account_id: i64,
    report: &mut MediaCheckReport,
    repair: bool,
) {
    let has_width = row
        .get("width")
        .map(|value| !value.is_null())
        .unwrap_or(false);
    let has_height = row
        .get("height")
        .map(|value| !value.is_null())
        .unwrap_or(false);
    if row_str(row, "type") != Some("photo") || has_width || has_height {
        return;
    }
    let Some((width, height)) = image_header_size(path) else {
        report.dimensions_unreadable += 1;
        return;
    };
    report.dimensions_missing += 1;
    if !repair {
        return;
    }
    let Some(media_id) = row_str(row, "id") else {
        report.dimensions_fill_failed += 1;
        return;
    };
    let changed = database
        .execute(
            "UPDATE media SET width = ?, height = ? WHERE account_id = ? AND id = ? AND type = 'photo' \
             AND width IS NULL AND height IS NULL",
            &[
                Bind::I64(width as i64),
                Bind::I64(height as i64),
                Bind::I64(account_id),
                Bind::text(media_id),
            ],
        )
        .await
        .map(|rows| rows > 0)
        .unwrap_or(false);
    if changed {
        report.dimensions_filled += 1;
    } else {
        report.dimensions_fill_failed += 1;
    }
}

async fn verify_file(
    database: &Database,
    row: &Value,
    path: &Path,
    account_id: i64,
    report: &mut MediaCheckReport,
    repair: bool,
) {
    let mut damaged = false;
    let content_hash = row_str(row, "content_hash");
    let expected_size = row_i64(row, "file_size").filter(|size| *size > 0);
    let metadata = std::fs::metadata(path);
    if let Some(hash) = content_hash {
        match compute_file_hash(path) {
            Some(actual) => {
                if actual != hash {
                    damaged = true;
                }
            }
            None => {
                report.verify_unreadable += 1;
                return;
            }
        }
    }
    if let Some(expected) = expected_size {
        match metadata {
            Ok(metadata) if metadata.len() == expected as u64 => {}
            Ok(_) => damaged = true,
            Err(_) => {
                report.verify_unreadable += 1;
                return;
            }
        }
    }
    if damaged {
        report.verify_failed += 1;
        if repair {
            let Some(media_id) = row_str(row, "id") else {
                return;
            };
            let ok = database
                .execute(
                    "UPDATE media SET downloaded = 0, download_date = NULL, download_attempts = 0, file_path = NULL \
                     WHERE account_id = ? AND id = ?",
                    &[Bind::I64(account_id), Bind::text(media_id)],
                )
                .await
                .is_ok();
            if !ok {
                report.refetch_failed += 1;
            }
        }
    } else {
        report.verified += 1;
    }
}

async fn verification_batches(database: &Database, account_id: i64) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    let mut last_id: Option<String> = None;
    loop {
        let query = if last_id.is_some() {
            "SELECT account_id, id, message_id, chat_id, type, file_path, file_name, file_size, \
             downloaded, content_hash, skip_reason, width, height FROM media \
             WHERE account_id = ? AND (downloaded = 1 OR file_path IS NOT NULL) AND id > ? \
             ORDER BY id LIMIT 500"
        } else {
            "SELECT account_id, id, message_id, chat_id, type, file_path, file_name, file_size, \
             downloaded, content_hash, skip_reason, width, height FROM media \
             WHERE account_id = ? AND (downloaded = 1 OR file_path IS NOT NULL) \
             ORDER BY id LIMIT 500"
        };
        let page = if let Some(last) = &last_id {
            database
                .fetch_all(query, &[Bind::I64(account_id), Bind::text(last.clone())])
                .await?
        } else {
            database.fetch_all(query, &[Bind::I64(account_id)]).await?
        };
        if page.is_empty() {
            break;
        }
        last_id = page
            .last()
            .and_then(|row| row.get("id"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let done = page.len() < 500;
        rows.extend(page);
        if done {
            break;
        }
        if last_id.is_none() {
            break;
        }
    }
    Ok(rows)
}

/// Check every media row of every account, repairing with `repair`.
pub async fn check_media(
    database: &Database,
    media_root: &Path,
    repair: bool,
    verify: bool,
    chat_id: Option<i64>,
) -> Result<MediaCheckReport> {
    let mut report = MediaCheckReport::default();
    let Some(root) = visible_media_root(media_root) else {
        report.media_root_not_visible = 1;
        return Ok(report);
    };
    let account_ids = database.account_ids().await.unwrap_or_else(|_| vec![1]);
    let account_ids = if account_ids.is_empty() {
        vec![1]
    } else {
        account_ids
    };
    for account_id in account_ids {
        let rows = verification_batches(database, account_id).await?;
        for row in rows {
            if let Some(filter) = chat_id {
                if row_i64(&row, "chat_id") != Some(filter) {
                    continue;
                }
            }
            if !downloaded(&row) {
                if file_in_place(&row, media_root) {
                    report.recoverable += 1;
                    if repair {
                        if let Some(media_id) = row_str(&row, "id") {
                            let changed = database
                                .execute(
                                    "UPDATE media SET downloaded = 1 WHERE account_id = ? AND id = ? AND downloaded = 0",
                                    &[Bind::I64(account_id), Bind::text(media_id)],
                                )
                                .await
                                .map(|rows| rows > 0)
                                .unwrap_or(false);
                            if changed {
                                report.recovered += 1;
                            } else {
                                report.recover_failed += 1;
                            }
                        }
                    }
                }
                continue;
            }
            report.checked += 1;
            let inspection = inspect_media_row_with_db(database, &row, media_root).await;
            match inspection.state.as_str() {
                STATE_PRESENT => {
                    let path = inspection.path.as_deref();
                    match cut_short_state(path) {
                        Some(CUT_SUSPICIOUS) => report.suspicious += 1,
                        Some(CUT_TRUNCATED) => {
                            report.truncated += 1;
                            if repair {
                                if mark_for_refetch(database, &row, account_id, true).await {
                                    report.refetch += 1;
                                } else {
                                    report.refetch_failed += 1;
                                }
                            }
                        }
                        _ => report.present += 1,
                    }
                    if let Some(path) = path {
                        check_photo_size(
                            database,
                            &row,
                            Some(path),
                            account_id,
                            &mut report,
                            repair,
                        )
                        .await;
                        if verify {
                            verify_file(database, &row, path, account_id, &mut report, repair)
                                .await;
                        }
                    }
                }
                STATE_KEPT => report.kept += 1,
                STATE_PLACEHOLDER => report.placeholders += 1,
                STATE_RESTORABLE => {
                    if inspection.broken_link {
                        report.broken_links += 1;
                    } else {
                        report.missing_files += 1;
                    }
                    report.restorable += 1;
                    if repair {
                        if restore_from_copy(&inspection, media_root) {
                            report.restored += 1;
                        } else {
                            report.restore_failed += 1;
                        }
                    }
                }
                _ => {
                    if inspection.broken_link {
                        report.broken_links += 1;
                    } else {
                        report.missing_files += 1;
                    }
                    if !missing_under_root(inspection.path.as_deref(), &root) {
                        report.not_provable += 1;
                        continue;
                    }
                    if !repair {
                        report.refetch += 1;
                        continue;
                    }
                    if mark_for_refetch(database, &row, account_id, true).await {
                        report.refetch += 1;
                    } else {
                        report.refetch_failed += 1;
                    }
                }
            }
        }
    }
    Ok(report)
}

/// The report as plain lines for a terminal.
pub fn format_media_check(report: &MediaCheckReport, repair: bool) -> Vec<String> {
    if report.media_root_not_visible > 0 {
        return vec![
            "Media check: the media folder is not visible here (missing, unreadable or empty).".to_string(),
            "  Nothing was checked or changed. Mount the media volume, or set MEDIA_PATH, and run it again."
                .to_string(),
        ];
    }
    let head = if repair {
        "Media check and repair:"
    } else {
        "Media check (dry run, nothing changed; run with --repair to fix):"
    };
    let mut lines = vec![
        head.to_string(),
        format!("  Rows checked:              {}", report.checked),
        format!("  Files in place:            {}", report.present),
        format!(
            "  Broken links:              {}  (a link into _shared whose file is gone)",
            report.broken_links
        ),
        format!(
            "  Missing files:             {}  (nothing at the row's path)",
            report.missing_files
        ),
    ];
    if repair {
        lines.push(format!("  Restored from a copy:      {}", report.restored));
        lines.push(format!(
            "  Marked to download again:  {}  (the next backup fetches them from Telegram)",
            report.refetch
        ));
        if report.restore_failed > 0 {
            lines.push(format!(
                "  Could not restore:         {}  (see the log)",
                report.restore_failed
            ));
        }
        if report.refetch_failed > 0 {
            lines.push(format!(
                "  Could not mark:            {}  (see the log)",
                report.refetch_failed
            ));
        }
    } else {
        lines.push(format!(
            "  Copy found on disk:        {}  (--repair puts it back)",
            report.restorable
        ));
        lines.push(format!(
            "  No copy on disk:           {}  (--repair marks them to download again)",
            report.refetch
        ));
    }
    if report.truncated > 0 {
        lines.push(format!(
            "  Cut short:                 {}  (a video or audio file whose download stopped early; --repair marks them to download again)",
            report.truncated
        ));
    }
    if report.suspicious > 0 {
        lines.push(format!(
            "  Possibly damaged:          {}  (no index, but the size does not match a download that stopped early; not marked)",
            report.suspicious
        ));
    }
    if report.not_provable > 0 {
        lines.push(format!(
            "  Not marked:                {}  (the row's folder is not under the media folder here, so the file is not provably gone)",
            report.not_provable
        ));
    }
    if report.recoverable > 0 {
        if repair {
            lines.push(format!(
                "  Marked downloaded again:   {}  (marked not downloaded earlier, and the file is at its path)",
                report.recovered
            ));
            if report.recover_failed > 0 {
                lines.push(format!(
                    "  Could not mark downloaded: {}  (see the log)",
                    report.recover_failed
                ));
            }
        } else {
            lines.push(format!(
                "  File back at its path:     {}  (marked not downloaded earlier; --repair marks them downloaded again)",
                report.recoverable
            ));
        }
    }
    if report.dimensions_missing > 0 {
        if repair {
            lines.push(format!(
                "  Photo sizes filled:        {}  (read from the file header)",
                report.dimensions_filled
            ));
            if report.dimensions_fill_failed > 0 {
                lines.push(format!(
                    "  Could not store a size:    {}  (see the log)",
                    report.dimensions_fill_failed
                ));
            }
        } else {
            lines.push(format!(
                "  Photos without size:       {}  (--repair reads it from the file header)",
                report.dimensions_missing
            ));
        }
    }
    if report.dimensions_unreadable > 0 {
        lines.push(format!(
            "  Size not readable:         {}  (left as it is)",
            report.dimensions_unreadable
        ));
    }
    if report.kept > 0 {
        lines.push(format!(
            "  Left alone:                {}  (an entry this process cannot read)",
            report.kept
        ));
    }
    if report.placeholders > 0 {
        lines.push(format!(
            "  Placeholders:              {}  (locations, contacts and polls have no file; an old .bin path on them is left as it is)",
            report.placeholders
        ));
    }
    if report.verified > 0 || report.verify_failed > 0 || report.verify_unreadable > 0 {
        lines.push(format!(
            "  Hash/size verified:        {}  (unreadable: {})",
            report.verified, report.verify_unreadable
        ));
        if report.verify_failed > 0 {
            if repair {
                lines.push(format!(
                    "  Verified damaged, marked:  {}  (--repair marks them to download again)",
                    report.verify_failed
                ));
            } else {
                lines.push(format!(
                    "  Verified damaged:          {}  (--repair marks them to download again)",
                    report.verify_failed
                ));
            }
        }
    }
    lines
}

/// The `check-media` command.
pub async fn run_check_media(
    cfg: Config,
    repair: bool,
    verify: bool,
    dry_run: bool,
    chat_id: Option<i64>,
) -> Result<()> {
    let effective_repair = repair && !dry_run;
    let database = Database::connect().await?;
    database.init_schema().await?;
    let report = check_media(
        &database,
        &cfg.media_path,
        effective_repair,
        verify,
        chat_id,
    )
    .await
    .map_err(|error| Error::Other(anyhow::anyhow!("media check failed: {error}")))?;
    for line in format_media_check(&report, effective_repair) {
        println!("{line}");
    }
    database.close().await;
    if report.media_root_not_visible > 0
        || (effective_repair && report.repair_failed())
        || (!effective_repair && report.has_issues())
    {
        // Python exits 1 without an error line on stderr.
        std::process::exit(1);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// #175: repair the old `.part`-suffix file names
// ---------------------------------------------------------------------------

const REPAIR_MARKER: &str = ".repaired-175-v2";

fn is_corrupt_basename(basename: &str, clean_name: &str) -> bool {
    if basename == clean_name {
        return false;
    }
    let Some(tail) = basename.strip_prefix(&format!("{clean_name}.")) else {
        return false;
    };
    // `.pid.task` where task has at least four digits.
    let mut parts = tail.split('.');
    let Some(_pid) = parts.next() else {
        return false;
    };
    let Some(task) = parts.next() else {
        return false;
    };
    if parts.next().is_some() {
        return false;
    }
    !task.is_empty()
        && task.bytes().all(|byte| byte.is_ascii_digit())
        && task.len() >= 4
        && _pid.bytes().all(|byte| byte.is_ascii_digit())
        && !_pid.is_empty()
}

fn repair_direct_file(corrupt_path: &Path, clean_path: &Path) -> std::io::Result<bool> {
    if lexists(clean_path) {
        if !lexists(corrupt_path) {
            return Ok(true);
        }
        if clean_path.is_file()
            && corrupt_path.is_file()
            && compute_file_hash(clean_path) == compute_file_hash(corrupt_path)
        {
            return Ok(true);
        }
        return Ok(false);
    }
    if !lexists(corrupt_path) {
        return Ok(false);
    }
    std::fs::rename(corrupt_path, clean_path)?;
    Ok(true)
}

fn swap_symlink(link_path: &Path, target: &Path) -> std::io::Result<()> {
    let token = rand::random::<u64>();
    let temporary = link_path.with_file_name(format!(
        "{}.{}.{}.relink",
        link_path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("link"),
        std::process::id(),
        token
    ));
    if lexists(&temporary) {
        let _ = std::fs::remove_file(&temporary);
    }
    create_symlink(target, &temporary)?;
    match std::fs::rename(&temporary, link_path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&temporary);
            Err(error)
        }
    }
}

fn repair_symlink_blob(link_path: &Path, shared_dir: &Path) -> std::io::Result<bool> {
    let link_dir = link_path
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no parent"))?;
    let clean_name = link_path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no file name"))?;
    let target = std::fs::read_link(link_path)?;
    let blob_path = normalize_lexical(&link_dir.join(target));
    let blob_dir = blob_path
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no blob parent"))?;
    let blob_name = blob_path
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no blob name"))?;
    let Some(shared_root) = realpath_lenient(shared_dir) else {
        return Ok(false);
    };
    let Some(real_blob_dir) = realpath_lenient(blob_dir) else {
        return Ok(false);
    };
    if !path_starts_with(&real_blob_dir, &shared_root) {
        return Ok(false);
    }
    if !is_corrupt_basename(blob_name, clean_name) {
        return Ok(false);
    }
    let clean_blob = blob_dir.join(clean_name);
    if lexists(&clean_blob) {
        if clean_blob.is_file()
            && blob_path.is_file()
            && compute_file_hash(&clean_blob) != compute_file_hash(&blob_path)
        {
            return Ok(false);
        }
    } else if blob_path.is_file() {
        std::fs::rename(&blob_path, &clean_blob)?;
    } else {
        return Ok(false);
    }
    let new_rel = relative_path(link_dir, &clean_blob);
    // The link is replaced atomically: it is never absent, even mid-swap.
    swap_symlink(link_path, &new_rel)?;
    Ok(true)
}

fn iter_chat_dirs(media_path: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    for entry in std::fs::read_dir(media_path)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if entry.file_name() == std::ffi::OsStr::new(SHARED_DIR_NAME) {
            continue;
        }
        if file_type.is_dir() && !file_type.is_symlink() {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

fn sweep_orphan_links(media_path: &Path, shared_dir: &Path) -> (usize, usize) {
    let mut repaired = 0;
    let mut deferred = 0;
    let chat_dirs = match iter_chat_dirs(media_path) {
        Ok(dirs) => dirs,
        Err(_) => return (0, 1),
    };
    for chat_dir in chat_dirs {
        let entries = match std::fs::read_dir(&chat_dir) {
            Ok(entries) => entries,
            Err(_) => {
                deferred += 1;
                continue;
            }
        };
        for entry in entries.flatten() {
            let is_symlink = entry
                .file_type()
                .map(|kind| kind.is_symlink())
                .unwrap_or(false);
            if !is_symlink {
                continue;
            }
            match repair_symlink_blob(&entry.path(), shared_dir) {
                Ok(true) => repaired += 1,
                Ok(false) => {}
                Err(_) => deferred += 1,
            }
        }
    }
    (repaired, deferred)
}

/// Repair files whose names carry the pre-7.11.3 `.pid.task` tail.
pub async fn repair_media_extensions(media_path: &Path, database: &Database) -> usize {
    if !media_path.is_dir() {
        return 0;
    }
    let shared_dir = media_path.join(SHARED_DIR_NAME);
    let marker = shared_dir.join(REPAIR_MARKER);
    if marker.exists() {
        return 0;
    }
    let mut repaired = 0usize;
    let mut deferred = 0usize;
    let mut last_key: Option<(i64, String)> = None;
    loop {
        let (query, binds) = if let Some((last_account, last_id)) = &last_key {
            (
                "SELECT account_id, id, file_path, file_name FROM media \
                 WHERE (downloaded = 1 OR file_path IS NOT NULL) AND (account_id > ? OR (account_id = ? AND id > ?)) \
                 ORDER BY account_id, id LIMIT 500",
                vec![
                    Bind::I64(*last_account),
                    Bind::I64(*last_account),
                    Bind::text(last_id.clone()),
                ],
            )
        } else {
            (
                "SELECT account_id, id, file_path, file_name FROM media \
                 WHERE (downloaded = 1 OR file_path IS NOT NULL) ORDER BY account_id, id LIMIT 500",
                Vec::new(),
            )
        };
        let page = match database.fetch_all(query, &binds).await {
            Ok(page) => page,
            Err(_) => {
                deferred += 1;
                break;
            }
        };
        if page.is_empty() {
            break;
        }
        let page_len = page.len();
        for record in &page {
            let Some(file_path) = row_str(record, "file_path") else {
                continue;
            };
            let Some(clean_name) = row_str(record, "file_name") else {
                continue;
            };
            let Some(media_id) = row_str(record, "id") else {
                continue;
            };
            let Some(account_id) = row_i64(record, "account_id") else {
                continue;
            };
            let Some(path) = resolve_stored_media_path(Some(file_path), media_path) else {
                continue;
            };
            if std::fs::symlink_metadata(&path)
                .map(|meta| meta.file_type().is_symlink())
                .unwrap_or(false)
            {
                if path.file_name().and_then(|value| value.to_str()) != Some(clean_name) {
                    continue;
                }
                match repair_symlink_blob(&path, &shared_dir) {
                    Ok(true) => repaired += 1,
                    Ok(false) => {}
                    Err(_) => deferred += 1,
                }
                continue;
            }
            let Some(base) = path.file_name().and_then(|value| value.to_str()) else {
                continue;
            };
            if !is_corrupt_basename(base, clean_name) {
                continue;
            }
            let Some(parent) = path.parent() else {
                continue;
            };
            let clean_path = parent.join(clean_name);
            match repair_direct_file(&path, &clean_path) {
                Ok(true) => {
                    let updated = database
                        .execute(
                            "UPDATE media SET file_path = ? WHERE account_id = ? AND id = ?",
                            &[
                                Bind::text(clean_path.to_string_lossy().to_string()),
                                Bind::I64(account_id),
                                Bind::text(media_id),
                            ],
                        )
                        .await
                        .is_ok();
                    if updated {
                        repaired += 1;
                    } else {
                        deferred += 1;
                    }
                }
                Ok(false) => {}
                Err(_) => deferred += 1,
            }
        }
        if let Some(last) = page.last() {
            last_key = Some((
                row_i64(last, "account_id").unwrap_or(0),
                row_str(last, "id").unwrap_or("").to_string(),
            ));
        }
        if page_len < 500 {
            break;
        }
    }
    let (sweep_repaired, sweep_deferred) = sweep_orphan_links(media_path, &shared_dir);
    repaired += sweep_repaired;
    deferred += sweep_deferred;
    if repaired > 0 || deferred > 0 {
        tracing::warn!(
            "Media extension repair (#175): {} repaired, {} deferred for retry",
            repaired,
            deferred
        );
    }
    if deferred == 0 {
        if let Some(parent) = marker.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&marker, "media extension repair (#175) complete\n");
    }
    repaired
}

// ---------------------------------------------------------------------------
// Flat -> sharded `_shared` migration
// ---------------------------------------------------------------------------

const SHARD_MARKER: &str = ".sharded";

fn names_flat_entry(target: &Path, file_name: &str) -> bool {
    let target_lossy = target.to_string_lossy();
    if target_lossy.ends_with(&format!("{SHARED_DIR_NAME}/{file_name}")) {
        return true;
    }
    target
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|value| value.to_str())
        == Some(SHARED_DIR_NAME)
        && target.file_name().and_then(|value| value.to_str()) == Some(file_name)
}

fn relink_chat_symlinks(
    chat_dirs: &[PathBuf],
    file_name: &str,
    new_target: &Path,
    extra_links: &[PathBuf],
    unwind_path: Option<&Path>,
) -> std::io::Result<()> {
    let mut repointed: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut links: Vec<PathBuf> = chat_dirs.iter().map(|dir| dir.join(file_name)).collect();
    links.extend(extra_links.iter().cloned());
    let result = (|| -> std::io::Result<()> {
        for link_path in unique_paths(links) {
            if !std::fs::symlink_metadata(&link_path)
                .map(|meta| meta.file_type().is_symlink())
                .unwrap_or(false)
            {
                continue;
            }
            let Ok(target) = std::fs::read_link(&link_path) else {
                continue;
            };
            if names_flat_entry(&target, file_name) {
                let Some(parent) = link_path.parent() else {
                    continue;
                };
                let relative = relative_path(parent, new_target);
                swap_symlink(&link_path, &relative)?;
                repointed.push((link_path, target));
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        let mut rolled_back = true;
        for (link_path, original) in &repointed {
            if swap_symlink(link_path, original).is_err() {
                rolled_back = false;
            }
        }
        if rolled_back {
            if let Some(path) = unwind_path {
                let _ = std::fs::remove_file(path);
            }
        }
        return Err(error);
    }
    Ok(())
}

fn create_bucket_entry(
    shared_dir: &Path,
    src_path: &Path,
    dest_path: &Path,
    is_symlink: bool,
) -> std::io::Result<()> {
    if is_symlink {
        let target = std::fs::read_link(src_path)?;
        let target = if target.is_absolute() {
            target
        } else {
            let dest_dir = dest_path.parent().unwrap_or(shared_dir);
            relative_path(dest_dir, &shared_dir.join(target))
        };
        return create_symlink(&target, dest_path);
    }
    if std::fs::hard_link(src_path, dest_path).is_ok() {
        return Ok(());
    }
    let token = rand::random::<u64>();
    let temporary = dest_path.with_file_name(format!(
        "{}.{}.{}.part",
        dest_path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("file"),
        std::process::id(),
        token
    ));
    let result = (|| -> std::io::Result<()> {
        std::fs::copy(src_path, &temporary)?;
        std::fs::rename(&temporary, dest_path)
    })();
    if lexists(&temporary) {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn index_renamed_flat_links(chat_dirs: &[PathBuf]) -> HashMap<String, Vec<PathBuf>> {
    let mut index: HashMap<String, Vec<PathBuf>> = HashMap::new();
    for chat_dir in chat_dirs {
        let Ok(entries) = std::fs::read_dir(chat_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let is_link = entry
                .file_type()
                .map(|kind| kind.is_symlink())
                .unwrap_or(false);
            if !is_link {
                continue;
            }
            let Ok(target) = std::fs::read_link(entry.path()) else {
                continue;
            };
            let Some(name) = target.file_name().and_then(|value| value.to_str()) else {
                continue;
            };
            if Some(name) == entry.file_name().to_str() {
                continue;
            }
            if target
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|value| value.to_str())
                == Some(SHARED_DIR_NAME)
            {
                index
                    .entry(name.to_string())
                    .or_default()
                    .push(entry.path());
            }
        }
    }
    index
}

/// Move flat `_shared` files into hash-prefix buckets. Returns files moved.
pub fn migrate_shared_media(media_path: &Path) -> usize {
    let shared_dir = media_path.join(SHARED_DIR_NAME);
    if !shared_dir.is_dir() {
        return 0;
    }
    let marker = shared_dir.join(SHARD_MARKER);
    if marker.exists() {
        return 0;
    }
    let shared_root = match realpath_lenient(&shared_dir) {
        Some(path) => path,
        None => return 0,
    };
    let mut flat_files: Vec<(PathBuf, String, bool)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&shared_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name.ends_with(".part") {
                continue;
            }
            let file_type = match entry.file_type() {
                Ok(kind) => kind,
                Err(_) => continue,
            };
            if file_type.is_symlink() {
                let Ok(target) = std::fs::read_link(entry.path()) else {
                    continue;
                };
                let target = if target.is_absolute() {
                    target
                } else {
                    shared_dir.join(target)
                };
                if std::fs::symlink_metadata(&target).is_ok() {
                    let Some(real) = realpath_lenient(&target) else {
                        continue;
                    };
                    if !path_starts_with(&real, &shared_root) {
                        // Never move a link whose bytes live outside the store.
                        continue;
                    }
                }
            }
            if file_type.is_file() || file_type.is_symlink() {
                flat_files.push((entry.path(), name, file_type.is_symlink()));
            }
        }
    }
    if flat_files.is_empty() {
        let _ = std::fs::write(&marker, "sharding migration complete\n");
        return 0;
    }
    let chat_dirs: Vec<PathBuf> = std::fs::read_dir(media_path)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| {
                    entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false)
                        && !entry.file_name().to_string_lossy().starts_with('_')
                })
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default();
    for chat_dir in &chat_dirs {
        if let Ok(entries) = std::fs::read_dir(chat_dir) {
            for stale in entries.flatten() {
                if stale.file_name().to_string_lossy().ends_with(".relink") {
                    let _ = std::fs::remove_file(stale.path());
                }
            }
        }
    }
    let renamed_links = index_renamed_flat_links(&chat_dirs);
    let mut migrated = 0usize;
    let mut deferred = 0usize;
    tracing::info!(
        "Migrating {} files from flat _shared/ to sharded layout...",
        flat_files.len()
    );
    for (src_path, name, is_symlink) in flat_files {
        let outcome = (|| -> std::io::Result<Option<bool>> {
            let content_hash = compute_file_hash(&src_path)
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "unreadable"))?;
            let dest_dir = shared_dir.join(&content_hash[..2]);
            std::fs::create_dir_all(&dest_dir)?;
            let dest_path = dest_dir.join(&name);
            let extra = renamed_links.get(&name).cloned().unwrap_or_default();
            if lexists(&dest_path) {
                if dest_path.is_file()
                    && compute_file_hash(&dest_path).as_deref() == Some(content_hash.as_str())
                {
                    relink_chat_symlinks(&chat_dirs, &name, &dest_path, &extra, None)?;
                    std::fs::remove_file(&src_path)?;
                    return Ok(None);
                }
                return Err(std::io::Error::new(
                    std::io::ErrorKind::AlreadyExists,
                    "different file",
                ));
            }
            create_bucket_entry(&shared_dir, &src_path, &dest_path, is_symlink)?;
            relink_chat_symlinks(&chat_dirs, &name, &dest_path, &extra, Some(&dest_path))?;
            std::fs::remove_file(&src_path)?;
            Ok(Some(true))
        })();
        match outcome {
            Ok(Some(_)) => migrated += 1,
            Ok(None) => {}
            Err(_) => deferred += 1,
        }
    }
    if deferred > 0 {
        tracing::warn!(
            "Sharding migration deferred {} entries; will retry on next start",
            deferred
        );
    } else {
        let _ = std::fs::write(&marker, "sharding migration complete\n");
    }
    tracing::info!(
        "Migration complete: {} files moved to sharded layout",
        migrated
    );
    migrated
}

// ---------------------------------------------------------------------------
// Thumbnails
// ---------------------------------------------------------------------------

fn is_image_name(filename: &str) -> bool {
    matches!(
        Path::new(filename)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref(),
        Some("jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "tiff")
    )
}

fn is_video_name(filename: &str) -> bool {
    matches!(
        Path::new(filename)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref(),
        Some("mp4" | "mkv" | "avi" | "mov" | "webm" | "m4v" | "3gp")
    )
}

/// Priority: `THUMBNAIL_CACHE_DIR` > `<media>/.thumbs` when writable > `/tmp`.
pub fn resolve_cache_dir(media_root: Option<&Path>) -> PathBuf {
    if let Some(dir) = util::env_opt("THUMBNAIL_CACHE_DIR") {
        let path = PathBuf::from(dir);
        let _ = std::fs::create_dir_all(&path);
        return path;
    }
    if let Some(root) = media_root {
        let candidate = root.join(".thumbs");
        if std::fs::create_dir_all(&candidate).is_ok() {
            let probe = candidate.join(".write_test");
            if std::fs::write(&probe, b"").is_ok() {
                let _ = std::fs::remove_file(&probe);
                return candidate;
            }
        }
    }
    let fallback = PathBuf::from("/tmp/telegram-archive-thumbs");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

fn thumb_filename(filename: &str) -> String {
    let name = Path::new(filename)
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    if name.len() + 5 > 255 {
        format!("{}.webp", util::sha256_hex(name.as_bytes()))
    } else {
        format!("{name}.webp")
    }
}

fn next_temp_path(dest: &Path) -> PathBuf {
    let token = rand::random::<u64>();
    let name = dest
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("thumb");
    dest.with_file_name(format!(".{name}.{}.{}.tmp", std::process::id(), token))
}

pub(crate) fn save_webp_atomic(image: &image::DynamicImage, dest: &Path) -> bool {
    use image::ImageEncoder;
    let Some(parent) = dest.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let temporary = next_temp_path(dest);
    let result = (|| -> std::result::Result<(), Box<dyn std::error::Error>> {
        let file = std::fs::File::create(&temporary)?;
        let writer = std::io::BufWriter::new(file);
        let rgba = image.to_rgba8();
        image::codecs::webp::WebPEncoder::new_lossless(writer).write_image(
            rgba.as_raw(),
            rgba.width(),
            rgba.height(),
            image::ExtendedColorType::Rgba8,
        )?;
        std::fs::rename(&temporary, dest)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
        return false;
    }
    true
}

fn generate_image_thumbnail_sync(source: &Path, dest: &Path, size: u32) -> bool {
    let Ok(metadata) = std::fs::metadata(source) else {
        return false;
    };
    if metadata.len() > MAX_THUMB_SOURCE_BYTES {
        tracing::warn!("Source too large for thumbnail ({} bytes)", metadata.len());
        return false;
    }
    let reader = match image::ImageReader::open(source) {
        Ok(reader) => reader,
        Err(_) => return false,
    };
    let reader = match reader.with_guessed_format() {
        Ok(reader) => reader,
        Err(_) => return false,
    };
    let reader = match reader.decode() {
        Ok(image) => image,
        Err(_) => {
            tracing::warn!("Thumbnail generation failed: decode error");
            return false;
        }
    };
    let mut image = reader;
    if u64::from(image.width()) * u64::from(image.height()) > MAX_THUMB_SOURCE_PIXELS {
        tracing::warn!(
            "Source too large for thumbnail ({} pixels)",
            u64::from(image.width()) * u64::from(image.height())
        );
        return false;
    }
    image = image.thumbnail(size, size);
    save_webp_atomic(&image, dest)
}

async fn generate_video_thumbnail(source: &Path, dest: &Path, size: u32) -> bool {
    let Some(parent) = dest.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let token = rand::random::<u64>();
    let still = dest.with_file_name(format!(".still-{}-{token}.jpg", std::process::id()));
    let mut produced = false;
    for seek in ["00:00:01", "00:00:00"] {
        let mut command = tokio::process::Command::new("ffmpeg");
        command
            .arg("-y")
            // One frame needs no thread farm. Keep decode, filters and encode
            // single-threaded so a burst of thumbnails cannot take every core.
            .arg("-filter_threads")
            .arg("1")
            .arg("-threads")
            .arg("1")
            .arg("-max_pixels")
            .arg((MAX_THUMB_SOURCE_PIXELS).to_string())
            .arg("-ss")
            .arg(seek)
            .arg("-i")
            .arg(source)
            .arg("-threads")
            .arg("1")
            .arg("-frames:v")
            .arg("1")
            .arg("-vf")
            .arg(format!(
                "scale={size}:{size}:force_original_aspect_ratio=decrease"
            ))
            .arg(&still)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(15), command.output()).await;
        if let Ok(Ok(output)) = result {
            if output.status.success()
                && std::fs::metadata(&still)
                    .map(|meta| meta.len() > 0)
                    .unwrap_or(false)
            {
                produced = true;
                break;
            }
        }
    }
    if !produced {
        let _ = std::fs::remove_file(&still);
        return false;
    }
    let generated = tokio::task::spawn_blocking({
        let still = still.clone();
        let dest = dest.to_path_buf();
        move || generate_image_thumbnail_sync(&still, &dest, size)
    })
    .await
    .unwrap_or(false);
    let _ = std::fs::remove_file(&still);
    generated
}

// Video frame extraction is the expensive part of a thumbnail request. A
// burst of scrolls can ask for many at once; without a gate they all spawn
// ffmpeg together and starve the rest of the archive. Two is enough to keep
// the pipeline full on a small NAS while leaving CPU for downloads and the UI.
const THUMB_GENERATION_CONCURRENCY: i64 = 2;
const THUMB_GENERATION_CONCURRENCY_MAX: i64 = 4;

fn thumbnail_generation_limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        util::env_int(
            "THUMBNAIL_GENERATION_CONCURRENCY",
            THUMB_GENERATION_CONCURRENCY,
        )
        .clamp(1, THUMB_GENERATION_CONCURRENCY_MAX) as usize
    })
}

fn thumbnail_generation_gate() -> &'static Semaphore {
    static GATE: OnceLock<Semaphore> = OnceLock::new();
    GATE.get_or_init(|| {
        let limit = thumbnail_generation_limit();
        tracing::info!(limit, "Thumbnail generation concurrency limit");
        Semaphore::new(limit)
    })
}

/// One cache key's in-flight generation. Followers subscribe before the
/// leader publishes, so a completion (success or failure) wakes all of them.
struct ThumbInflight {
    result: watch::Sender<Option<bool>>,
}

impl ThumbInflight {
    fn complete(&self, generated: bool) {
        // `send_replace` keeps the value even when every follower has already
        // given up, so later waiters cannot block on a finished entry.
        self.result.send_replace(Some(generated));
    }

    async fn wait(&self) -> bool {
        let mut receiver = self.result.subscribe();
        loop {
            if let Some(generated) = *receiver.borrow() {
                return generated;
            }
            if receiver.changed().await.is_err() {
                // The leader vanished without publishing (cancel/panic).
                return false;
            }
        }
    }
}

fn thumbnail_inflight() -> &'static Mutex<HashMap<PathBuf, Arc<ThumbInflight>>> {
    static INFLIGHT: OnceLock<Mutex<HashMap<PathBuf, Arc<ThumbInflight>>>> = OnceLock::new();
    INFLIGHT.get_or_init(|| Mutex::new(HashMap::new()))
}

fn join_or_lead_inflight(dest: &Path) -> (Arc<ThumbInflight>, bool) {
    let mut inflight = thumbnail_inflight()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if let Some(entry) = inflight.get(dest).cloned() {
        return (entry, false);
    }
    let (result, _receiver) = watch::channel(None);
    let entry = Arc::new(ThumbInflight { result });
    inflight.insert(dest.to_path_buf(), entry.clone());
    (entry, true)
}

/// Removes the leader's map entry however the leader exits, and publishes a
/// failure if it was cancelled before it could do so. Followers then stop
/// waiting instead of hanging on a key whose leader is gone.
struct ThumbLeaderGuard {
    dest: PathBuf,
    entry: Arc<ThumbInflight>,
}

impl Drop for ThumbLeaderGuard {
    fn drop(&mut self) {
        let unpublished = self.entry.result.borrow().is_none();
        if unpublished {
            self.entry.complete(false);
        }
        if let Ok(mut inflight) = thumbnail_inflight().lock() {
            if inflight
                .get(&self.dest)
                .is_some_and(|entry| Arc::ptr_eq(entry, &self.entry))
            {
                inflight.remove(&self.dest);
            }
        }
    }
}

fn thumbnail_present(dest: &Path) -> bool {
    std::fs::metadata(dest)
        .map(|metadata| metadata.is_file())
        .unwrap_or(false)
}

/// Generate one thumbnail under both the per-key in-flight merge and the
/// global gate. Cache hits return before touching either.
async fn generate_thumbnail_coalesced<F, Fut>(
    dest: &Path,
    is_video: bool,
    gate: &Semaphore,
    generate: F,
) -> bool
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    if thumbnail_present(dest) {
        return true;
    }
    let (entry, leader) = join_or_lead_inflight(dest);
    if !leader {
        let waiting = Instant::now();
        let generated = entry.wait().await;
        tracing::debug!(
            is_video,
            waited_ms = waiting.elapsed().as_millis() as u64,
            generated,
            "Thumbnail request completed by the in-flight generation"
        );
        return generated;
    }
    let _guard = ThumbLeaderGuard {
        dest: dest.to_path_buf(),
        entry: entry.clone(),
    };
    // A previous leader may have finished between our cache probe and the
    // registration above.
    if thumbnail_present(dest) {
        entry.complete(true);
        return true;
    }
    let queued = Instant::now();
    let Ok(_permit) = gate.acquire().await else {
        entry.complete(false);
        return false;
    };
    // Someone else may have filled the cache while this request waited for a
    // permit; do not run ffmpeg a second time.
    if thumbnail_present(dest) {
        entry.complete(true);
        return true;
    }
    tracing::debug!(
        is_video,
        queued_ms = queued.elapsed().as_millis() as u64,
        "Thumbnail generation started"
    );
    let started = Instant::now();
    let generated = generate().await;
    tracing::debug!(
        is_video,
        elapsed_ms = started.elapsed().as_millis() as u64,
        generated,
        "Thumbnail generation finished"
    );
    if !generated {
        tracing::warn!(
            is_video,
            "Thumbnail generation failed or timed out; requesters will get 404"
        );
    }
    entry.complete(generated);
    generated
}

fn thumb_path(cache_dir: &Path, size: u32, folder: &str, filename: &str) -> Option<PathBuf> {
    let folder_path = Path::new(folder);
    if folder_path.is_absolute()
        || folder_path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return None;
    }
    Some(
        cache_dir
            .join(size.to_string())
            .join(folder_path)
            .join(thumb_filename(filename)),
    )
}

/// Return `(thumb_path, resolved_folder)` for a generated or cached thumbnail.
pub async fn ensure_thumbnail(
    media_root: &Path,
    size: u32,
    folder: &str,
    filename: &str,
    cache_dir: Option<&Path>,
    generate: bool,
) -> Option<(PathBuf, String)> {
    ensure_thumbnail_with_gate(
        media_root,
        size,
        folder,
        filename,
        cache_dir,
        generate,
        thumbnail_generation_gate(),
    )
    .await
}

async fn ensure_thumbnail_with_gate(
    media_root: &Path,
    size: u32,
    folder: &str,
    filename: &str,
    cache_dir: Option<&Path>,
    generate: bool,
    gate: &Semaphore,
) -> Option<(PathBuf, String)> {
    if !ALLOWED_THUMB_SIZES.contains(&size) {
        return None;
    }
    let is_image = is_image_name(filename);
    let is_video = is_video_name(filename);
    if !is_image && !is_video {
        return None;
    }
    if Path::new(filename).components().count() != 1 {
        return None;
    }
    let root = std::fs::canonicalize(media_root).ok()?;
    let requested = media_root.join(folder).join(filename);
    let mut resolved_folder = folder.to_string();
    let source = match std::fs::canonicalize(&requested) {
        Ok(source) if path_starts_with(&source, &root) && source.is_file() => source,
        _ => {
            let mut found = None;
            for alternate in legacy_folder_alternates(folder) {
                let candidate = media_root.join(&alternate).join(filename);
                if let Ok(source) = std::fs::canonicalize(&candidate) {
                    if path_starts_with(&source, &root) && source.is_file() {
                        resolved_folder = alternate;
                        found = Some(source);
                        break;
                    }
                }
            }
            found?
        }
    };
    let thumbs_root = cache_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(|| media_root.join(".thumbs"));
    let thumbs_root_real = realpath_lenient(&thumbs_root)?;
    let dest = thumb_path(&thumbs_root_real, size, folder, filename)?;
    let dest_parent = dest.parent()?;
    let real_parent = realpath_lenient(dest_parent).unwrap_or_else(|| dest_parent.to_path_buf());
    if !path_starts_with(&real_parent, &thumbs_root_real) {
        return None;
    }
    if thumbnail_present(&dest) {
        tracing::debug!(is_video, "Thumbnail cache hit");
        return Some((dest, resolved_folder));
    }
    if !generate {
        return None;
    }
    let generated = generate_thumbnail_coalesced(&dest, is_video, gate, || {
        let source = source.clone();
        let dest = dest.clone();
        async move {
            if is_video {
                generate_video_thumbnail(&source, &dest, size).await
            } else {
                tokio::task::spawn_blocking(move || {
                    generate_image_thumbnail_sync(&source, &dest, size)
                })
                .await
                .unwrap_or(false)
            }
        }
    })
    .await;
    if !generated {
        return None;
    }
    Some((dest, resolved_folder))
}

// ---------------------------------------------------------------------------
// Avatars / map previews / custom emoji paths
// ---------------------------------------------------------------------------

/// `<media>/avatars/users` or `<media>/avatars/chats`.
pub fn avatar_dir(media_root: &Path, is_user: bool) -> PathBuf {
    media_root
        .join("avatars")
        .join(if is_user { "users" } else { "chats" })
}

/// `(current path or None, legacy <chat_id>.jpg path)`.
pub fn avatar_paths(
    media_root: &Path,
    chat_id: i64,
    is_user: bool,
    photo_id: Option<i64>,
) -> (Option<PathBuf>, PathBuf) {
    let dir = avatar_dir(media_root, is_user);
    let legacy = dir.join(format!("{chat_id}.jpg"));
    let current = photo_id.and_then(|id| {
        if id > 0 {
            Some(dir.join(format!("{chat_id}_{id}.jpg")))
        } else {
            None
        }
    });
    (current, legacy)
}

/// The photo id of an avatar-bearing entity JSON, or `None` for no avatar.
pub fn avatar_photo_id(entity: Option<&Value>) -> Option<i64> {
    let photo = entity?.get("photo")?;
    if photo.is_null() {
        return None;
    }
    let class = photo
        .get("_")
        .or_else(|| photo.get("class"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if class.contains("Empty") {
        return None;
    }
    photo
        .get("photo_id")
        .or_else(|| photo.get("id"))
        .and_then(|value| value.as_i64().filter(|&id| id > 0))
}

/// `map_<16 hex>`: the content-addressed name of a location's map picture.
pub fn map_preview_stem(lat: f64, long: f64) -> String {
    let key = format!("{lat:?},{long:?},{MAP_WIDTH},{MAP_HEIGHT},{MAP_ZOOM},{MAP_SCALE}");
    format!("map_{}", &util::sha256_hex(key.as_bytes())[..16])
}

/// `(lat, long, access_hash)` of a location/venue/live-location JSON.
pub fn map_point(media: &Value) -> Option<(f64, f64, i64)> {
    let geo = media.get("geo")?;
    let class = geo
        .get("_")
        .or_else(|| geo.get("class"))
        .and_then(Value::as_str)
        .unwrap_or("GeoPoint");
    if class != "GeoPoint" {
        return None;
    }
    let lat = geo.get("lat").and_then(|value| value.as_f64())?;
    let long = geo.get("long").and_then(|value| value.as_f64())?;
    let access_hash = geo.get("access_hash").and_then(|value| value.as_i64())?;
    if access_hash == 0 {
        return None;
    }
    Some((lat, long, access_hash))
}

/// A saved map picture result.
#[derive(Debug, Clone)]
pub struct MapPicture {
    pub file_path: PathBuf,
    pub file_name: String,
    pub file_size: u64,
    pub mime_type: &'static str,
    pub width: u32,
    pub height: u32,
}

const MAP_IMAGE_SIGNATURES: &[(&[u8], &str, &str)] = &[
    (b"\xFF\xD8\xFF", ".jpg", "image/jpeg"),
    (b"\x89PNG\r\n\x1A\n", ".png", "image/png"),
];

/// `(extension, mime type)` from a map picture's first bytes.
pub fn map_image_kind(data: &[u8]) -> Option<(&'static str, &'static str)> {
    MAP_IMAGE_SIGNATURES
        .iter()
        .find_map(|(signature, extension, mime)| {
            if data.starts_with(signature) {
                Some((*extension, *mime))
            } else {
                None
            }
        })
}

/// An existing map picture for `stem` in `chat_dir`.
pub fn map_picture_existing(chat_dir: &Path, stem: &str) -> Option<MapPicture> {
    for (_, extension, mime) in MAP_IMAGE_SIGNATURES {
        let path = chat_dir.join(format!("{stem}{}", *extension));
        if let Ok(metadata) = std::fs::metadata(&path) {
            if metadata.is_file() && metadata.len() > 0 {
                return Some(MapPicture {
                    file_path: path.clone(),
                    file_name: path.file_name()?.to_string_lossy().to_string(),
                    file_size: metadata.len(),
                    mime_type: mime,
                    width: MAP_WIDTH * MAP_SCALE,
                    height: MAP_HEIGHT * MAP_SCALE,
                });
            }
        }
    }
    None
}

// The web thumbnail module owns the HTTP route; this module owns generation.

#[cfg(test)]
mod thumbnail_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use tokio::sync::Notify;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn same_cache_key_generates_once_and_wakes_every_waiter() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("thumb.webp");
        let gate = Arc::new(Semaphore::new(2));
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let leader = {
            let dest = dest.clone();
            let gate = gate.clone();
            let calls = calls.clone();
            let started = started.clone();
            let release = release.clone();
            tokio::spawn(async move {
                generate_thumbnail_coalesced(&dest, true, &gate, || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    let dest = dest.clone();
                    async move {
                        release.notified().await;
                        tokio::fs::write(&dest, b"fake webp").await.ok();
                        true
                    }
                })
                .await
            })
        };
        started.notified().await;

        let mut followers = Vec::new();
        for _ in 0..9 {
            let dest = dest.clone();
            let gate = gate.clone();
            let calls = calls.clone();
            followers.push(tokio::spawn(async move {
                generate_thumbnail_coalesced(&dest, true, &gate, || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async { true }
                })
                .await
            }));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        release.notify_waiters();

        assert!(leader.await.expect("leader"));
        for follower in followers {
            assert!(follower.await.expect("follower"));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn failure_wakes_waiters_and_a_later_request_can_retry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("thumb.webp");
        let gate = Arc::new(Semaphore::new(2));
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());

        let leader = {
            let dest = dest.clone();
            let gate = gate.clone();
            let calls = calls.clone();
            let started = started.clone();
            let release = release.clone();
            tokio::spawn(async move {
                generate_thumbnail_coalesced(&dest, false, &gate, || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    started.notify_one();
                    async move {
                        release.notified().await;
                        false
                    }
                })
                .await
            })
        };
        started.notified().await;

        let mut followers = Vec::new();
        for _ in 0..5 {
            let dest = dest.clone();
            let gate = gate.clone();
            followers.push(tokio::spawn(async move {
                generate_thumbnail_coalesced(&dest, false, &gate, || async { false }).await
            }));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        release.notify_waiters();

        assert!(!leader.await.expect("leader"));
        for follower in followers {
            assert!(!follower.await.expect("follower"));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // The failed entry is gone, so a later request may start a new attempt.
        let retry = generate_thumbnail_coalesced(&dest, false, &gate, || {
            calls.fetch_add(1, Ordering::SeqCst);
            let dest = dest.clone();
            async move {
                tokio::fs::write(&dest, b"retried").await.ok();
                true
            }
        })
        .await;
        assert!(retry);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn global_gate_limits_concurrent_generations() {
        let gate = Arc::new(Semaphore::new(2));
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let dir = tempfile::tempdir().expect("tempdir");
        let mut tasks = Vec::new();
        for index in 0..6 {
            let dest = dir.path().join(format!("thumb-{index}.webp"));
            let gate = gate.clone();
            let active = active.clone();
            let peak = peak.clone();
            tasks.push(tokio::spawn(async move {
                generate_thumbnail_coalesced(&dest, false, &gate, || {
                    let dest = dest.clone();
                    let active = active.clone();
                    let peak = peak.clone();
                    async move {
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        tokio::time::sleep(Duration::from_millis(40)).await;
                        active.fetch_sub(1, Ordering::SeqCst);
                        tokio::fs::write(&dest, b"generated").await.ok();
                        true
                    }
                })
                .await
            }));
        }
        for task in tasks {
            assert!(task.await.expect("generation task"));
        }
        assert!(peak.load(Ordering::SeqCst) <= 2, "gate permitted too many");
        assert_eq!(gate.available_permits(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cache_hit_returns_without_a_permit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("thumb.webp");
        std::fs::write(&dest, b"cached").expect("seed cache");
        let gate = Semaphore::new(1);
        let called = Arc::new(AtomicBool::new(false));

        let result = generate_thumbnail_coalesced(&dest, true, &gate, || {
            called.store(true, Ordering::SeqCst);
            async { true }
        })
        .await;
        assert!(result);
        assert!(!called.load(Ordering::SeqCst));
        assert_eq!(gate.available_permits(), 1);
    }

    #[tokio::test]
    async fn image_thumbnail_all_sizes_stay_webp_and_bounded() {
        let media = tempfile::tempdir().expect("media dir");
        let cache = tempfile::tempdir().expect("cache dir");
        let folder = "-1001";
        std::fs::create_dir(media.path().join(folder)).expect("chat dir");
        let source = media.path().join(folder).join("photo.png");
        let picture = image::DynamicImage::ImageRgb8(image::RgbImage::from_fn(900, 600, |x, y| {
            image::Rgb([(x % 255) as u8, (y % 255) as u8, 120])
        }));
        picture.save(&source).expect("write fixture image");

        let gate = Semaphore::new(1);
        for size in ALLOWED_THUMB_SIZES {
            let (thumb, resolved) = ensure_thumbnail_with_gate(
                media.path(),
                *size,
                folder,
                "photo.png",
                Some(cache.path()),
                true,
                &gate,
            )
            .await
            .expect("thumbnail");
            assert_eq!(resolved, folder);
            assert_eq!(
                thumb.extension().and_then(|value| value.to_str()),
                Some("webp")
            );
            let decoded = image::open(&thumb).expect("decode webp");
            assert!(decoded.width() <= *size);
            assert!(decoded.height() <= *size);
        }

        // A cache hit must not wait for the (here empty) gate.
        let gate = Semaphore::new(0);
        let cached = tokio::time::timeout(
            Duration::from_secs(5),
            ensure_thumbnail_with_gate(
                media.path(),
                THUMB_SIZE,
                folder,
                "photo.png",
                Some(cache.path()),
                false,
                &gate,
            ),
        )
        .await
        .expect("cache hit must not block");
        assert!(cached.is_some());
    }

    #[tokio::test]
    async fn video_thumbnail_is_webp_when_ffmpeg_is_available() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_err()
        {
            return;
        }
        let media = tempfile::tempdir().expect("media dir");
        let cache = tempfile::tempdir().expect("cache dir");
        let folder = "-1002";
        std::fs::create_dir(media.path().join(folder)).expect("chat dir");
        let source = media.path().join(folder).join("clip.mp4");
        let _ = std::fs::remove_file(&source);
        let status = std::process::Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x360:rate=25",
                "-t",
                "3",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&source)
            .status()
            .expect("run ffmpeg fixture");
        if !status.success() {
            return;
        }

        let gate = Semaphore::new(1);
        let (thumb, resolved) = ensure_thumbnail_with_gate(
            media.path(),
            THUMB_SIZE,
            folder,
            "clip.mp4",
            Some(cache.path()),
            true,
            &gate,
        )
        .await
        .expect("video thumbnail");
        assert_eq!(resolved, folder);
        assert_eq!(
            thumb.extension().and_then(|value| value.to_str()),
            Some("webp")
        );
        let decoded = image::open(&thumb).expect("decode video still");
        assert!(decoded.width() <= THUMB_SIZE);
        assert!(decoded.height() <= THUMB_SIZE);
    }
}
