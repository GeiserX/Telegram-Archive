//! Message extraction and normalization helpers.
//!
//! These mirror the pure (Telethon-free) half of `telegram_archive/message_utils.py`
//! and the JSON shapes the archive stores in `raw_data`. Capture paths in
//! `crate::telegram` convert grammers entities to the same JSON vocabulary, so
//! backup, import, export and the web viewer share one implementation.
//!
//! Everything here takes `serde_json::Value` and never panics on malformed
//! input: a value that does not look like the expected shape yields `None` or
//! an empty result, exactly where Python's `getattr`/`isinstance` guards do.

use std::collections::HashSet;
use std::path::Path;

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::util;

/// Media types that are Telegram message payloads rather than downloadable
/// files. Mirrors `METADATA_ONLY_MEDIA_TYPES`.
pub const METADATA_ONLY_MEDIA_TYPES: &[&str] = &[
    "contact",
    "geo",
    "poll",
    "venue",
    "dice",
    "invoice",
    "story",
    "giveaway",
    "giveaway_results",
    "geo_live",
    "game",
    "unsupported",
];

/// The media types that carry sound: `TRANSCRIBABLE_TYPES` in
/// `transcription_contract.py`.
pub const TRANSCRIBABLE_TYPES: &[&str] = &["voice", "video_note", "audio", "video", "document"];
pub const TRANSCRIBABLE_DOCUMENT_MIME_PREFIXES: &[&str] = &["audio/", "video/"];

/// The metadata-only kinds `backfill-details` re-reads.
pub const PAYLOAD_BACKFILL_TYPES: &[&str] = &["contact", "geo", "geo_live", "poll", "venue"];
/// The metadata-only kinds that carry a map point.
pub const MAP_PREVIEW_TYPES: &[&str] = &["geo", "venue", "geo_live"];
/// The `skip_reason` of a location Telegram serves no map picture for.
pub const MAP_NOT_SERVED_REASON: &str = "map_not_served";

/// `True` when a file name is a map picture's name (`map_<16 hex>.jpg|png`).
pub fn is_map_preview_name(file_name: Option<&str>) -> bool {
    let Some(name) = file_name else {
        return false;
    };
    let Some(stem) = name
        .strip_suffix(".jpg")
        .or_else(|| name.strip_suffix(".png"))
    else {
        return false;
    };
    let Some(hex) = stem.strip_prefix("map_") else {
        return false;
    };
    hex.len() == 16 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// `True` when a stored location payload holds two real coordinates.
pub fn payload_has_point(payload: &Value) -> bool {
    payload.get("lat").and_then(Value::as_f64).is_some()
        && payload.get("long").and_then(Value::as_f64).is_some()
}

/// `True` when a file name is a custom emoji file (`<id>.webp|tgs|webm`).
pub fn is_custom_emoji_file_name(file_name: Option<&str>) -> bool {
    let Some(name) = file_name else {
        return false;
    };
    let Some(stem) = name
        .strip_suffix(".webp")
        .or_else(|| name.strip_suffix(".tgs"))
        .or_else(|| name.strip_suffix(".webm"))
    else {
        return false;
    };
    !stem.is_empty() && stem.len() <= 19 && stem.bytes().all(|byte| byte.is_ascii_digit())
}

/// The `ref` value of an archived chat row.
pub fn chat_ref_from_row(row: &Value) -> Option<String> {
    row.get("ref")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

/// A URL-safe opaque chat reference (the same shape `util` generates).
pub fn new_chat_ref() -> String {
    util::new_chat_ref()
}

/// `custom_emoji` files live under `<media>/_emoji`.
pub const CUSTOM_EMOJI_DIR: &str = "_emoji";
pub const MAX_DOCUMENT_ID: i64 = i64::MAX;

/// Telegram Desktop export chat kinds -> the archive's chat type.
pub fn chat_type_from_export(export_type: &str) -> &'static str {
    match export_type {
        "personal_chat" | "bot_chat" | "saved_messages" => "private",
        "private_group" => "group",
        "private_supergroup" | "public_supergroup" => "supergroup",
        "private_channel" | "public_channel" => "channel",
        _ => "unknown",
    }
}

/// Telegram Desktop export `media_type` -> the archive's media type.
pub fn media_type_from_export(supplied: &str) -> &'static str {
    match supplied {
        "animation" => "animation",
        "video_file" => "video",
        "video_message" => "video_note",
        "voice_message" => "voice",
        "audio_file" => "audio",
        "sticker" => "sticker",
        _ => "document",
    }
}

/// `True` when a media type is a metadata-only payload (no file behind it).
pub fn is_metadata_only_media_type(media_type: &str) -> bool {
    METADATA_ONLY_MEDIA_TYPES.contains(&media_type)
}

/// `True` when a media of `media_type`/`mime_type` is transcribable.
///
/// Mirrors `transcription_contract.is_transcribable`: a transcribable name
/// alone is not enough, and a `document` needs an audio or video MIME type.
pub fn is_transcribable(media_type: Option<&str>, mime_type: Option<&str>) -> bool {
    let Some(media_type) = media_type else {
        return false;
    };
    if !TRANSCRIBABLE_TYPES.contains(&media_type) {
        return false;
    }
    if media_type == "document" {
        let Some(mime) = mime_type else {
            return false;
        };
        let mime = mime.to_ascii_lowercase();
        return TRANSCRIBABLE_DOCUMENT_MIME_PREFIXES
            .iter()
            .any(|prefix| mime.starts_with(prefix));
    }
    true
}

