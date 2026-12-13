//! Archive naming and path resolution. A stored path is not authorization to write.
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};
pub use ta_messages::{build_media_filename, sanitize_media_filename};

pub const SHARED: &str = "_shared";
pub const DEFAULT_NAME_BYTES: usize = 143;
pub const CHANNEL_ID_OFFSET: u64 = 1_000_000_000_000;

fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if !name[..i].trim_matches('.').is_empty() => name.split_at(i),
        _ => (name, ""),
    }
}

pub fn fallback_media_filename(
    file_id: Option<&str>,
    kind: &str,
    mime: Option<&str>,
    message_id: Option<i64>,
) -> String {
    let ext = match mime.unwrap_or_default().to_ascii_lowercase().as_str() {
        "image/jpeg" => "jpg",
        "image/tiff" => "tiff",
        "audio/mpeg" => "mp3",
        "audio/ogg" => "ogg",
        "audio/mp4" => "m4a",
        "video/quicktime" => "mov",
        "video/mp4" => "mp4",
        "application/octet-stream" => "bin",
        "text/plain" => "txt",
        other => mime_guess::get_mime_extensions_str(other)
            .and_then(|exts| exts.first())
            .copied()
            .unwrap_or(match kind {
                "photo" | "webpage" => "jpg",
                "video" | "video_note" | "animation" => "mp4",
                "voice" => "ogg",
                "audio" => "mp3",
                "sticker" => "webp",
                _ => "bin",
            }),
    };
    let stem = match file_id.filter(|id| !id.is_empty()) {
        Some(id) => id.replace(['/', '\\'], "_"),
        None => format!(
            "{}_{}",
            message_id.map_or_else(|| "unknown".into(), |id| id.to_string()),
            sanitize_media_filename(kind)
        ),
    };
    format!("{stem}.{ext}")
}

pub fn chat_folder_alternates(folder: &str) -> Vec<String> {
    let Ok(value) = folder.parse::<i64>() else {
        return vec![];
    };
    let mut raw = value.unsigned_abs();
    if raw > CHANNEL_ID_OFFSET {
        raw -= CHANNEL_ID_OFFSET;
    }
    if raw == 0 {
        return vec![];
    }
    [
        raw.to_string(),
        format!("-{raw}"),
        format!("-{}", CHANNEL_ID_OFFSET + raw),
    ]
    .into_iter()
    .filter(|form| form != folder)
    .collect()
}

pub fn resolve_stored_media_path(root: &Path, stored: &Path) -> Option<PathBuf> {
    if stored.as_os_str().is_empty() {
        return None;
    }
    if stored.is_absolute() {
        return Some(stored.to_owned());
    }
    let mut tail = PathBuf::new();
    for component in stored.components() {
        match component {
            Component::Normal(name) => tail.push(name),
            Component::CurDir => (),
            Component::ParentDir if tail.pop() => (),
            _ => return None,
        }
    }
    Some(std::path::absolute(root).ok()?.join(tail))
}

pub(crate) fn basename(name: &str) -> Option<&str> {
    let name = name.rsplit(['/', '\\']).next()?;
    let mut components = Path::new(name).components();
    (matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
        && !name.contains('\0')
        && !matches!(name.as_bytes(), [b'a'..=b'z' | b'A'..=b'Z', b':', ..]))
    .then_some(name)
}

pub fn kept_beside_name(name: &str, hash: &str) -> Option<String> {
    let name = basename(name)?;
    let (stem, ext) = split_extension(name);
    let prefix = hash
        .get(..16)
        .filter(|s| s.bytes().all(|c| c.is_ascii_hexdigit()))?;
    // Keep the same alternate for publication and digest-based recovery.
    // If even the extension leaves no room for a character of the stem,
    // treat the entire basename as a stem and keep the digest intact.
    let budget = 255 - 1 - prefix.len();
    let end = stem.floor_char_boundary(budget.saturating_sub(ext.len()));
    let (stem, ext) = if end == 0 {
        (&name[..name.floor_char_boundary(budget)], "")
    } else {
        (&stem[..end], ext)
    };
    Some(format!("{stem}.{prefix}{ext}"))
}

fn bucket(hash: Option<&str>) -> Option<&str> {
    hash?
        .get(..2)
        .filter(|b| b.bytes().all(|c| c.is_ascii_hexdigit()))
}

pub fn get_shared_file_path(shared: &Path, name: &str, hash: Option<&str>) -> Option<PathBuf> {
    Some(
        shared
            .join(bucket(hash).unwrap_or(""))
            .join(basename(name)?),
    )
}

