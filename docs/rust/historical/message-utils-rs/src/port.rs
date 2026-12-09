//! The Rust port of `telegram_archive/message_utils.py` media filename helpers.
//!
//! Replace each `unimplemented!` with the port of the source function. Return `Err` where
//! the source throws or raises: the caller gets an error there too. After changing a
//! signature, run `rust-anything refresh` to regenerate the bindings. `rust-anything diff` checks
//! behavior against what the source recorded.

#![forbid(unsafe_code)]

/// Windows device names compared against the part before the first dot.
fn windows_reserved(name: &str) -> bool {
    let before_dot = name.split('.').next().unwrap_or(name).to_uppercase();
    if matches!(before_dot.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    for prefix in ["COM", "LPT"] {
        if let Some(rest) = before_dot.strip_prefix(prefix)
            && ["1", "2", "3", "4", "5", "6", "7", "8", "9", "¹", "²", "³"].contains(&rest)
        {
            return true;
        }
    }
    false
}

/// Port of `sanitize_media_filename` (`telegram_archive/message_utils.py:142`).
pub fn sanitize_media_filename(name: String) -> Result<String, String> {
    let normalized = name.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or("");
    let mut clean = String::with_capacity(base.len());
    for ch in base.chars() {
        if (ch as u32) < 32 || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
            clean.push('_');
        } else {
            clean.push(ch);
        }
    }
    let trimmed = clean.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Ok("_".to_string());
    }
    if windows_reserved(trimmed) {
        return Ok(format!("_{trimmed}"));
    }
    Ok(trimmed.to_string())
}

/// `os.path.splitext`: the last dot after the last separator, except a leading dot.
fn split_extension(name: &str) -> (&str, &str) {
    let bytes = name.as_bytes();
    let mut last_dot = None;
    for (index, byte) in bytes.iter().enumerate().rev() {
        if *byte == b'.' {
            last_dot = Some(index);
            break;
        }
    }
    match last_dot {
        Some(index) if index > 0 && !name[..index].contains('/') => {
            (&name[..index], &name[index..])
        }
        _ => (name, ""),
    }
}

/// Truncate a UTF-8 string to at most `budget` bytes without splitting a codepoint.
fn truncate_utf8(value: &str, budget: i64) -> String {
    if budget <= 0 {
        return String::new();
    }
    let budget = budget as usize;
    if value.len() <= budget {
        return value.to_string();
    }
    let mut used = 0usize;
    let mut out = String::new();
    for ch in value.chars() {
        let len = ch.len_utf8();
        if used + len > budget {
            break;
        }
        used += len;
        out.push(ch);
    }
    out
}

fn sha1_short(value: &str) -> String {
    use sha1::{Digest, Sha1};
    let digest = Sha1::digest(value.as_bytes());
    hex::encode(&digest[..4])
}

/// Port of `build_media_filename` (`telegram_archive/message_utils.py:177`).
pub fn build_media_filename(
    file_id: String,
    original_name: String,
    name_max_bytes: i64,
) -> Result<String, String> {
    const PART_SUFFIX_RESERVE: i64 = 40;
    const MAX_EXT_BYTES: usize = 16;

    let safe_name = sanitize_media_filename(original_name)?;
    let (mut stem, mut ext) = split_extension(&safe_name);
    if ext.len() > MAX_EXT_BYTES {
        stem = &safe_name;
        ext = "";
    }

    let safe_id = file_id.replace(['/', '\\'], "_");
    let prefix = format!("{safe_id}_");
    // Python integers never overflow. A caller can pass i64::MIN as the budget;
    // folding that into i64 arithmetic would wrap it into a huge positive value.
    let budget: i128 = name_max_bytes as i128
        - PART_SUFFIX_RESERVE as i128
        - prefix.len() as i128
        - ext.len() as i128;

    if budget <= 0 {
        let digest = sha1_short(&safe_name);
        let fallback = format!("{safe_id}_{digest}{ext}");
        if fallback.len() as i64 <= name_max_bytes {
            return Ok(fallback);
        }
        let with_ext = format!("{safe_id}{ext}");
        if with_ext.len() as i64 <= name_max_bytes {
            return Ok(with_ext);
        }
        return Ok(safe_id);
    }

    let budget_i64 = budget.min(i64::MAX as i128) as i64;
    let mut safe_stem = truncate_utf8(stem, budget_i64);
    if ext.is_empty() {
        safe_stem = safe_stem.trim_end_matches(['.', ' ']).to_string();
    }
    if safe_stem.is_empty() {
        let digest = sha1_short(&safe_name);
        return Ok(format!("{safe_id}_{digest}{ext}"));
    }
    Ok(format!("{safe_id}_{safe_stem}{ext}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basename_and_windows_characters() {
        assert_eq!(sanitize_media_filename("a/b:c\\d".into()).unwrap(), "d");
        assert_eq!(
            sanitize_media_filename("../../../etc/passwd".into()).unwrap(),
            "passwd"
        );
        assert_eq!(
            sanitize_media_filename("trailing... ".into()).unwrap(),
            "trailing"
        );
        assert_eq!(
            sanitize_media_filename("CON.txt".into()).unwrap(),
            "_CON.txt"
        );
    }

    #[test]
    fn extension_and_budget() {
        assert_eq!(
            build_media_filename("id".into(), "photo.jpg".into(), 143).unwrap(),
            "id_photo.jpg"
        );
        assert_eq!(
            build_media_filename("id".into(), "noext".into(), 50).unwrap(),
            "id_noext"
        );
        let long = "a".repeat(300);
        let built = build_media_filename("x".into(), format!("{long}.jpg"), 143).unwrap();
        assert!(built.len() <= 143);
        assert!(built.ends_with(".jpg"));
    }
}