/// `datetime.now(UTC).replace(tzinfo=None)`, the archive's naive UTC clock.
pub fn utcnow_naive() -> NaiveDateTime {
    util::now_naive()
}

/// Parse an ISO-8601 timestamp (with a `T` or a space, `Z` or an offset) into
/// naive UTC. A bare date is its midnight. Returns `None` where Python raises
/// `ValueError`.
pub fn parse_utc_timestamp(value: &str) -> Option<NaiveDateTime> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let value = if let Some(rest) = value.strip_suffix('Z') {
        format!("{rest}+00:00")
    } else {
        value.to_string()
    };
    for fmt in [
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%d %H:%M%:z",
    ] {
        if let Ok(dt) = DateTime::parse_from_str(&value, fmt) {
            return Some(dt.naive_utc());
        }
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(&value) {
        return Some(dt.naive_utc());
    }
    // No offset: the wall clock is already UTC, matching `fromisoformat`.
    util::parse_naive(value.trim_end_matches('Z'))
}

fn value_as_i64(value: &Value) -> Option<i64> {
    if let Some(number) = value.as_i64() {
        return Some(number);
    }
    if let Some(number) = value.as_u64() {
        return i64::try_from(number).ok();
    }
    value
        .as_str()
        .and_then(|text| text.trim().parse::<i64>().ok())
}

fn value_as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn value_as_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => number.as_i64().map(|n| n != 0),
        _ => None,
    }
}

#[allow(dead_code)]
fn json_text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .filter(|text| !text.trim().is_empty())
}