/// Scan all shards only when needed. A caller that verifies content can
/// continue past a mismatched shard all the way to the legacy flat entry.
pub(crate) fn shared_candidates<'a>(
    shared: &'a Path,
    name: &'a str,
    hash: Option<&str>,
) -> impl Iterator<Item = PathBuf> + 'a {
    let name = basename(name);
    let prefix = bucket(hash);
    let expected = name.zip(prefix).map(|(name, p)| shared.join(p).join(name));
    // When the bucket and basename collide, the chat alias keeps its name.
    // Digest-aware recovery must also look for the disambiguated blob.
    let alternate = expected.as_ref().and_then(|path| {
        let alternate = kept_beside_name(name?, hash?)?;
        Some(path.with_file_name(alternate))
    });
    let scan = name
        .filter(|_| prefix.is_none())
        .into_iter()
        .flat_map(move |name| {
            fs::read_dir(shared)
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().len() == 2 && entry.path().is_dir())
                .map(move |entry| entry.path().join(name))
        });
    expected
        .into_iter()
        .chain(alternate)
        .chain(scan)
        .chain(name.map(|name| shared.join(name)))
}

/// The shared blob named `name` whose bytes have `digest`, under any of
/// its candidate names: the bucket entry, the disambiguated name kept
/// beside it, another bucket, or the legacy flat entry.
pub fn find_shared_blob(shared: &Path, name: &str, digest: &str) -> Option<PathBuf> {
    let root = shared.canonicalize().ok()?;
    shared_candidates(shared, name, Some(digest)).find(|path| {
        path.canonicalize()
            .is_ok_and(|real| real.starts_with(&root))
            && crate::atomic::compute_file_hash(path).is_ok_and(|hash| hash == digest)
    })
}

/// Include dangling entries. An unavailable managed target must not be overwritten.
pub fn resolve_shared_file_path(shared: &Path, name: &str, hash: Option<&str>) -> Option<PathBuf> {
    shared_candidates(shared, name, hash).find(|path| path.symlink_metadata().is_ok())
}

pub(crate) fn entry(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(m) => Ok(Some(m)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

// canonicalize requires the entire directory to exist. Resolve the existing
// prefix and append only missing normal components, never a dangling link.
pub(crate) fn real_dir(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut prefix = absolute.as_path();
    let mut missing = Vec::new();
    while entry(prefix)?.is_none() {
        missing.push(prefix.file_name().ok_or(io::ErrorKind::InvalidInput)?);
        prefix = parent(prefix)?;
    }
    let mut real = prefix.canonicalize()?;
    if !real.metadata()?.is_dir() {
        return Err(io::ErrorKind::NotADirectory.into());
    }
    real.extend(missing.into_iter().rev());
    Ok(real)
}

pub(crate) fn parent(path: &Path) -> io::Result<&Path> {
    path.parent()
        .ok_or_else(|| io::ErrorKind::InvalidInput.into())
}

pub(crate) fn require_inside(root: &Path, dir: &Path) -> io::Result<()> {
    if !real_dir(dir)?.starts_with(real_dir(root)?) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

pub(crate) fn relative_to(path: &Path, dir: &Path) -> io::Result<PathBuf> {
    let dest = real_dir(parent(path)?)?.join(path.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let base = dir.canonicalize()?;
    let common = base
        .components()
        .zip(dest.components())
        .take_while(|(a, b)| a == b)
        .count();
    if common == 0 {
        return Ok(dest);
    }
    let mut rel: PathBuf = base.components().skip(common).map(|_| "..").collect();
    rel.extend(dest.components().skip(common));
    Ok(rel)
}

pub(crate) fn read_shared_target(path: &Path, shared: &Path) -> io::Result<Option<PathBuf>> {
    let target = parent(path)?.join(fs::read_link(path)?);
    let dir = real_dir(parent(&target)?)?;
    if !dir.starts_with(real_dir(shared)?) {
        return Ok(None);
    }
    Ok(target.file_name().map(|name| dir.join(name)))
}

pub fn shared_link_target(path: &Path, shared: &Path) -> Option<PathBuf> {
    read_shared_target(path, shared).ok().flatten()
}

pub fn broken_shared_link_target(path: &Path, shared: &Path) -> Option<PathBuf> {
    let target = shared_link_target(path, shared)?;
    entry(&target).ok()?.is_none().then_some(target)
}
