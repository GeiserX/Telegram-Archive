use crate::{items, kind, nonempty};
use serde_json::{Value, json};
use std::collections::HashSet;
use unicode_general_category::{GeneralCategory, get_general_category};
use unicode_normalization::UnicodeNormalization;

pub fn account_deleted(entity: &Value) -> bool {
    entity["deleted"] == true
}

pub fn sender_display_name(sender: &Value) -> Option<String> {
    let parts: Vec<_> = ["first_name", "last_name"]
        .iter()
        .filter_map(|&key| sender[key].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if !parts.is_empty() {
        return Some(parts.join(" "));
    }
    ["title", "username"]
        .iter()
        .filter_map(|&key| sender[key].as_str())
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Prefer the name stored at capture time over a renamed account.
pub fn resolve_sender_display_name(
    sender_name: Option<&str>,
    first_name: Option<&str>,
    last_name: Option<&str>,
    username: Option<&str>,
) -> Option<String> {
    let current = format!(
        "{} {}",
        first_name.unwrap_or_default(),
        last_name.unwrap_or_default()
    );
    [sender_name, Some(current.as_str()), username]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_owned)
}

const CHANNEL_MARK: i64 = 1_000_000_000_000;

/// Map a PeerUser, PeerChat or PeerChannel to the signed archive ID.
/// A scalar ID is already marked.
pub fn marked_peer_id(peer: &Value) -> Option<i64> {
    match kind(peer) {
        "PeerUser" => peer["user_id"].as_i64(),
        "PeerChat" => peer["chat_id"].as_i64()?.checked_neg(),
        "PeerChannel" => (-CHANNEL_MARK).checked_sub(peer["channel_id"].as_i64()?),
        _ => peer.as_i64(),
    }
}

pub fn bare_peer_id(chat_id: i64) -> i64 {
    if chat_id < -CHANNEL_MARK {
        -(chat_id + CHANNEL_MARK)
    } else {
        chat_id.abs()
    }
}

/// Return normalized IDs, the number corrected and the number unresolved.
/// Ambiguous matches stay untouched.
pub fn normalize_configured_chat_ids(
    configured: &HashSet<i64>,
    existing: &HashSet<i64>,
) -> (HashSet<i64>, usize, usize) {
    let mut normalized = HashSet::new();
    let (mut corrected, mut unresolved) = (0, 0);
    for &id in configured {
        let bare = bare_peer_id(id);
        let candidates = [Some(bare), Some(-bare), (-CHANNEL_MARK).checked_sub(bare)];
        let mut matches = candidates
            .into_iter()
            .flatten()
            .filter(|i| existing.contains(i));
        if existing.contains(&id) {
            normalized.insert(id);
        } else if bare > 0
            && let (Some(canonical), None) = (matches.next(), matches.next())
        {
            corrected += 1;
            normalized.insert(canonical);
        } else {
            unresolved += 1;
            normalized.insert(id);
        }
    }
    (normalized, corrected, unresolved)
}

pub fn normalize_reaction_emoji(reaction: &Value) -> Option<String> {
    if let Some(emoji) = nonempty(&reaction["emoticon"]) {
        Some(emoji.to_owned())
    } else if let Some(id) = reaction["document_id"].as_i64() {
        Some(format!("custom_{id}"))
    } else {
        kind(reaction).contains("Paid").then(|| "paid".to_owned())
    }
}

/// Only the aggregate counts are authoritative. None means conversion failed
/// and the caller must skip reconciliation. Some([]) clears the old counts.
pub fn extract_reactions(reactions: &Value) -> Option<Vec<Value>> {
    if reactions.is_null() {
        return Some(vec![]);
    }
    let results = reactions.as_object()?.get("results");
    let Some(results) = results.filter(|r| !r.is_null()) else {
        return Some(vec![]);
    };
    let mut out = vec![];
    for entry in results.as_array()? {
        let Some(emoji) = normalize_reaction_emoji(&entry["reaction"]) else {
            continue;
        };
        let count = match &entry["count"] {
            Value::Null => 0,
            Value::String(s) if s.is_empty() => 0,
            Value::String(s) => s.trim().parse::<i64>().ok()?,
            n if n.is_f64() => n.as_f64()? as i64,
            n => n.as_i64()?,
        };
        if count > 0 {
            out.push(json!({"emoji":emoji, "count":count}));
        }
    }
    Some(out)
}

pub const CUSTOM_EMOJI_DIR: &str = "_emoji";

pub fn custom_emoji_reaction_id(emoji: &str) -> Option<i64> {
    let digits = emoji.strip_prefix("custom_")?;
    if digits.len() > 19 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|&id| id > 0)
}

pub fn custom_emoji_ids_from_reactions(observed: &Value) -> HashSet<i64> {
    items(observed)
        .iter()
        .filter_map(|r| custom_emoji_reaction_id(r["emoji"].as_str()?))
        .collect()
}

pub fn custom_emoji_ids_from_entities(entities: &Value) -> HashSet<i64> {
    let parsed = entities.as_str().and_then(|s| serde_json::from_str(s).ok());
    items(parsed.as_ref().unwrap_or(entities))
        .iter()
        .filter(|e| e["type"] == "custom_emoji")
        .filter_map(|e| e["document_id"].as_i64())
        .filter(|&id| id > 0)
        .collect()
}

pub fn custom_emoji_file_name(document_id: i64, mime_type: &str) -> Option<String> {
    let extension = match mime_type.to_ascii_lowercase().as_str() {
        "image/webp" => "webp",
        "application/x-tgsticker" => "tgs",
        "video/webm" => "webm",
        _ => return None,
    };
    (document_id > 0).then(|| format!("{document_id}.{extension}"))
}

/// Suppress all identifiers unless an actual JSON boolean enabled the flag.
pub fn chat_id_for_log(chat_id: &Value, config: &Value) -> String {
    if config["log_chat_titles"] == true
        && let Some(id) = chat_id.as_i64()
    {
        return format!(" (id {id})");
    }
    String::new()
}

pub fn chat_title_for_log(entity: &Value, config: &Value) -> String {
    if config["log_chat_titles"] != true {
        return String::new();
    }
    if kind(entity) == "User" {
        return ": private chat".to_owned();
    }
    let title = entity["title"].as_str().unwrap_or_default();
    let cleaned: String = title
        .nfc()
        .map(|ch| match get_general_category(ch) {
            GeneralCategory::Control
            | GeneralCategory::Format
            | GeneralCategory::LineSeparator
            | GeneralCategory::ParagraphSeparator => ' ',
            _ if ch == '"' => '\'',
            _ => ch,
        })
        .collect();
    let title = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() {
        return ": untitled chat".to_owned();
    }
    if title.chars().nth(64).is_some() {
        let prefix: String = title.chars().take(63).collect();
        return format!(": \"{}…\"", prefix.trim_end());
    }
    format!(": \"{title}\"")
}

/// Filesystem and subprocess errors can include paths or argv. Only pass
/// public diagnostics (e.g. a retry interval) through the detail variant.
pub enum ExceptionDetail<'a> {
    OsError,
    Filename,
    Command,
    Public(&'a str),
}

pub fn describe_exception(name: &str, detail: ExceptionDetail<'_>) -> String {
    match detail {
        ExceptionDetail::Public(message) => format!("{name}: {message}"),
        _ => name.to_owned(),
    }
}
