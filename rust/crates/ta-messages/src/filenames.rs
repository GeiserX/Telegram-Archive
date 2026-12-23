//! Pure filename transformations. None of these helpers touches the filesystem.
use sha1::{Digest, Sha1};

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

pub fn media_display_filename(stored_name: &str) -> &str {
    fn strip_number(s: &str) -> Option<&str> {
        let (prefix, rest) = s.split_once('_')?;
        digits(prefix).then_some(rest)
    }
    let stripped = match stored_name.strip_prefix("import_") {
        Some(s) => strip_number(s.strip_prefix('-').unwrap_or(s)).and_then(strip_number),
        None => strip_number(stored_name),
    };
    stripped.filter(|s| !s.is_empty()).unwrap_or(stored_name)
}

pub fn stored_media_file_id<'a>(
    telegram_file_id: Option<&'a str>,
    file_name: Option<&'a str>,
) -> Option<&'a str> {
    if let Some(id) = telegram_file_id.filter(|s| !s.is_empty()) {
        return Some(id);
    }
    let (id, _) = file_name?.split_once(['_', '.'])?;
    let number = id.strip_prefix('-').unwrap_or(id);
    ((15..=20).contains(&number.len()) && digits(number)).then_some(id)
}

pub fn sanitize_media_filename(name: &str) -> String {
    let basename = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let sanitized = basename.replace(|c: char| c < ' ' || "<>:\"|?*".contains(c), "_");
    let name = sanitized.trim_end_matches(['.', ' ']);
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n));
    if name.is_empty() || device {
        format!("_{name}")
    } else {
        name.to_owned()
    }
}

/// Like the Python helper, keep the complete ID even if the configured limit
/// is smaller. Use [`try_build_media_filename`] for a strict filesystem limit.
pub fn build_media_filename(file_id: &str, original_name: &str, name_max_bytes: usize) -> String {
    try_build_media_filename(file_id, original_name, name_max_bytes)
        .unwrap_or_else(|_| file_id.replace(['/', '\\'], "_"))
}

/// Preserve the ID and extension, reserving 40 bytes for the temporary suffix.
/// Reject limits too small for the ID itself, measured in UTF-8 bytes.
pub fn try_build_media_filename(
    file_id: &str,
    original_name: &str,
    name_max_bytes: usize,
) -> Result<String, &'static str> {
    if file_id.len() > name_max_bytes {
        return Err("filename byte limit is too small for the file ID");
    }
    let name = sanitize_media_filename(original_name);
    let id = file_id.replace(['/', '\\'], "_");
    let split = name
        .rfind('.')
        .filter(|&p| name.len() - p <= 16 && !name[..p].trim_matches('.').is_empty())
        .unwrap_or(name.len());
    let (stem, extension) = name.split_at(split);
    let budget = name_max_bytes.saturating_sub(40 + id.len() + 1 + extension.len());
    let stem = &stem[..stem.floor_char_boundary(budget)];
    let stem = if extension.is_empty() {
        stem.trim_end_matches(['.', ' '])
    } else {
        stem
    };
    if !stem.is_empty() {
        return Ok(format!("{id}_{stem}{extension}"));
    }
    // Match the legacy short-name fallback even on very small filesystems.
    let digest = Sha1::digest(name.as_bytes());
    let prefix = u32::from_be_bytes(digest[..4].try_into().unwrap());
    let fallback = format!("{id}_{prefix:08x}{extension}");
    Ok(if budget > 0 || fallback.len() <= name_max_bytes {
        fallback
    } else if id.len() + extension.len() <= name_max_bytes {
        format!("{id}{extension}")
    } else {
        id
    })
}

/// Each MIME type and its ending, one per line, as `mimetypes.guess_extension`
/// gives them in the released 9.16.0 image (Python 3.15.3 and its
/// /etc/mime.types). Another system's files give other endings.
const MIME_EXTENSIONS: &str = include_str!("mime_extensions.txt");

pub fn fallback_media_filename(
    telegram_file_id: Option<&str>,
    media_type: &str,
    mime_type: Option<&str>,
    message_id: Option<&str>,
) -> String {
    let default = match media_type {
        "photo" | "webpage" => "jpg",
        "video" | "video_note" | "animation" => "mp4",
        "voice" => "ogg",
        "audio" => "mp3",
        "sticker" => "webp",
        _ => "bin",
    };
    let mime = mime_type.unwrap_or_default().to_ascii_lowercase();
    let ext = MIME_EXTENSIONS
        .lines()
        .find_map(|line| line.split_once(' ').filter(|(known, _)| *known == mime))
        .map_or(default, |(_, ext)| ext);
    if let Some(id) = telegram_file_id.filter(|id| !id.is_empty()) {
        format!("{}.{ext}", id.replace(['/', '\\'], "_"))
    } else {
        format!("{}_{media_type}.{ext}", message_id.unwrap_or("unknown"))
    }
}
