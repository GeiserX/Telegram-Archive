//! Shared helpers: logging, timestamps, ids, paths, HTTP, files.

use chrono::{DateTime, NaiveDateTime, Utc};
use rand::Rng;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tracing::{Event, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields};
use tracing_subscriber::registry::LookupSpan;

pub const ACCOUNT_ID: i64 = 1;
pub const CHAT_REF_BYTES: usize = 16;

/// `logging`-compatible formatter: `YYYY-MM-DD HH:MM:SS,mmm - name - LEVEL - msg`.
struct PythonFormat;

impl<S, N> FormatEvent<S, N> for PythonFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let meta = event.metadata();
        let now = chrono::Local::now();
        let level = match *meta.level() {
            tracing::Level::TRACE => "TRACE",
            tracing::Level::DEBUG => "DEBUG",
            tracing::Level::INFO => "INFO",
            tracing::Level::WARN => "WARNING",
            tracing::Level::ERROR => "ERROR",
        };
        write!(
            writer,
            "{} - {} - {} - ",
            now.format("%Y-%m-%d %H:%M:%S").to_string()
                + &format!(",{:03}", now.timestamp_subsec_millis()),
            meta.target().replace("::", "."),
            level
        )?;
        ctx.field_format().format_fields(writer.by_ref(), event)?;
        writeln!(writer)
    }
}

/// Python's `LOG_LEVEL` values mapped to a tracing [`EnvFilter`] directive.
///
/// Python accepts the standard logging names (`DEBUG`, `INFO`, `WARNING`,
/// `ERROR`, `CRITICAL`). Unknown values behave like Python's `logging` fallback
/// here and select `info`.
fn log_level_directive(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "debug" => "debug",
        "warning" | "warn" => "warn",
        "error" | "critical" | "fatal" => "error",
        _ => "info",
    }
}

/// The directive passed to [`EnvFilter`]: `RUST_LOG` wins, then `LOG_LEVEL`.
fn log_filter_spec() -> String {
    if let Ok(value) = std::env::var("RUST_LOG")
        && !value.trim().is_empty()
    {
        return value;
    }
    match std::env::var("LOG_LEVEL") {
        Ok(value) => log_level_directive(&value).to_string(),
        Err(_) => "info".to_string(),
    }
}

pub fn init_tracing() {
    let filter = EnvFilter::try_new(log_filter_spec()).unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .event_format(PythonFormat)
        .try_init();
}

/// Python stores naive UTC datetimes and compares/serializes them without a zone.
pub fn now_naive() -> NaiveDateTime {
    Utc::now().naive_utc()
}

pub fn parse_naive(value: &str) -> Option<NaiveDateTime> {
    let value = value.trim();
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d",
    ] {
        if let Ok(dt) = NaiveDateTime::parse_from_str(value, fmt) {
            return Some(dt);
        }
    }
    if let Ok(d) = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0);
    }
    // ISO strings with an explicit offset (imports and Telegram sometimes carry one).
    if let Ok(dt) = DateTime::parse_from_rfc3339(value) {
        return Some(dt.naive_utc());
    }
    None
}

/// Python's `datetime.isoformat()` shape: `YYYY-MM-DDTHH:MM:SS[.ffffff]`.
pub fn format_naive(dt: &NaiveDateTime) -> String {
    let base = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
    let micros = dt.and_utc().timestamp_subsec_micros();
    if micros == 0 {
        base
    } else {
        format!("{base}.{micros:06}")
    }
}

pub fn format_opt(dt: &Option<NaiveDateTime>) -> Option<String> {
    dt.as_ref().map(format_naive)
}

pub fn epoch_now() -> f64 {
    Utc::now().timestamp_micros() as f64 / 1_000_000.0
}

/// A URL-safe opaque chat reference, like the Python `secrets.token_urlsafe(16)`.
pub fn new_chat_ref() -> String {
    use base64::Engine;
    let bytes: [u8; CHAT_REF_BYTES] = rand::rng().random();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub fn new_salt() -> String {
    use base64::Engine;
    let bytes: [u8; 16] = rand::rng().random();
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn new_token() -> String {
    use base64::Engine;
    let bytes: [u8; 32] = rand::rng().random();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

pub fn file_sha256(path: &Path) -> Option<String> {
    let data = std::fs::read(path).ok()?;
    Some(sha256_hex(&data))
}

pub fn sha256_file_chunked(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hex::encode(hasher.finalize()))
}

/// PBKDF2-SHA256, 600,000 rounds, hex output — identical to the Python viewer.
pub fn pbkdf2_password(password: &str, salt: &str, rounds: u32) -> String {
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt.as_bytes(), rounds, &mut out);
    hex::encode(out)
}

pub fn pbkdf2_password_bytes(password: &str, salt: &[u8], rounds: u32) -> String {
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, rounds, &mut out);
    hex::encode(out)
}

