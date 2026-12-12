//! Archive naming and path resolution. A stored path is not authorization to write.
use sha1::{Digest, Sha1};
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

pub const SHARED: &str = "_shared";
pub const DEFAULT_NAME_BYTES: usize = 143;
pub const CHANNEL_ID_OFFSET: u64 = 1_000_000_000_000;

pub fn sanitize_media_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut safe: String = base
        .chars()
        .map(|c| {
            if c < ' ' || "<>:\"|?*".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    safe.truncate(safe.trim_end_matches(['.', ' ']).len());
    let stem = safe
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let device = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n));
    if safe.is_empty() || device || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        safe.insert(0, '_');
    }
    safe
}

pub(crate) fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if !name[..i].trim_matches('.').is_empty() => name.split_at(i),
        _ => (name, ""),
    }
}

pub fn build_media_filename(file_id: &str, original: &str, max_bytes: usize) -> String {
    let name = sanitize_media_filename(original);
    let (mut stem, mut ext) = split_extension(&name);
    if ext.len() > 16 {
        (stem, ext) = (&name, "");
    }
    let id = file_id.replace(['/', '\\'], "_");
    let budget = max_bytes.saturating_sub(40 + id.len() + 1 + ext.len());
    let mut shortened = &stem[..stem.floor_char_boundary(budget)];
    if ext.is_empty() {
        shortened = shortened.trim_end_matches(['.', ' ']);
    }
    if shortened.is_empty() {
        let digest = format!("{:x}", Sha1::digest(name.as_bytes()));
        let fallback = format!("{id}_{}{ext}", &digest[..8]);
        if budget > 0 || fallback.len() <= max_bytes {
            return fallback;
        }
        if id.len() + ext.len() <= max_bytes {
            return format!("{id}{ext}");
        }
        return id;
    }
    format!("{id}_{shortened}{ext}")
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
    (!matches!(name, "" | "." | "..") && !name.contains('\0')).then_some(name)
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

/// Include dangling entries. An unavailable managed target must not be overwritten.
pub fn resolve_shared_file_path(shared: &Path, name: &str, hash: Option<&str>) -> Option<PathBuf> {
    let name = basename(name)?;
    if let Some(prefix) = bucket(hash) {
        let path = shared.join(prefix).join(name);
        if path.symlink_metadata().is_ok() {
            return Some(path);
        }
    } else if let Ok(entries) = fs::read_dir(shared) {
        for entry in entries.flatten() {
            if entry.file_name().len() == 2 && entry.path().is_dir() {
                let path = entry.path().join(name);
                if path.symlink_metadata().is_ok() {
                    return Some(path);
                }
            }
        }
    }
    let flat = shared.join(name);
    flat.symlink_metadata().ok().map(|_| flat)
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