/// Flatten a Telegram Desktop export text field (`str` or an array of objects).
pub fn flatten_text(text_field: &Value) -> String {
    match text_field {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(parts) => {
            let mut out = String::new();
            for part in parts {
                match part {
                    Value::String(text) => out.push_str(text),
                    Value::Object(map) => {
                        if let Some(text) = map.get("text").and_then(Value::as_str) {
                            out.push_str(text);
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        Value::Object(map) => map
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        other => other.to_string(),
    }
}

/// Parse Telegram Desktop's `date_unixtime`/`date` fields.
pub fn parse_export_date(msg: &Value) -> Option<NaiveDateTime> {
    if let Some(raw) = msg.get("date_unixtime") {
        if let Some(seconds) = value_as_i64(raw) {
            if let Some(dt) = Utc.timestamp_opt(seconds, 0).single() {
                return Some(dt.naive_utc());
            }
        }
    }
    msg.get("date")
        .and_then(Value::as_str)
        .and_then(parse_utc_timestamp)
}

/// Parse Telegram Desktop's `edited_unixtime`/`edited` fields.
pub fn parse_export_edited_date(msg: &Value) -> Option<NaiveDateTime> {
    if let Some(raw) = msg.get("edited_unixtime") {
        if let Some(seconds) = value_as_i64(raw) {
            if let Some(dt) = Utc.timestamp_opt(seconds, 0).single() {
                return Some(dt.naive_utc());
            }
        }
    }
    msg.get("edited")
        .and_then(Value::as_str)
        .and_then(parse_utc_timestamp)
}

/// Parse Telegram Desktop's `from_id` string (`user123`, `channel123`,
/// `group123`) into a marked numeric id.
pub fn parse_export_from_id(from_id: Option<&str>) -> Option<i64> {
    let from_id = from_id?;
    for prefix in ["user", "channel", "group"] {
        if let Some(rest) = from_id.strip_prefix(prefix) {
            let raw = rest.parse::<i64>().ok()?;
            return match prefix {
                "channel" => raw
                    .checked_add(1_000_000_000_000)
                    .and_then(|id| id.checked_neg()),
                "group" => raw.checked_neg(),
                _ => Some(raw),
            };
        }
    }
    None
}

/// Derive the archive's marked chat id from a Telegram Desktop export.
pub fn derive_export_chat_id(export_id: i64, export_type: &str) -> i64 {
    match export_type {
        "personal_chat" | "bot_chat" | "saved_messages" => export_id,
        "private_group" => -export_id,
        "private_supergroup" | "public_supergroup" | "private_channel" | "public_channel" => {
            export_id
                .checked_add(1_000_000_000_000)
                .and_then(|id| id.checked_neg())
                .unwrap_or(export_id)
        }
        _ => export_id,
    }
}

/// Capture-time display name of a sender JSON object.
pub fn sender_display_name(sender: Option<&Value>) -> Option<String> {
    let sender = sender?;
    let mut parts = Vec::new();
    for key in ["first_name", "last_name"] {
        if let Some(value) = sender.get(key).and_then(Value::as_str) {
            let value = value.trim();
            if !value.is_empty() {
                parts.push(value.to_string());
            }
        }
    }
    if !parts.is_empty() {
        return Some(parts.join(" "));
    }
    for key in ["title", "username"] {
        if let Some(value) = sender.get(key).and_then(Value::as_str) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }
    None
}

/// Resolve a stored row's sender to a display name (snapshot, names, username).
pub fn resolve_sender_display_name(
    sender_name: Option<&str>,
    first_name: Option<&str>,
    last_name: Option<&str>,
    username: Option<&str>,
) -> Option<String> {
    let joined = format!("{} {}", first_name.unwrap_or(""), last_name.unwrap_or(""));
    for value in [sender_name, Some(joined.as_str()), username]
        .into_iter()
        .flatten()
    {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

/// A chat row's display name: title, then first/last name, then username.
pub fn chat_display_name(row: &Value) -> Option<String> {
    for key in ["title", "first_name"] {
        if let Some(value) = row.get(key).and_then(Value::as_str) {
            if !value.trim().is_empty() {
                if key == "first_name" {
                    let last = row.get("last_name").and_then(Value::as_str).unwrap_or("");
                    let joined = format!("{} {}", value.trim(), last.trim());
                    return Some(joined.trim().to_string());
                }
                return Some(value.trim().to_string());
            }
        }
    }
    row.get("username")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// The media type the archive stores for a Telegram media JSON object.
///
/// Accepts Telethon's `to_dict()` vocabulary (`"_": "MessageMediaPhoto"`) and
/// the structural shape (`photo`, `document.attributes`, ...). Returns `None`
/// when there is nothing worth recording, matching `classify_media_type`.
pub fn classify_media_type_json(media: &Value) -> Option<String> {
    if media.is_null() {
        return None;
    }
    let class_name = media
        .get("_")
        .or_else(|| media.get("class"))
        .or_else(|| media.get("__class__"))
        .and_then(Value::as_str)
        .map(str::to_string);

    if let Some(name) = &class_name {
        let simple = simple_class_name(name);
        if simple == "MessageMediaPhoto" {
            return Some("photo".to_string());
        }
        if simple == "MessageMediaWebPage" {
            return webpage_media_type(media);
        }
        if let Some(kind) = extended_media_type(&simple) {
            return Some(kind.to_string());
        }
        if simple == "MessageMediaDocument" {
            return classify_document(media);
        }
        if simple == "MessageMediaContact" {
            return Some("contact".to_string());
        }
        if simple == "MessageMediaGeo" {
            return Some("geo".to_string());
        }
        if simple == "MessageMediaPoll" {
            return Some("poll".to_string());
        }
    }

    // No class name: decide from the payload's own shape.
    if media.get("document").map(Value::is_object).unwrap_or(false) {
        return classify_document(media);
    }
    if media.get("photo").map(Value::is_object).unwrap_or(false) {
        return Some("photo".to_string());
    }
    if media.get("webpage").map(Value::is_object).unwrap_or(false) {
        return webpage_media_type(media);
    }
    if media.get("contact").is_some() || media.get("phone_number").is_some() {
        return Some("contact".to_string());
    }
    if media.get("poll").map(Value::is_object).unwrap_or(false) {
        return Some("poll".to_string());
    }
    if media.get("geo").map(Value::is_object).unwrap_or(false) {
        return Some("geo".to_string());
    }
    None
}

fn simple_class_name(name: &str) -> String {
    // Telethon `to_dict` uses "MessageMediaPhoto"; some serializers lowercase
    // the first letter or use snake case. Normalize to the class shape for the
    // few names we match.
    let name = name.rsplit('.').next().unwrap_or(name);
    let mut normalized = String::new();
    let mut upper_next = true;
    for ch in name.chars() {
        if ch == '_' || ch == '-' {
            upper_next = true;
            continue;
        }
        if upper_next {
            normalized.extend(ch.to_uppercase());
            upper_next = false;
        } else {
            normalized.push(ch);
        }
    }
    normalized
}

fn classify_document(media: &Value) -> Option<String> {
    let document = media.get("document")?;
    if !document.is_object() {
        return None;
    }
    let attributes = document.get("attributes")?.as_array()?;
    for attribute in attributes {
        let name = attribute
            .get("_")
            .or_else(|| attribute.get("class"))
            .or_else(|| attribute.get("__class__"))
            .and_then(Value::as_str)
            .map(simple_class_name)
            .unwrap_or_default();
        if name == "DocumentAttributeSticker" {
            return Some("sticker".to_string());
        }
    }
    let mut animated = false;
    for attribute in attributes {
        let name = attribute
            .get("_")
            .or_else(|| attribute.get("class"))
            .or_else(|| attribute.get("__class__"))
            .and_then(Value::as_str)
            .map(simple_class_name)
            .unwrap_or_default();
        if name.contains("Animated") {
            animated = true;
        }
        if name.contains("Video") {
            if value_as_bool(attribute.get("round_message").unwrap_or(&Value::Null)) == Some(true) {
                return Some("video_note".to_string());
            }
            return Some(if animated { "animation" } else { "video" }.to_string());
        }
        if name.contains("Audio") {
            if value_as_bool(attribute.get("voice").unwrap_or(&Value::Null)) == Some(true) {
                return Some("voice".to_string());
            }
            return Some("audio".to_string());
        }
    }
    if animated {
        return Some("animation".to_string());
    }
    Some("document".to_string())
}

fn webpage_media_type(media: &Value) -> Option<String> {
    let webpage = media.get("webpage")?;
    if webpage.is_null() {
        return None;
    }
    let has_preview = webpage.get("photo").map(Value::is_object).unwrap_or(false)
        || webpage
            .get("document")
            .map(Value::is_object)
            .unwrap_or(false);
    if has_preview {
        Some("webpage".to_string())
    } else {
        None
    }
}

fn extended_media_type(simple: &str) -> Option<&'static str> {
    match simple {
        "MessageMediaVenue" => Some("venue"),
        "MessageMediaDice" => Some("dice"),
        "MessageMediaInvoice" => Some("invoice"),
        "MessageMediaStory" => Some("story"),
        "MessageMediaGiveaway" => Some("giveaway"),
        "MessageMediaGiveawayResults" => Some("giveaway_results"),
        "MessageMediaGeoLive" => Some("geo_live"),
        "MessageMediaGame" => Some("game"),
        "MessageMediaUnsupported" => Some("unsupported"),
        _ => None,
    }
}

/// The media kind implied by a stored `raw_data` object (metadata payloads).
pub fn media_type_from_raw_data(raw_data: &Value) -> Option<String> {
    if !raw_data.is_object() {
        return None;
    }
    for kind in [
        "geo_live",
        "venue",
        "poll",
        "contact",
        "geo",
        "dice",
        "invoice",
        "story",
        "giveaway_results",
        "giveaway",
        "game",
        "unsupported",
        "webpage",
    ] {
        if raw_data.get(kind).is_some() {
            return Some(kind.to_string());
        }
    }
    raw_data
        .get("media_type")
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

/// The five media columns `extract_media_attributes` guarantees.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaAttributes {
    pub file_size: Option<i64>,
    pub mime_type: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration: Option<i64>,
}

fn photo_size_bytes(size: &Value) -> i64 {
    if let Some(value) = value_as_i64(size.get("size").unwrap_or(&Value::Null)) {
        if value != 0 {
            return value;
        }
    }
    if let Some(sizes) = size.get("sizes").and_then(Value::as_array) {
        let largest = sizes
            .iter()
            .filter_map(value_as_i64)
            .filter(|value| *value > 0)
            .max();
        if let Some(value) = largest {
            return value;
        }
    }
    0
}

/// Size/mime/dimensions/duration from a Telegram media JSON object.
pub fn extract_media_attributes(media: &Value) -> MediaAttributes {
    let mut attributes = MediaAttributes::default();
    if let Some(document) = media.get("document").filter(|value| value.is_object()) {
        attributes.file_size = value_as_i64(document.get("size").unwrap_or(&Value::Null));
        attributes.mime_type = document
            .get("mime_type")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        if let Some(entries) = document.get("attributes").and_then(Value::as_array) {
            for attribute in entries {
                if let Some(width) = value_as_i64(attribute.get("w").unwrap_or(&Value::Null)) {
                    attributes.width = Some(width);
                }
                if let Some(height) = value_as_i64(attribute.get("h").unwrap_or(&Value::Null)) {
                    attributes.height = Some(height);
                }
                if let Some(duration) =
                    value_as_f64(attribute.get("duration").unwrap_or(&Value::Null))
                {
                    attributes.duration = Some(duration.round() as i64);
                }
            }
        }
    } else if let Some(photo) = media.get("photo").filter(|value| value.is_object()) {
        if let Some(sizes) = photo.get("sizes").and_then(Value::as_array) {
            if let Some(largest) = sizes.iter().max_by_key(|size| photo_size_bytes(size)) {
                let bytes = photo_size_bytes(largest);
                attributes.file_size = if bytes > 0 { Some(bytes) } else { None };
                attributes.width = value_as_i64(largest.get("w").unwrap_or(&Value::Null));
                attributes.height = value_as_i64(largest.get("h").unwrap_or(&Value::Null));
            }
        }
    }
    if let Some(duration) = media
        .get("duration")
        .and_then(value_as_f64)
        .map(|value| value.round() as i64)
    {
        if attributes.duration.is_none() {
            attributes.duration = Some(duration);
        }
    }
    attributes
}

/// `MessageActionXxx` -> `xxx` snake case tag (acronyms split letter by letter).
pub fn service_action_type(action_name: &str) -> String {
    let name = action_name
        .strip_prefix("MessageAction")
        .unwrap_or(action_name);
    let mut out = String::with_capacity(name.len() + 4);
    for (index, ch) in name.chars().enumerate() {
        if index > 0 && ch.is_uppercase() {
            out.push('_');
        }
        out.extend(ch.to_lowercase());
    }
    out
}

/// Human-readable text for a service action, keyed on its ClassName or tag.
pub fn service_message_text(
    action: &str,
    actor_name: Option<&str>,
    title: Option<&str>,
    affected_left: bool,
    affected_joined_self: bool,
) -> Option<String> {
    let tag = if action.starts_with("MessageAction") {
        service_action_type(action)
    } else {
        action.to_string()
    };
    let who = actor_name
        .filter(|name| !name.is_empty())
        .unwrap_or("Someone");
    let title = title.unwrap_or("None");
    match tag.as_str() {
        "chat_joined_by_link" => Some(format!("{who} joined the group via invite link")),
        "chat_joined_by_request" => Some(format!("{who} joined the group")),
        "chat_add_user" => {
            if affected_joined_self {
                Some(format!("{who} joined the group"))
            } else {
                Some(format!("{who} was added to the group"))
            }
        }
        "chat_delete_user" => {
            if affected_left {
                Some(format!("{who} left the group"))
            } else {
                Some(format!("{who} was removed from the group"))
            }
        }
        "chat_edit_title" => Some(format!("{who} changed the group name to \"{title}\"")),
        "chat_edit_photo" => Some(format!("{who} changed the group photo")),
        "chat_delete_photo" => Some(format!("{who} removed the group photo")),
        "chat_create" => Some(format!("{who} created the group \"{title}\"")),
        "channel_create" => Some(format!("{who} created the channel \"{title}\"")),
        _ => None,
    }
}

/// `TextWithEntities` or a plain string as text.
pub fn text_with_entities_to_string(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Object(map) => map
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        other => other.to_string(),
    }
}

/// One reaction aggregate entry, `{emoji, count}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReactionCount {
    pub emoji: String,
    pub count: i64,
}

/// Normalize a Telegram reaction JSON to the archive's storage string.
pub fn normalize_reaction_emoji(reaction: &Value) -> Option<String> {
    match reaction {
        Value::Null => None,
        Value::String(text) => Some(text.clone()).filter(|value| !value.is_empty()),
        Value::Object(map) => {
            if let Some(emoticon) = map.get("emoticon").and_then(Value::as_str) {
                if !emoticon.is_empty() {
                    return Some(emoticon.to_string());
                }
            }
            if let Some(document_id) = map.get("document_id").and_then(value_as_i64) {
                return Some(format!("custom_{document_id}"));
            }
            let class = map
                .get("_")
                .or_else(|| map.get("class"))
                .or_else(|| map.get("__class__"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if class.contains("Paid") {
                return Some("paid".to_string());
            }
            None
        }
        _ => None,
    }
}

/// The per-emoji aggregate of a `MessageReactions` JSON.
///
/// `None` means extraction failed (callers must skip reconciliation); an
/// empty list is an authoritative empty snapshot.
pub fn extract_reactions(message_reactions: &Value) -> Option<Vec<ReactionCount>> {
    if message_reactions.is_null() {
        return Some(Vec::new());
    }
    let results = match message_reactions.get("results") {
        None | Some(Value::Null) => return Some(Vec::new()),
        Some(Value::Array(results)) => results,
        Some(_) => return None,
    };
    let mut out = Vec::new();
    for entry in results {
        let object = entry.as_object()?;
        let Some(emoji) = normalize_reaction_emoji(object.get("reaction").unwrap_or(&Value::Null))
        else {
            continue;
        };
        let Some(count) = value_as_i64(object.get("count").unwrap_or(&Value::Null)) else {
            continue;
        };
        if count <= 0 {
            continue;
        }
        out.push(ReactionCount { emoji, count });
    }
    Some(out)
}

/// A positive 64-bit document id.
pub fn document_id(value: &Value) -> Option<i64> {
    let id = value_as_i64(value)?;
    if (1..=MAX_DOCUMENT_ID).contains(&id) {
        Some(id)
    } else {
        None
    }
}

/// The document id of a stored `custom_<id>` reaction.
pub fn custom_emoji_reaction_id(emoji: &str) -> Option<i64> {
    let rest = emoji.strip_prefix("custom_")?;
    if rest.is_empty() || !rest.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let id = rest.parse::<i64>().ok()?;
    if id > 0 { Some(id) } else { None }
}

/// The custom emoji ids of a reaction snapshot (`[{emoji, count}]`).
pub fn custom_emoji_ids_from_reactions(observed: &Value) -> HashSet<i64> {
    let mut ids = HashSet::new();
    if let Some(entries) = observed.as_array() {
        for entry in entries {
            if let Some(emoji) = entry.get("emoji").and_then(Value::as_str) {
                if let Some(id) = custom_emoji_reaction_id(emoji) {
                    ids.insert(id);
                }
            }
        }
    }
    ids
}

/// Parse a stored entities value (list or JSON text) into its objects.
pub fn parse_entities(value: &Value) -> Option<Vec<Value>> {
    let owned;
    let entities = if let Value::String(text) = value {
        match serde_json::from_str::<Value>(text) {
            Ok(parsed) => {
                owned = parsed;
                owned.as_array()?
            }
            Err(_) => return None,
        }
    } else {
        value.as_array()?
    };
    Some(entities.clone())
}

/// The custom emoji ids of stored entities.
pub fn custom_emoji_ids_from_entities(entities: &Value) -> HashSet<i64> {
    let mut ids = HashSet::new();
    let Some(entries) = parse_entities(entities) else {
        return ids;
    };
    for entity in entries {
        if entity.get("type").and_then(Value::as_str) != Some("custom_emoji") {
            continue;
        }
        if let Some(id) = entity.get("document_id").and_then(document_id) {
            ids.insert(id);
        }
    }
    ids
}

const CUSTOM_EMOJI_EXTENSIONS: &[(&str, &str)] = &[
    ("image/webp", ".webp"),
    ("application/x-tgsticker", ".tgs"),
    ("video/webm", ".webm"),
];

/// `<id>.webp|.tgs|.webm` for a kind the viewer draws, else `None`.
pub fn custom_emoji_file_name(document_id: i64, mime_type: Option<&str>) -> Option<String> {
    if document_id <= 0 {
        return None;
    }
    let mime = mime_type?.to_ascii_lowercase();
    let extension = CUSTOM_EMOJI_EXTENSIONS
        .iter()
        .find(|(kind, _)| *kind == mime.as_str())
        .map(|(_, extension)| *extension)?;
    Some(format!("{document_id}{extension}"))
}

/// Formatting entities from `raw_data.entities`, validated into the stored shape.
pub fn entities_from_raw_data(raw_data: &Value) -> Option<Vec<Value>> {
    let value = raw_data.get("entities")?;
    let entries = parse_entities(value)?;
    let mut serialized = Vec::new();
    for entity in entries {
        let Some(object) = entity.as_object() else {
            continue;
        };
        let Some(entity_type) = object.get("type").and_then(Value::as_str) else {
            continue;
        };
        if entity_type.is_empty() {
            continue;
        }
        let offset = object.get("offset").and_then(value_as_i64);
        let length = object.get("length").and_then(value_as_i64);
        let (Some(offset), Some(length)) = (offset, length) else {
            continue;
        };
        if offset < 0 || length <= 0 {
            continue;
        }
        let mut record = Map::new();
        record.insert("type".to_string(), Value::String(entity_type.to_string()));
        record.insert("offset".to_string(), Value::from(offset));
        record.insert("length".to_string(), Value::from(length));
        for key in ["url", "language"] {
            if let Some(value) = object.get(key).and_then(Value::as_str) {
                if !value.is_empty() {
                    record.insert(key.to_string(), Value::String(value.to_string()));
                }
            }
        }
        for key in ["user_id", "document_id"] {
            if let Some(value) = object.get(key).and_then(value_as_i64) {
                record.insert(key.to_string(), Value::from(value));
            }
        }
        if value_as_bool(object.get("collapsed").unwrap_or(&Value::Null)) == Some(true) {
            record.insert("collapsed".to_string(), Value::Bool(true));
        }
        serialized.push(Value::Object(record));
    }
    if serialized.is_empty() {
        None
    } else {
        Some(serialized)
    }
}

/// The entities of a message JSON, from its own `entities` field or `raw_data`.
pub fn message_entities(message: &Value) -> Option<Vec<Value>> {
    if let Some(entities) = message.get("entities") {
        if let Some(parsed) = entities_from_raw_data(&serde_json::json!({ "entities": entities })) {
            return Some(parsed);
        }
    }
    message.get("raw_data").and_then(entities_from_raw_data)
}

/// A message's raw text: `raw_text`, `message`, then `text` (flattened).
pub fn message_plain_text(message: &Value) -> String {
    for key in ["raw_text", "message"] {
        if let Some(text) = message.get(key).and_then(Value::as_str) {
            if !text.is_empty() {
                return text.to_string();
            }
        }
    }
    if let Some(text) = message.get("text") {
        match text {
            Value::String(text) => return text.clone(),
            Value::Array(_) => return flatten_text(text),
            _ => {}
        }
    }
    if let Some(raw_data) = message.get("raw_data") {
        if let Some(text) = raw_data.get("text").and_then(Value::as_str) {
            return text.to_string();
        }
    }
    String::new()
}

/// The reply/topic id a forum message belongs to.
pub fn extract_topic_id(message: &Value) -> Option<i64> {
    let action_class = message
        .get("action")
        .and_then(|action| {
            action
                .get("_")
                .or_else(|| action.get("class"))
                .or_else(|| action.get("type"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    if action_class == "MessageActionTopicCreate" || action_class == "topic_create" {
        return message.get("id").and_then(value_as_i64);
    }
    if let Some(raw_data) = message.get("raw_data") {
        if let Some(action_type) = raw_data.get("action_type").and_then(Value::as_str) {
            if action_type == "topic_create" {
                return message.get("id").and_then(value_as_i64);
            }
        }
    }
    let reply = message
        .get("reply_to")
        .or_else(|| message.get("raw_data").and_then(|raw| raw.get("reply_to")));
    if let Some(reply) = reply {
        if value_as_bool(reply.get("forum_topic").unwrap_or(&Value::Null)) != Some(true) {
            return None;
        }
        if let Some(topic) = reply.get("reply_to_top_id").and_then(value_as_i64) {
            return Some(topic);
        }
        return reply.get("reply_to_msg_id").and_then(value_as_i64);
    }
    // A row already flattened by capture carries the ids at the top level.
    if let Some(topic) = message.get("reply_to_top_id").and_then(value_as_i64) {
        return Some(topic);
    }
    None
}

/// Convert a Telethon `Peer` JSON to the marked numeric id.
pub fn peer_id_from_json(peer: &Value) -> Option<i64> {
    match peer {
        Value::Number(_) | Value::String(_) => value_as_i64(peer),
        Value::Object(map) => {
            let class = map
                .get("_")
                .or_else(|| map.get("class"))
                .or_else(|| map.get("__class__"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(channel) = map.get("channel_id").and_then(value_as_i64) {
                return channel
                    .checked_add(1_000_000_000_000)
                    .and_then(|id| id.checked_neg());
            }
            if let Some(chat) = map.get("chat_id").and_then(value_as_i64) {
                return chat.checked_neg();
            }
            if let Some(user) = map.get("user_id").and_then(value_as_i64) {
                return Some(user);
            }
            if class.contains("Channel") {
                return map
                    .get("id")
                    .and_then(value_as_i64)
                    .and_then(|id| id.checked_add(1_000_000_000_000))
                    .and_then(|id| id.checked_neg());
            }
            if class.contains("Chat") {
                return map
                    .get("id")
                    .and_then(value_as_i64)
                    .and_then(|id| id.checked_neg());
            }
            map.get("id").and_then(value_as_i64)
        }
        _ => None,
    }
}

/// The forwarded message's origin pointer `{chat_id, message_id}`.
pub fn extract_forward_origin(message: &Value) -> Option<(i64, i64)> {
    let fwd = message.get("fwd_from").or_else(|| {
        message
            .get("raw_data")
            .and_then(|raw| raw.get("forward_origin"))
    })?;
    if let Some(origin) = fwd.get("chat_id").and_then(value_as_i64) {
        if let Some(message_id) = fwd.get("message_id").and_then(value_as_i64) {
            return Some((origin, message_id));
        }
    }
    if let Some(channel_post) = fwd.get("channel_post").and_then(value_as_i64) {
        if channel_post > 0 {
            if let Some(from_id) = fwd.get("from_id").and_then(peer_id_from_json) {
                return Some((from_id, channel_post));
            }
        }
    }
    if let Some(saved_msg_id) = fwd.get("saved_from_msg_id").and_then(value_as_i64) {
        if saved_msg_id > 0 {
            if let Some(peer) = fwd.get("saved_from_peer").and_then(peer_id_from_json) {
                return Some((peer, saved_msg_id));
            }
        }
    }
    None
}

/// The sender id of a forwarded message (`fwd_from.from_id`), marked.
pub fn extract_forward_from_id(message: &Value) -> Option<i64> {
    message
        .get("fwd_from")
        .and_then(|fwd| fwd.get("from_id"))
        .and_then(peer_id_from_json)
}

/// `message.rich_message` JSON when the wire text is empty, else `None`.
pub fn rich_message_of(message: &Value) -> Option<&Value> {
    for key in ["raw_text", "message"] {
        if let Some(text) = message.get(key).and_then(Value::as_str) {
            if !text.is_empty() {
                return None;
            }
        }
    }
    let rich = message.get("rich_message").or_else(|| {
        message
            .get("raw_data")
            .and_then(|raw| raw.get("rich_message"))
    })?;
    let class = rich
        .get("_")
        .or_else(|| rich.get("class"))
        .and_then(Value::as_str)
        .unwrap_or("RichMessage");
    if class != "RichMessage" {
        return None;
    }
    if rich.get("blocks").and_then(Value::as_array).is_some() {
        Some(rich)
    } else {
        None
    }
}

/// Capture-time web preview fields of a `MessageMediaWebPage`.
pub fn extract_webpage_preview(media: &Value) -> Option<Value> {
    let class = media
        .get("_")
        .or_else(|| media.get("class"))
        .and_then(Value::as_str)?;
    if class != "MessageMediaWebPage" {
        return None;
    }
    let webpage = media.get("webpage")?;
    let webpage_class = webpage
        .get("_")
        .and_then(Value::as_str)
        .unwrap_or("WebPage");
    if webpage_class != "WebPage" {
        return None;
    }
    let mut preview = Map::new();
    for field in ["url", "display_url", "site_name", "title", "description"] {
        if let Some(value) = webpage.get(field).and_then(Value::as_str) {
            if !value.is_empty() {
                preview.insert(field.to_string(), Value::String(value.to_string()));
            }
        }
    }
    if preview.is_empty() {
        None
    } else {
        Some(Value::Object(preview))
    }
}

/// `True` when a URL points at a YouTube watch page.
pub fn is_youtube_url(url: Option<&str>) -> bool {
    const HOSTS: &[&str] = &[
        "youtube.com",
        "youtu.be",
        "youtube-nocookie.com",
        "youtubekids.com",
    ];
    let Some(url) = url.filter(|value| !value.is_empty()) else {
        return false;
    };
    let parsed = url::Url::parse(url).or_else(|_| url::Url::parse(&format!("https://{url}")));
    let Ok(parsed) = parsed else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    HOSTS
        .iter()
        .any(|candidate| host == *candidate || host.ends_with(&format!(".{candidate}")))
}

/// The Telegram file id an archived media row holds, from its column or name.
pub fn stored_media_file_id(
    telegram_file_id: Option<&str>,
    file_name: Option<&str>,
) -> Option<String> {
    if let Some(id) = telegram_file_id.filter(|value| !value.is_empty()) {
        return Some(id.to_string());
    }
    let name = file_name?;
    let bytes = name.as_bytes();
    let start = if bytes.first() == Some(&b'-') { 1 } else { 0 };
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    let digits = end.saturating_sub(start);
    if !(15..=20).contains(&digits) {
        return None;
    }
    let separator = bytes.get(end).copied();
    if separator != Some(b'_') && separator != Some(b'.') {
        return None;
    }
    Some(name[..end].to_string())
}

/// Strip the storage prefix from a media basename for display/download.
pub fn media_display_filename(stored_name: &str) -> String {
    let strip_import = || -> Option<String> {
        let rest = stored_name.strip_prefix("import_")?;
        let (chat, rest) = rest.split_once('_')?;
        if !chat
            .trim_start_matches('-')
            .bytes()
            .all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let (message, name) = rest.split_once('_')?;
        if !message.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(name.to_string())
    };
    if let Some(name) = strip_import() {
        return if name.is_empty() {
            stored_name.to_string()
        } else {
            name
        };
    }
    let bytes = stored_name.as_bytes();
    let mut end = 0;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end > 0 && bytes.get(end) == Some(&b'_') && end + 1 < bytes.len() {
        return stored_name[end + 1..].to_string();
    }
    stored_name.to_string()
}

/// Job ids or message ids that hold a wiki-style `"<number>"` string.
pub fn numeric_string(value: &Value) -> Option<i64> {
    match value {
        Value::Number(_) => value.as_i64(),
        Value::String(text) => text.parse::<i64>().ok(),
        _ => None,
    }
}

/// `message_plain_text` for a database message row (`text` column first).
pub fn message_row_text(row: &Value) -> String {
    row.get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

/// JSON-safe copy of a value with `access_hash` keys removed (`_json_safe`).
pub fn json_without_access_hash(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                if key == "access_hash" {
                    continue;
                }
                out.insert(key.clone(), json_without_access_hash(item));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(json_without_access_hash).collect()),
        other => other.clone(),
    }
}

/// Python-name alias for `parse_export_date`.
pub fn parse_date(msg: &Value) -> Option<NaiveDateTime> {
    parse_export_date(msg)
}

/// Python-name alias for `parse_export_edited_date`.
pub fn parse_edited_date(msg: &Value) -> Option<NaiveDateTime> {
    parse_export_edited_date(msg)
}

/// Python-name alias for `derive_export_chat_id`.
pub fn derive_chat_id(export_id: i64, export_type: &str) -> i64 {
    derive_export_chat_id(export_id, export_type)
}

/// The media half of `fallback_media_filename`, shared with `crate::media`.
pub fn fallback_media_filename(
    telegram_file_id: Option<&str>,
    media_type: &str,
    mime_type: Option<&str>,
    message_id: Option<i64>,
) -> String {
    crate::media::fallback_media_filename(telegram_file_id, media_type, mime_type, message_id)
}

/// `(media type, relative path, original filename)` of a Telegram Desktop export.
pub fn detect_export_media(msg: &Value) -> (Option<String>, Option<String>, Option<String>) {
    if let Some(photo) = msg
        .get("photo")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        let name = Path::new(photo)
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or(photo)
            .to_string();
        return (
            Some("photo".to_string()),
            Some(photo.to_string()),
            Some(name),
        );
    }
    if let Some(file) = msg
        .get("file")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        let supplied = msg
            .get("file_name")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        let name = supplied.map(ToString::to_string).unwrap_or_else(|| {
            Path::new(file)
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or(file)
                .to_string()
        });
        let supplied_type = msg.get("media_type").and_then(Value::as_str).unwrap_or("");
        let media_type = if supplied_type.is_empty() {
            "document".to_string()
        } else {
            media_type_from_export(supplied_type).to_string()
        };
        return (Some(media_type), Some(file.to_string()), Some(name));
    }
    (None, None, None)
}

/// The forwarded origin pointer as `{chat_id, message_id}`.
pub fn extract_forward_origin_value(message: &Value) -> Option<Value> {
    extract_forward_origin(message).map(
        |(chat_id, message_id)| serde_json::json!({ "chat_id": chat_id, "message_id": message_id }),
    )
}

/// Custom emoji ids held by a `raw_data` object (entities and reactions).
pub fn custom_emoji_ids_from_raw_data(raw_data: &Value) -> HashSet<i64> {
    let mut ids = HashSet::new();
    if let Some(entities) = raw_data.get("entities") {
        ids.extend(custom_emoji_ids_from_entities(entities));
    }
    if let Some(reactions) = raw_data.get("reactions") {
        ids.extend(custom_emoji_ids_from_reactions(reactions));
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn flatten_matches_export_shapes() {
        assert_eq!(flatten_text(&json!("hi")), "hi");
        assert_eq!(
            flatten_text(
                &json!([{"type": "plain", "text": "Hello "}, {"type": "bold", "text": "world"}])
            ),
            "Hello world"
        );
        assert_eq!(flatten_text(&Value::Null), "");
    }

    #[test]
    fn timestamp_offsets_convert_to_utc() {
        assert_eq!(
            parse_utc_timestamp("2024-01-01T12:00:00+02:00").map(|dt| util::format_naive(&dt)),
            Some("2024-01-01T10:00:00".to_string())
        );
        assert_eq!(
            parse_utc_timestamp("2024-01-01 12:00:00").map(|dt| util::format_naive(&dt)),
            Some("2024-01-01T12:00:00".to_string())
        );
    }

    #[test]
    fn media_classification_covers_document_kinds() {
        let video = json!({
            "_": "MessageMediaDocument",
            "document": {"attributes": [{"_": "DocumentAttributeVideo", "round_message": true}]}
        });
        assert_eq!(
            classify_media_type_json(&video),
            Some("video_note".to_string())
        );
        let voice = json!({
            "_": "MessageMediaDocument",
            "document": {"attributes": [{"_": "DocumentAttributeAudio", "voice": true}]}
        });
        assert_eq!(classify_media_type_json(&voice), Some("voice".to_string()));
        let sticker = json!({
            "_": "MessageMediaDocument",
            "document": {"attributes": [{"_": "DocumentAttributeSticker"}, {"_": "DocumentAttributeVideo"}]}
        });
        assert_eq!(
            classify_media_type_json(&sticker),
            Some("sticker".to_string())
        );
    }

    #[test]
    fn service_action_vocabulary_matches() {
        assert_eq!(
            service_action_type("MessageActionTopicCreate"),
            "topic_create"
        );
        assert_eq!(
            service_action_type("MessageActionSetMessagesTTL"),
            "set_messages_t_t_l"
        );
        assert_eq!(
            service_message_text(
                "MessageActionChatEditTitle",
                Some("Ana"),
                Some("Team"),
                false,
                false
            ),
            Some("Ana changed the group name to \"Team\"".to_string())
        );
    }

    #[test]
    fn reactions_are_normalized() {
        let snapshot = json!({"results": [
            {"reaction": {"emoticon": "👍"}, "count": 2},
            {"reaction": {"document_id": 42}, "count": 1}
        ]});
        let parsed = extract_reactions(&snapshot).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[1].emoji, "custom_42");
        assert_eq!(custom_emoji_reaction_id("custom_42"), Some(42));
    }

    #[test]
    fn display_filename_strips_one_prefix() {
        assert_eq!(
            media_display_filename("1234567890123_holiday.jpg"),
            "holiday.jpg"
        );
        assert_eq!(
            media_display_filename("import_-1001_5_report.pdf"),
            "report.pdf"
        );
    }
}