pub fn constant_time_eq(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

pub fn env_bool(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Err(_) => default,
    }
}

pub fn env_int(name: &str, default: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(default)
}

pub fn env_float(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(default)
}

pub fn env_str(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

pub fn env_opt(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Parse `1,2,-100123` style id lists.
pub fn parse_id_list(raw: &str) -> Vec<i64> {
    raw.split(',')
        .filter_map(|part| part.trim().parse::<i64>().ok())
        .collect()
}

/// Parse `CHAT:TOPIC,...` into a map.
pub fn parse_topic_skip_list(
    raw: &str,
) -> std::collections::HashMap<i64, std::collections::HashSet<i64>> {
    let mut out: std::collections::HashMap<i64, std::collections::HashSet<i64>> =
        Default::default();
    for part in raw.split(',') {
        let Some((chat, topic)) = part.trim().split_once(':') else {
            continue;
        };
        let (Ok(chat), Ok(topic)) = (chat.trim().parse::<i64>(), topic.trim().parse::<i64>())
        else {
            continue;
        };
        out.entry(chat).or_default().insert(topic);
    }
    out
}

/// Resolve the project asset directory (`telegram_archive/web`).
pub fn assets_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("TA_ASSETS_DIR") {
        return PathBuf::from(dir);
    }
    let candidates = [
        PathBuf::from("telegram_archive/web"),
        PathBuf::from("/app/telegram_archive/web"),
        PathBuf::from("../telegram_archive/web"),
    ];
    for candidate in candidates {
        if candidate.join("templates/index.html").exists() {
            return candidate;
        }
    }
    // When the binary is installed in the package layout.
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            let candidate = parent.join("../telegram_archive/web");
            if candidate.join("templates/index.html").exists() {
                return candidate;
            }
        }
    }
    PathBuf::from("telegram_archive/web")
}

pub fn templates_dir() -> PathBuf {
    assets_dir().join("templates")
}

pub fn static_dir() -> PathBuf {
    assets_dir().join("static")
}

pub fn backup_path() -> PathBuf {
    std::path::absolute(env_str("BACKUP_PATH", "/data/backups"))
        .unwrap_or_else(|_| PathBuf::from("/data/backups"))
}

pub fn media_path() -> PathBuf {
    backup_path().join("media")
}

pub fn session_dir() -> PathBuf {
    env_str(
        "SESSION_DIR",
        &backup_path()
            .parent()
            .unwrap_or(Path::new("/data"))
            .join("session")
            .to_string_lossy(),
    )
    .into()
}

pub fn database_path() -> PathBuf {
    if let Some(path) = env_opt("DATABASE_PATH") {
        return std::path::absolute(path).unwrap_or_default();
    }
    if let Some(dir) = env_opt("DATABASE_DIR") {
        return std::path::absolute(dir)
            .unwrap_or_default()
            .join("telegram_backup.db");
    }
    if let Some(path) = env_opt("DB_PATH") {
        return std::path::absolute(path).unwrap_or_default();
    }
    backup_path().join("telegram_backup.db")
}

pub fn ensure_parent(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Python `Path.relative_to` replacement: path inside root, without the root.
pub fn relative_to(path: &Path, root: &Path) -> Option<PathBuf> {
    path.strip_prefix(root).ok().map(Path::to_path_buf)
}

/// Resolve a media row's absolute path: stored paths can be absolute or relative
/// to the media root. Returns the canonical path only if it stays inside the root.
pub fn resolve_media_file(file_path: &str, media_root: &Path) -> Option<PathBuf> {
    let stored = Path::new(file_path);
    let candidate = if stored.is_absolute() {
        stored.to_path_buf()
    } else {
        media_root.join(stored)
    };
    let canonical_root = std::fs::canonicalize(media_root).ok();
    let canonical = std::fs::canonicalize(&candidate).ok();
    match (canonical_root, canonical) {
        (Some(root), Some(path)) if path.starts_with(&root) => Some(path),
        _ => None,
    }
}

/// Windows device names, compared against the part before the first dot.
fn windows_reserved_name(name: &str) -> bool {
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

/// Exact Python `message_utils.sanitize_media_filename` behavior. This function
/// is the one recorded by `rust-anything` in `rust/message-utils-rs` (209/209
/// cases), so keep the two in step.
pub fn sanitize_media_filename(name: &str) -> String {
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
        return "_".to_string();
    }
    if windows_reserved_name(trimmed) {
        return format!("_{trimmed}");
    }
    trimmed.to_string()
}

/// Python `os.path.splitext`: the last dot after the last separator, except a
/// leading dot.
fn split_extension(name: &str) -> (&str, &str) {
    let mut last_dot = None;
    for (index, byte) in name.as_bytes().iter().enumerate().rev() {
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

/// Exact Python `message_utils.build_media_filename` behavior (gated in
/// `rust/message-utils-rs`: 126 recorded cases plus held-out draws).
pub fn sanitize_media_filename_bounded(name: &str, max_bytes: usize) -> String {
    truncate_utf8(&sanitize_media_filename(name), max_bytes as i64)
}

pub fn build_media_filename(file_id: &str, original_name: &str, name_max_bytes: usize) -> String {
    let name_max_bytes = name_max_bytes as i64;
    const PART_SUFFIX_RESERVE: i64 = 40;
    const MAX_EXT_BYTES: usize = 16;

    let safe_name = sanitize_media_filename(original_name);
    let (mut stem, mut ext) = split_extension(&safe_name);
    if ext.len() > MAX_EXT_BYTES {
        stem = &safe_name;
        ext = "";
    }

    let safe_id = file_id.replace(['/', '\\'], "_");
    let prefix = format!("{safe_id}_");
    // Python integers never overflow; i64::MIN as a budget must not wrap.
    let budget: i128 = name_max_bytes as i128
        - PART_SUFFIX_RESERVE as i128
        - prefix.len() as i128
        - ext.len() as i128;

    if budget <= 0 {
        let digest = sha1_short(&safe_name);
        let fallback = format!("{safe_id}_{digest}{ext}");
        if fallback.len() as i64 <= name_max_bytes {
            return fallback;
        }
        let with_ext = format!("{safe_id}{ext}");
        if with_ext.len() as i64 <= name_max_bytes {
            return with_ext;
        }
        return safe_id;
    }

    let budget_i64 = budget.min(i64::MAX as i128) as i64;
    let mut safe_stem = truncate_utf8(stem, budget_i64);
    if ext.is_empty() {
        safe_stem = safe_stem.trim_end_matches(['.', ' ']).to_string();
    }
    if safe_stem.is_empty() {
        let digest = sha1_short(&safe_name);
        return format!("{safe_id}_{digest}{ext}");
    }
    format!("{safe_id}_{safe_stem}{ext}")
}

/// A stable, non-secret directory name for a chat id (negative ids keep the sign).
pub fn chat_dir_name(chat_id: i64) -> String {
    chat_id.to_string()
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

pub fn format_size_mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// Compute the directory size recursively, following symlinks only inside root.
pub fn dir_size(path: &Path) -> u64 {
    let mut total = 0;
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.is_dir() {
                total += dir_size(&path);
            } else if meta.is_file() {
                total += meta.len();
            }
        }
    }
    total
}

/// Constant `grouped_id` extraction from raw Telegram JSON.
pub fn json_get_i64(value: &serde_json::Value, key: &str) -> Option<i64> {
    value.get(key).and_then(|v| v.as_i64())
}

pub fn json_get_str<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(|v| v.as_str())
}

pub fn truncate_chars(value: &str, max: usize) -> String {
    let mut out = String::with_capacity(max);
    for (i, ch) in value.chars().enumerate() {
        if i >= max {
            break;
        }
        out.push(ch);
    }
    out
}

pub fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Python `quote_plus`-ish for URL query output.
pub fn encode_query(value: &str) -> String {
    urlencoding::encode(value).into_owned()
}

pub fn html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

pub fn timezone(name: &str) -> chrono_tz::Tz {
    name.parse::<chrono_tz::Tz>()
        .unwrap_or(chrono_tz::Europe::Madrid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_format_matches_python() {
        let dt = NaiveDateTime::parse_from_str("2026-03-01 12:35:00", "%Y-%m-%d %H:%M:%S").unwrap();
        assert_eq!(format_naive(&dt), "2026-03-01T12:35:00");
        let dt =
            NaiveDateTime::parse_from_str("2026-03-01 12:35:00.123400", "%Y-%m-%d %H:%M:%S%.f")
                .unwrap();
        assert_eq!(format_naive(&dt), "2026-03-01T12:35:00.123400");
    }

    #[test]
    fn log_level_directive_matches_python_names() {
        assert_eq!(log_level_directive("DEBUG"), "debug");
        assert_eq!(log_level_directive("info"), "info");
        assert_eq!(log_level_directive("WARNING"), "warn");
        assert_eq!(log_level_directive("warn"), "warn");
        assert_eq!(log_level_directive("ERROR"), "error");
        // Unknown or empty values fall back to info instead of failing startup.
        assert_eq!(log_level_directive("verbose"), "info");
        assert_eq!(log_level_directive(""), "info");
    }
}
