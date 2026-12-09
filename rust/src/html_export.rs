//! Exact Rust port of `telegram_archive/web/export_html.py`: one chat's HTML
//! export, streamed as the same ZIP entries in the same order as Python.
//!
//! Every text and attribute goes through the same escaping, every entity
//! offset is counted in UTF-16 code units, and the top folder, page files,
//! media folders and names match `media_entry_name` byte for byte.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{Datelike, NaiveDate, NaiveDateTime, Offset, TimeZone, Utc};
use serde_json::{Map, Value};

use crate::util;

pub const MAX_MESSAGES_PER_PAGE: usize = 1000;
pub const MAX_PLAYERS_PER_PAGE: usize = 40;

const TOP_NAME_MAX_BYTES: usize = 100;
const ACTIVE_EXTENSIONS: &[&str] = &[
    ".html", ".htm", ".xhtml", ".xht", ".shtml", ".svg", ".svgz", ".xml", ".mht", ".mhtml", ".js",
    ".mjs",
];
pub const MEDIA_KINDS: &[&str] = &[
    "photo",
    "video",
    "voice",
    "video_note",
    "gif",
    "sticker",
    "file",
];
const SKIP_REASONS: &[&str] = &["not_included", "too_large", "not_downloaded", "missing"];

/// The media kinds, per-file limit and player choice of an HTML export.
#[derive(Clone)]
pub struct HtmlExportOptions {
    pub media: HashSet<String>,
    pub max_file_bytes: u64,
    pub players: bool,
}

struct PageInfo {
    number: usize,
    first: String,
    last: String,
    count: usize,
}

struct PageContext {
    options: HtmlExportOptions,
    tz: chrono_tz::Tz,
    page_first_ids: Vec<i64>,
    exported_ids: Vec<i64>,
    plans: HashMap<String, MediaPlan>,
}

impl PageContext {
    fn add_message(&mut self, message_id: i64) {
        // They arrive in order, so this is an append but for an odd archive.
        if self
            .exported_ids
            .last()
            .is_none_or(|last| message_id > *last)
        {
            self.exported_ids.push(message_id);
        } else {
            let index = self.exported_ids.partition_point(|id| *id < message_id);
            self.exported_ids.insert(index, message_id);
        }
    }

    fn reply_href(&self, target: i64) -> Option<String> {
        let index = self.exported_ids.partition_point(|id| *id < target);
        if index == self.exported_ids.len() || self.exported_ids[index] != target {
            return None;
        }
        let page = self.page_first_ids.partition_point(|id| *id <= target);
        if page < 1 {
            return None;
        }
        Some(format!("{}#go_to_message{}", page_file(page), target))
    }
}

#[derive(Clone)]
struct MediaPlan {
    media: Value,
    kind: &'static str,
    display_name: String,
    entry: Option<String>,
    skip: Option<&'static str>,
    size: Option<i64>,
    poster: Option<String>,
    player: Option<&'static str>,
    source: Option<PathBuf>,
    duplicate: bool,
}

fn page_file(page: usize) -> String {
    if page == 1 {
        "messages.html".to_string()
    } else {
        format!("messages{page}.html")
    }
}

fn head(title: &str) -> String {
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"script-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'\">\n\
         <meta name=\"referrer\" content=\"no-referrer\">\n\
         <title>{title}</title>\n\
         <link href=\"css/style.css\" rel=\"stylesheet\">\n</head>\n<body>\n"
    )
}

fn esc_str(value: &str) -> String {
    util::html_escape(value)
}

fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        Value::Array(_) | Value::Object(_) => value.to_string(),
    }
}

fn esc_opt(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(value) => esc_str(&py_str(value)),
    }
}

fn text_of(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(value) => py_str(value),
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(Value::Number(number)) => number.as_f64().is_none_or(|f| f != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(items)) => !items.is_empty(),
    }
}

fn value_truthy(value: &Value) -> bool {
    truthy(Some(value))
}

fn json_int(value: Option<&Value>) -> Option<i64> {
    value.and_then(Value::as_i64)
}

fn json_number(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Number(number)) => number.as_f64(),
        Some(Value::Bool(value)) => Some(if *value { 1.0 } else { 0.0 }),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Dates and labels
// ---------------------------------------------------------------------------

fn parse_date(value: Option<&Value>) -> Option<NaiveDateTime> {
    match value {
        Some(Value::String(text)) if !text.is_empty() => util::parse_naive(text),
        _ => None,
    }
}

fn date_title(when: NaiveDateTime, tz: chrono_tz::Tz) -> String {
    let local = tz.from_utc_datetime(&when);
    let seconds = local.offset().fix().local_minus_utc();
    // Python floors offset seconds to whole minutes (`// 60`).
    let minutes = seconds.div_euclid(60);
    let sign = if minutes >= 0 { "+" } else { "-" };
    format!(
        "{} UTC{}{:02}:{:02}",
        local.format("%d.%m.%Y %H:%M:%S"),
        sign,
        minutes.abs() / 60,
        minutes.abs() % 60
    )
}

fn date_label(value: Option<&Value>, tz: chrono_tz::Tz) -> String {
    match parse_date(value) {
        Some(when) => tz
            .from_utc_datetime(&when)
            .format("%d.%m.%Y %H:%M")
            .to_string(),
        None => String::new(),
    }
}

fn day_label(when: NaiveDateTime, tz: chrono_tz::Tz) -> String {
    let local = tz.from_utc_datetime(&when);
    format!("{} {}", local.day(), local.format("%B %Y"))
}

fn local_date(when: NaiveDateTime, tz: chrono_tz::Tz) -> NaiveDate {
    tz.from_utc_datetime(&when).date_naive()
}

// ---------------------------------------------------------------------------
// Sizes, durations, names
// ---------------------------------------------------------------------------

fn format_size(size: Option<&Value>) -> String {
    let Some(size) = size.and_then(Value::as_i64) else {
        return String::new();
    };
    if size < 0 {
        return String::new();
    }
    let mut value = size as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1024.0 || unit == "GB" {
            return if unit == "B" {
                format!("{} B", value.trunc() as i64)
            } else {
                format!("{value:.1} {unit}")
            };
        }
        value /= 1024.0;
    }
    String::new()
}

fn format_duration(seconds: Option<&Value>) -> String {
    let Some(seconds) = seconds.and_then(Value::as_i64) else {
        return String::new();
    };
    if seconds < 0 {
        return String::new();
    }
    let hours = seconds / 3600;
    let rest = seconds % 3600;
    let minutes = rest / 60;
    let secs = rest % 60;
    if hours != 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

fn initials(name: &str) -> String {
    let mut out = String::new();
    for word in name.split_whitespace().take(2) {
        if let Some(first) = word.chars().next() {
            out.push_str(&first.to_uppercase().to_string());
        }
    }
    if out.is_empty() { "?".to_string() } else { out }
}

fn userpic_class(name: &str) -> u32 {
    let sum: u32 = name.chars().map(|ch| ch as u32).sum();
    sum % 8 + 1
}

fn is_active_extension(extension: &str) -> bool {
    let lower = extension.to_ascii_lowercase();
    ACTIVE_EXTENSIONS.contains(&lower.as_str())
}

/// Python `os.path.splitext`: leading dots of a basename do not start an extension.
fn split_extension(name: &str) -> (&str, &str) {
    let Some(dot) = name.rfind('.') else {
        return (name, "");
    };
    if dot == 0 {
        return (name, "");
    }
    // "..." and "..report" have no extension: every character before the last
    // dot is itself a dot.
    if name[..dot].chars().all(|ch| ch == '.') {
        return (name, "");
    }
    name.split_at(dot)
}

fn media_entry_name(folder: &str, message_id: i64, n: usize, stored_name: &str) -> String {
    let mut ext = String::new();
    let base = stored_name
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string();
    let (_, candidate) = split_extension(&base);
    if candidate.len() >= 2
        && candidate.len() <= 9
        && candidate.as_bytes()[0] == b'.'
        && candidate[1..]
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric())
        && !is_active_extension(candidate)
    {
        ext = candidate.to_string();
    }
    format!("{folder}/{message_id}_{n}{ext}")
}

/// `media_display_filename`: strip one storage prefix the viewer hides.
fn media_display_filename(stored_name: &str) -> String {
    let stripped = if let Some(rest) = stored_name.strip_prefix("import_") {
        let rest = rest.strip_prefix('-').unwrap_or(rest);
        strip_prefix_pattern(rest, true)
    } else {
        strip_prefix_pattern(stored_name, false)
    };
    match stripped {
        Some(name) if !name.is_empty() => name.to_string(),
        _ => stored_name.to_string(),
    }
}

fn strip_prefix_pattern(value: &str, import: bool) -> Option<&str> {
    // `[0-9]+_`, and for import names `[0-9]+_[0-9]+_`.
    let first = leading_digits_end(value)?;
    let after_first = value[first..].strip_prefix('_')?;
    if !import {
        return Some(after_first);
    }
    let second = leading_digits_end(after_first)?;
    after_first[second..].strip_prefix('_')
}

fn leading_digits_end(value: &str) -> Option<usize> {
    let mut end = 0;
    for (index, ch) in value.char_indices() {
        if ch.is_ascii_digit() {
            end = index + ch.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 { None } else { Some(end) }
}

fn safe_top_name(chat_name: &str) -> String {
    let safe: String = chat_name
        .chars()
        .filter(|ch| ch.is_alphanumeric() || matches!(ch, ' ' | '-' | '_'))
        .collect();
    let safe = safe.trim();
    let mut bytes = Vec::with_capacity(safe.len());
    for ch in safe.chars() {
        if bytes.len() + ch.len_utf8() > TOP_NAME_MAX_BYTES {
            break;
        }
        bytes.extend_from_slice(ch.to_string().as_bytes());
    }
    let trimmed = String::from_utf8(bytes).unwrap_or_default();
    let trimmed = trimmed.trim();
    if trimmed.is_empty() {
        "chat".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn safe_top_name_for(chat_name: &str) -> String {
    safe_top_name(chat_name)
}

fn chat_title(chat: &Value) -> String {
    for key in ["title", "username"] {
        if let Some(value) = chat.get(key) {
            if value_truthy(value) {
                return py_str(value);
            }
        }
    }
    "Chat".to_string()
}

// ---------------------------------------------------------------------------
// Escaping, links and entities
// ---------------------------------------------------------------------------

fn quote_path(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for &byte in value.as_bytes() {
        let safe = matches!(byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' | b'/');
        if safe {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn safe_href<'a>(url: Option<&'a Value>, schemes: &[&str]) -> Option<&'a str> {
    let text = url?.as_str()?;
    let bytes = text.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    let mut index = 1;
    while index < bytes.len()
        && (bytes[index].is_ascii_alphanumeric() || matches!(bytes[index], b'+' | b'.' | b'-'))
    {
        index += 1;
    }
    if !text[index..].starts_with("://") {
        return None;
    }
    let scheme = text[..index].to_ascii_lowercase();
    if schemes.contains(&scheme.as_str()) {
        Some(text)
    } else {
        None
    }
}

fn link(url: &str, inner: &str) -> String {
    format!(
        "<a href=\"{}\" target=\"_blank\" rel=\"noopener noreferrer\">{}</a>",
        esc_str(url),
        inner
    )
}

fn is_http_prefix(raw: &str) -> bool {
    raw.get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || raw
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
}

fn is_email(raw: &str) -> bool {
    let Some((local, domain)) = raw.split_once('@') else {
        return false;
    };
    if !local_is_word(local) || domain.contains('@') {
        return false;
    }
    let Some(dot) = domain.find('.') else {
        return false;
    };
    dot > 0 && dot + 1 < domain.len() && domain.chars().all(|ch| !ch.is_whitespace() && ch != '@')
}

fn local_is_word(local: &str) -> bool {
    !local.is_empty() && local.chars().all(|ch| !ch.is_whitespace() && ch != '@')
}

fn linkify(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut index = 0;
    while index < text.len() {
        let rest = &text[index..];
        if rest.starts_with("http://") || rest.starts_with("https://") {
            let mut end = index;
            for (offset, ch) in rest.char_indices() {
                if ch.is_whitespace() {
                    break;
                }
                end = index + offset + ch.len_utf8();
            }
            out.push_str(&esc_str(&text[copied..index]));
            let url = &text[index..end];
            out.push_str(&link(url, &esc_str(url)));
            copied = end;
            index = end;
        } else {
            index += rest.chars().next().map_or(1, char::len_utf8);
        }
    }
    out.push_str(&esc_str(&text[copied..]));
    out
}

struct Utf16Text {
    units: Vec<u16>,
    length: usize,
}

impl Utf16Text {
    fn new(text: &str) -> Self {
        let units: Vec<u16> = text.encode_utf16().collect();
        let length = units.len();
        Self { units, length }
    }

    fn align(&self, index: usize) -> usize {
        if 0 < index && index < self.length {
            let unit = self.units[index];
            let before = self.units[index - 1];
            if (0xDC00..=0xDFFF).contains(&unit) && (0xD800..=0xDBFF).contains(&before) {
                return index - 1;
            }
        }
        index
    }

    fn slice(&self, start: usize, end: usize) -> String {
        let start = self.align(start.min(self.length));
        let end = self.align(end.min(self.length));
        if start >= end {
            return String::new();
        }
        String::from_utf16_lossy(&self.units[start..end])
    }
}

struct EntityNode {
    kind: Option<String>,
    url: Value,
    offset: usize,
    end: usize,
    children: Vec<usize>,
}

const ESCAPE_ONLY_ENTITY_TYPES: &[&str] = &["code", "pre", "url", "text_url", "email"];
const TEXT_URL_SCHEMES: &[&str] = &["http", "https", "tg"];
const URL_SCHEMES: &[&str] = &["http", "https"];

fn wrap_entity(node: &EntityNode, inner: String, text: &Utf16Text) -> String {
    let Some(kind) = node.kind.as_deref() else {
        return inner;
    };
    match kind {
        "bold" => format!("<strong>{inner}</strong>"),
        "italic" => format!("<em>{inner}</em>"),
        "underline" => format!("<u>{inner}</u>"),
        "strikethrough" => format!("<s>{inner}</s>"),
        "code" => format!("<code class=\"tg-code\">{inner}</code>"),
        "pre" => format!("<pre class=\"tg-pre\"><code>{inner}</code></pre>"),
        "blockquote" => format!("<blockquote class=\"tg-blockquote\">{inner}</blockquote>"),
        "spoiler" => format!("<span class=\"tg-spoiler\" tabindex=\"0\">{inner}</span>"),
        "text_url" => match safe_href(Some(&node.url), TEXT_URL_SCHEMES) {
            Some(url) => link(url, &inner),
            None => inner,
        },
        "url" => {
            let raw = text.slice(node.offset, node.end);
            if is_http_prefix(&raw) {
                link(&raw, &inner)
            } else {
                inner
            }
        }
        "email" => {
            let raw = text.slice(node.offset, node.end);
            if is_email(&raw) {
                format!("<a href=\"mailto:{}\">{inner}</a>", esc_str(&raw))
            } else {
                inner
            }
        }
        "mention" | "mention_name" => format!("<span class=\"tg-mention\">{inner}</span>"),
        // custom_emoji keeps its fallback character; any other kind its text.
        _ => inner,
    }
}

fn render_entities(raw_text: &str, entities: &[Value]) -> String {
    let text = Utf16Text::new(raw_text);
    let length = text.length;
    let mut nodes: Vec<EntityNode> = vec![EntityNode {
        kind: None,
        url: Value::Null,
        offset: 0,
        end: length,
        children: Vec::new(),
    }];
    let mut valid: Vec<usize> = Vec::new();
    for entity in entities {
        let Some(entity) = entity.as_object() else {
            continue;
        };
        let (Some(offset), Some(size)) = (
            json_int(entity.get("offset")),
            json_int(entity.get("length")),
        ) else {
            continue;
        };
        if offset < 0 || size <= 0 || offset as usize >= length {
            continue;
        }
        let offset = offset as usize;
        let end = (offset as i64 + size).min(length as i64) as usize;
        let kind = entity
            .get("type")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let url = entity.get("url").cloned().unwrap_or(Value::Null);
        nodes.push(EntityNode {
            kind,
            url,
            offset,
            end,
            children: Vec::new(),
        });
        valid.push(nodes.len() - 1);
    }
    valid.sort_by(|&a, &b| {
        let left = (&nodes[a], &nodes[b]);
        match left.0.offset.cmp(&left.1.offset) {
            Ordering::Equal => left.1.end.cmp(&left.0.end),
            other => other,
        }
    });

    let mut stack: Vec<usize> = vec![0];
    for node_index in valid {
        while nodes[node_index].offset >= nodes[*stack.last().unwrap()].end && stack.len() > 1 {
            stack.pop();
        }
        let parent_index = *stack.last().unwrap();
        if nodes[node_index].end > nodes[parent_index].end {
            nodes[node_index].end = nodes[parent_index].end;
        }
        if nodes[node_index].end <= nodes[node_index].offset {
            continue;
        }
        nodes[parent_index].children.push(node_index);
        stack.push(node_index);
    }

    render_node(0, &nodes, &text, false)
}

fn render_node(index: usize, nodes: &[EntityNode], text: &Utf16Text, escape_only: bool) -> String {
    let node = &nodes[index];
    let escape_here = escape_only
        || node
            .kind
            .as_deref()
            .is_some_and(|kind| ESCAPE_ONLY_ENTITY_TYPES.contains(&kind));
    let mut inner = String::new();
    let mut cursor = node.offset;
    for &child_index in &node.children {
        let child = &nodes[child_index];
        if child.offset > cursor {
            inner.push_str(&leaf(text, cursor, child.offset, escape_here));
        }
        inner.push_str(&render_node(child_index, nodes, text, escape_here));
        cursor = child.end;
    }
    if cursor < node.end {
        inner.push_str(&leaf(text, cursor, node.end, escape_here));
    }
    wrap_entity(node, inner, text)
}

fn leaf(text: &Utf16Text, start: usize, end: usize, escape_only: bool) -> String {
    let piece = text.slice(start, end);
    if escape_only {
        esc_str(&piece)
    } else {
        linkify(&piece)
    }
}

pub fn render_text(text: Option<&Value>, entities: Option<&Value>) -> String {
    let raw = text_of(text);
    let Some(Value::Array(items)) = entities else {
        return linkify(&raw);
    };
    if items.is_empty() {
        return linkify(&raw);
    }
    render_entities(&raw, items)
}

// ---------------------------------------------------------------------------
// Media cards
// ---------------------------------------------------------------------------

fn media_kind(media_type: &str) -> Option<&'static str> {
    match media_type {
        "photo" => Some("photo"),
        "video" => Some("video"),
        "voice" => Some("voice"),
        "video_note" => Some("video_note"),
        "animation" => Some("gif"),
        "sticker" => Some("sticker"),
        "document" | "audio" => Some("file"),
        _ => None,
    }
}

fn media_folder(kind: &str) -> &'static str {
    match kind {
        "photo" => "photos",
        "video" => "video_files",
        "voice" => "voice_messages",
        "video_note" => "round_video_messages",
        "gif" => "animations",
        "sticker" => "stickers",
        _ => "files",
    }
}

fn media_class(media_type: &str) -> &'static str {
    match media_type {
        "photo" => "media_photo",
        "video" => "media_video",
        "voice" => "media_voice_message",
        "video_note" => "media_video_message",
        "animation" => "media_animation",
        "sticker" => "media_sticker",
        "audio" => "media_audio_file",
        _ => "media_file",
    }
}

fn media_label(media_type: &str) -> &'static str {
    match media_type {
        "photo" => "Photo",
        "video" => "Video",
        "voice" => "Voice message",
        "video_note" => "Video message",
        "animation" => "GIF",
        "sticker" => "Sticker",
        "audio" => "Audio file",
        _ => "File",
    }
}

fn mime_family(media: &Value) -> String {
    let name = match media.get("file_name") {
        Some(value) if value_truthy(value) => py_str(value),
        _ => match media.get("file_path") {
            Some(value) if value_truthy(value) => py_str(value),
            _ => String::new(),
        },
    };
    let guessed = mime_guess::from_path(&name)
        .first_raw()
        .map(ToString::to_string)
        .filter(|guess| !guess.is_empty())
        .or_else(|| {
            media
                .get("mime_type")
                .and_then(Value::as_str)
                .filter(|mime| !mime.is_empty())
                .map(ToString::to_string)
        })
        .unwrap_or_default();
    if guessed == "image/svg+xml" {
        return String::new();
    }
    guessed
        .split_once('/')
        .map(|(family, _)| family.to_string())
        .unwrap_or_default()
}

fn player_for(kind: &str, media: &Value, players: bool) -> Option<&'static str> {
    let family = mime_family(media);
    if matches!(kind, "photo" | "sticker" | "gif") && family == "image" {
        return Some("img");
    }
    if !players {
        return None;
    }
    if matches!(kind, "video" | "video_note" | "gif" | "sticker") && family == "video" {
        return Some("video");
    }
    if matches!(kind, "voice" | "file") && family == "audio" {
        return Some("audio");
    }
    None
}

fn skip_text(reason: &str, options: &HtmlExportOptions) -> String {
    let mb = options.max_file_bytes / (1024 * 1024);
    match reason {
        "not_included" => "Not included in this export".to_string(),
        "too_large" => format!("Larger than the {mb} MB limit of this export"),
        "not_downloaded" => "Not downloaded to the archive".to_string(),
        "missing" => "Missing from the archive's storage".to_string(),
        _ => String::new(),
    }
}

fn render_media(plan: &MediaPlan, options: &HtmlExportOptions) -> String {
    let media = &plan.media;
    let media_type = media.get("type").and_then(Value::as_str).unwrap_or("");
    let css = media_class(media_type);
    let label = media_label(media_type);
    let name = esc_str(&plan.display_name);
    let duration = format_duration(media.get("duration"));
    let size = format_size(
        plan.size
            .map(Value::from)
            .as_ref()
            .or_else(|| media.get("file_size")),
    );
    let href = plan
        .entry
        .as_deref()
        .map(|entry| esc_str(&quote_path(entry)));

    if let Some(href) = href.as_deref() {
        if plan.player == Some("img") && media_type == "photo" {
            return format!(
                "<div class=\"media_wrap\"><a class=\"photo_wrap\" href=\"{href}\">\
                 <img class=\"photo\" loading=\"lazy\" src=\"{href}\" alt=\"{}\"></a></div>",
                esc_str(label)
            );
        }
    }

    let mut parts = vec![format!(
        "<div class=\"media_wrap\"><div class=\"media {css}{}\">",
        if href.is_some() { "" } else { " skipped" }
    )];
    if let Some(href) = href.as_deref() {
        match plan.player {
            Some("img") => {
                parts.push(format!(
                    "<img class=\"sticker\" loading=\"lazy\" src=\"{href}\" alt=\"{}\">",
                    esc_str(label)
                ));
            }
            Some("video") => {
                let poster = match plan.poster.as_deref() {
                    Some(poster) => format!(" poster=\"{}\"", esc_str(&quote_path(poster))),
                    None => String::new(),
                };
                let attrs = if matches!(media_type, "animation" | "sticker") {
                    " loop muted playsinline controls preload=\"metadata\""
                } else if media_type == "video_note" {
                    " class=\"round\" controls preload=\"none\""
                } else {
                    " controls preload=\"none\""
                };
                parts.push(format!("<video{attrs}{poster} src=\"{href}\"></video>"));
            }
            Some("audio") => {
                parts.push(format!(
                    "<audio controls preload=\"none\" src=\"{href}\"></audio>"
                ));
            }
            _ => {}
        }
    }

    let animated = plan.display_name.to_lowercase().ends_with(".tgs")
        || media
            .get("mime_type")
            .and_then(Value::as_str)
            .is_some_and(|mime| mime == "application/x-tgsticker");
    let title = if media_type == "sticker" && animated {
        "Animated sticker"
    } else {
        label
    };
    let mut card = vec![format!(
        "<div class=\"title bold\">{}</div>",
        if name.is_empty() {
            esc_str(title)
        } else {
            name.clone()
        }
    )];
    if !duration.is_empty() {
        card.push(format!("<div class=\"description\">{duration}</div>"));
    }
    let mut status = if name.is_empty() {
        Vec::new()
    } else {
        vec![esc_str(title)]
    };
    if !size.is_empty() {
        status.push(size.clone());
    }
    if let Some(reason) = plan.skip {
        status.push(esc_str(&skip_text(reason, options)));
    }
    card.push(format!(
        "<div class=\"status details\">{}</div>",
        status.join(" · ")
    ));
    let joined_card = card.concat();
    if let Some(href) = href.as_deref() {
        parts.push(format!(
            "<a class=\"media_link\" href=\"{href}\" download=\"{name}\">{joined_card}</a>"
        ));
    } else {
        parts.push(format!("<div class=\"media_card\">{joined_card}</div>"));
    }
    parts.push("</div></div>".to_string());
    parts.concat()
}

// ---------------------------------------------------------------------------
// Payload cards, web pages, reactions, versions
// ---------------------------------------------------------------------------

fn render_payload(kind: &str, payload: &Value, snapshots: &[Value]) -> String {
    let payload = payload.as_object().cloned().unwrap_or_default();
    if kind == "poll" {
        let mut results = payload.get("results").cloned().unwrap_or(Value::Null);
        for snapshot in snapshots.iter().rev() {
            let Some(snapshot) = snapshot.as_object() else {
                continue;
            };
            if snapshot.get("kind").and_then(Value::as_str) != Some("poll") {
                continue;
            }
            let later = snapshot
                .get("payload")
                .and_then(Value::as_object)
                .and_then(|payload| payload.get("results"))
                .cloned()
                .unwrap_or(Value::Null);
            if later.is_object() {
                results = later;
            }
            break;
        }
        let mut voters: HashMap<String, i64> = HashMap::new();
        let mut total: Option<i64> = None;
        if let Some(results) = results.as_object() {
            total = json_int(results.get("total_voters"));
            if let Some(entries) = results.get("results").and_then(Value::as_array) {
                for entry in entries {
                    let Some(entry) = entry.as_object() else {
                        continue;
                    };
                    if let Some(count) = json_int(entry.get("voters")) {
                        voters.insert(
                            entry
                                .get("option")
                                .map(py_str)
                                .unwrap_or_else(|| "None".to_string()),
                            count,
                        );
                    }
                }
            }
        }
        let mut rows = Vec::new();
        if let Some(answers) = payload.get("answers").and_then(Value::as_array) {
            for answer in answers {
                let Some(answer) = answer.as_object() else {
                    continue;
                };
                let count = voters.get(
                    &answer
                        .get("option")
                        .map(py_str)
                        .unwrap_or_else(|| "None".to_string()),
                );
                let suffix = match count {
                    Some(count) => format!(" <span class=\"details\">{count}</span>"),
                    None => String::new(),
                };
                rows.push(format!("<li>{}{suffix}</li>", esc_opt(answer.get("text"))));
            }
        }
        let votes = match total {
            Some(total) => format!(" · {total} votes"),
            None => String::new(),
        };
        return format!(
            "<div class=\"media_wrap\"><div class=\"media_poll\"><div class=\"question bold\">{}</div>\
             <div class=\"details\">Poll{votes}</div><ul class=\"answers\">{}</ul></div></div>",
            esc_opt(payload.get("question")),
            rows.concat()
        );
    }
    if matches!(kind, "geo" | "geo_live" | "venue") {
        let lat = payload.get("lat");
        let lon = payload.get("long");
        let mut lines = Vec::new();
        if kind == "venue" {
            if truthy(payload.get("title")) {
                lines.push(format!(
                    "<div class=\"bold\">{}</div>",
                    esc_opt(payload.get("title"))
                ));
            }
            if truthy(payload.get("address")) {
                lines.push(format!(
                    "<div class=\"details\">{}</div>",
                    esc_opt(payload.get("address"))
                ));
            }
        }
        let label = if kind == "geo_live" {
            "Live location"
        } else {
            "Location"
        };
        if let (Some(lat), Some(lon)) = (json_number(lat), json_number(lon)) {
            if !matches!(payload.get("lat"), Some(Value::Bool(_))) {
                let coords = format!("{lat:.6}, {lon:.6}");
                let url = format!("https://www.openstreetmap.org/?mlat={lat:.6}&mlon={lon:.6}");
                lines.push(format!(
                    "<div class=\"details\">{label}: {}</div>",
                    link(&url, &esc_str(&coords))
                ));
            } else {
                lines.push(format!("<div class=\"details\">{label} unavailable</div>"));
            }
        } else {
            lines.push(format!("<div class=\"details\">{label} unavailable</div>"));
        }
        return format!(
            "<div class=\"media_wrap\"><div class=\"media_location\">{}</div></div>",
            lines.concat()
        );
    }
    if kind == "contact" {
        let name = ["first_name", "last_name"]
            .iter()
            .map(|key| match payload.get(*key) {
                Some(value) if value_truthy(value) => py_str(value),
                _ => String::new(),
            })
            .collect::<Vec<_>>()
            .join(" ");
        let name = name.trim();
        let phone = match payload.get("phone_number") {
            Some(value) if value_truthy(value) => esc_str(&py_str(value)),
            _ => String::new(),
        };
        return format!(
            "<div class=\"media_wrap\"><div class=\"media_contact\"><div class=\"bold\">{}</div>\
             <div class=\"details\">{phone}</div></div></div>",
            esc_str(if name.is_empty() { "Contact" } else { name })
        );
    }
    if kind == "dice" {
        let value = payload.get("value");
        let text = match json_int(value) {
            Some(value) => format!(
                "{} {}",
                match payload.get("emoticon") {
                    Some(emoticon) if value_truthy(emoticon) => py_str(emoticon),
                    _ => "Dice".to_string(),
                },
                value
            ),
            None => "Dice".to_string(),
        };
        return format!(
            "<div class=\"media_wrap\"><div class=\"media_other details\">{}</div></div>",
            esc_str(&text)
        );
    }
    let text = match kind {
        "invoice" => "Invoice",
        "story" => "Story",
        "giveaway" => "Giveaway",
        "giveaway_results" => "Giveaway results",
        "game" => "Game",
        "unsupported" => "A message this version of Telegram could not show",
        other => other,
    };
    let text = if matches!(kind, "invoice" | "game") && truthy(payload.get("title")) {
        format!("{text}: {}", py_str(payload.get("title").unwrap()))
    } else {
        text.to_string()
    };
    format!(
        "<div class=\"media_wrap\"><div class=\"media_other details\">{}</div></div>",
        esc_str(&text)
    )
}

fn render_webpage(webpage: Option<&Value>) -> String {
    let Some(webpage) = webpage.and_then(Value::as_object) else {
        return String::new();
    };
    let url = safe_href(webpage.get("url"), URL_SCHEMES);
    let mut lines = Vec::new();
    if truthy(webpage.get("site_name")) {
        lines.push(format!(
            "<div class=\"site_name details\">{}</div>",
            esc_opt(webpage.get("site_name"))
        ));
    }
    if truthy(webpage.get("title")) {
        lines.push(format!(
            "<div class=\"bold\">{}</div>",
            esc_opt(webpage.get("title"))
        ));
    }
    if truthy(webpage.get("description")) {
        lines.push(format!(
            "<div class=\"description_text\">{}</div>",
            esc_opt(webpage.get("description"))
        ));
    }
    if let Some(url) = url {
        let shown = if truthy(webpage.get("display_url")) {
            webpage.get("display_url").map(py_str).unwrap_or_default()
        } else {
            url.to_string()
        };
        lines.push(format!(
            "<div class=\"details\">{}</div>",
            link(url, &esc_str(&shown))
        ));
    }
    if lines.is_empty() {
        return String::new();
    }
    format!("<div class=\"webpage\">{}</div>", lines.concat())
}

fn render_reactions(reactions: Option<&Value>) -> String {
    let mut chips = Vec::new();
    if let Some(Value::Array(items)) = reactions {
        for reaction in items {
            let Some(reaction) = reaction.as_object() else {
                continue;
            };
            let Some(count) = json_int(reaction.get("count")) else {
                continue;
            };
            if count <= 0 {
                continue;
            }
            let emoji = reaction
                .get("emoji")
                .filter(|value| value_truthy(value))
                .map(py_str)
                .unwrap_or_default();
            let custom = emoji.starts_with("custom_");
            let shown = if custom { "★" } else { emoji.as_str() };
            let title = if custom {
                " title=\"Custom emoji\""
            } else {
                ""
            };
            chips.push(format!(
                "<span class=\"reaction\"{title}>{} {count}</span>",
                esc_str(shown)
            ));
        }
    }
    if chips.is_empty() {
        String::new()
    } else {
        format!("<div class=\"reactions\">{}</div>", chips.concat())
    }
}

fn render_versions(versions: Option<&Value>, tz: chrono_tz::Tz) -> String {
    let Some(Value::Array(versions)) = versions else {
        return String::new();
    };
    if versions.is_empty() {
        return String::new();
    }
    let mut items = Vec::new();
    for version in versions {
        let Some(version) = version.as_object() else {
            continue;
        };
        let mut body = vec![format!(
            "<div class=\"version_date details\">{}</div>",
            esc_str(&date_label(version.get("date"), tz))
        )];
        if version.get("text").is_some_and(|text| !text.is_null()) {
            body.push(format!(
                "<div class=\"version_text\">{}</div>",
                render_text(version.get("text"), version.get("entities"))
            ));
        }
        let mut names = Vec::new();
        if let Some(media) = version.get("media").and_then(Value::as_array) {
            for media in media {
                let Some(media) = media.as_object() else {
                    continue;
                };
                if truthy(media.get("file_name")) {
                    names.push(media_display_filename(
                        media
                            .get("file_name")
                            .map(py_str)
                            .unwrap_or_default()
                            .as_str(),
                    ));
                }
            }
        }
        if !names.is_empty() {
            body.push(format!(
                "<div class=\"version_media details\">Media: {}</div>",
                esc_str(&names.join(", "))
            ));
        }
        items.push(format!("<div class=\"version\">{}</div>", body.concat()));
    }
    format!(
        "<details class=\"versions\"><summary>Earlier versions ({})</summary>{}</details>",
        items.len(),
        items.concat()
    )
}

fn transcript_of(message: &Value, media_id: Option<&Value>) -> Option<String> {
    let transcripts = message.get("transcripts").and_then(Value::as_array)?;
    for row in transcripts {
        let Some(row) = row.as_object() else {
            continue;
        };
        if row.get("media_id") != media_id {
            continue;
        }
        if let Some(text) = row.get("text").and_then(Value::as_str) {
            if text.trim().is_empty() {
                continue;
            }
            return Some(text.to_string());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Message rendering
// ---------------------------------------------------------------------------

fn render_message(message: &Value, ctx: &PageContext) -> String {
    let message_id = message.get("id").and_then(Value::as_i64).unwrap_or(0);
    let raw = message.get("raw").and_then(Value::as_object);
    let when = parse_date(message.get("date"));
    let date_title_html = when
        .map(|when| esc_str(&date_title(when, ctx.tz)))
        .unwrap_or_default();
    let date_short = when
        .map(|when| esc_str(&ctx.tz.from_utc_datetime(&when).format("%H:%M").to_string()))
        .unwrap_or_default();

    if raw
        .and_then(|raw| raw.get("service_type"))
        .and_then(Value::as_str)
        == Some("service")
    {
        let mut wording = match message.get("text") {
            Some(value) if value_truthy(value) => py_str(value),
            _ => String::new(),
        }
        .trim()
        .to_string();
        if wording.is_empty() {
            let action = raw.and_then(|raw| raw.get("action_type"));
            wording = match action {
                Some(action) if value_truthy(action) => {
                    let text = py_str(action).replace('_', " ");
                    python_capitalize(&text)
                }
                _ => "Service message".to_string(),
            };
        }
        return format!(
            "<div class=\"message service\" id=\"message{message_id}\"><a id=\"go_to_message{message_id}\"></a>\
             <div class=\"body details\" title=\"{date_title_html}\"><span class=\"date\" title=\"{date_title_html}\"></span>\
             {}</div></div>\n",
            esc_str(&wording)
        );
    }

    let sender = message
        .get("sender")
        .and_then(Value::as_object)
        .and_then(|sender| sender.get("name"))
        .filter(|name| value_truthy(name))
        .map(py_str)
        .unwrap_or_else(|| "Unknown".to_string());
    let mut classes = vec!["message", "default", "clearfix"];
    if truthy(message.get("is_outgoing")) {
        classes.push("outgoing");
    }
    if truthy(message.get("is_deleted")) {
        classes.push("deleted");
    }
    let mut out = vec![
        format!(
            "<div class=\"{}\" id=\"message{message_id}\"><a id=\"go_to_message{message_id}\"></a>",
            classes.join(" ")
        ),
        format!(
            "<div class=\"pull_left userpic_wrap\"><div class=\"userpic userpic{}\">{}</div></div>",
            userpic_class(&sender),
            esc_str(&initials(&sender))
        ),
        "<div class=\"body\">".to_string(),
        format!(
            "<div class=\"pull_right date details\" title=\"{date_title_html}\">{date_short}</div>"
        ),
        format!("<div class=\"from_name\">{}</div>", esc_str(&sender)),
    ];
    let forward_name = raw.and_then(|raw| raw.get("forward_from_name"));
    let forward_origin = raw.and_then(|raw| raw.get("forward_origin"));
    if truthy(forward_name) || truthy(forward_origin) {
        out.push(format!(
            "<div class=\"forwarded body\"><div class=\"details\">Forwarded from</div>\
             <div class=\"from_name\">{}</div></div>",
            match forward_name {
                Some(name) if value_truthy(name) => esc_str(&py_str(name)),
                _ => "another chat".to_string(),
            }
        ));
    }
    if let Some(reply_to) = message.get("reply_to").and_then(Value::as_i64) {
        let href = ctx.reply_href(reply_to);
        let quote_text = message.get("reply_to_text");
        let excerpt = match quote_text {
            Some(text) if value_truthy(text) => {
                format!(
                    " <span class=\"reply_quote\">{}</span>",
                    esc_opt(Some(text))
                )
            }
            _ => String::new(),
        };
        match href {
            Some(href) => out.push(format!(
                "<div class=\"reply_to details\">In reply to <a href=\"{}\">this message</a>{excerpt}</div>",
                esc_str(&href)
            )),
            None => out.push(format!(
                "<div class=\"reply_to details\">In reply to <a href=\"#go_to_message{reply_to}\">\
                 a message outside this export</a>{excerpt}</div>"
            )),
        }
    }

    if let Some(media_rows) = message.get("media").and_then(Value::as_array) {
        for media in media_rows {
            let Some(media) = media.as_object() else {
                continue;
            };
            let key = media
                .get("media_id")
                .map(py_str)
                .unwrap_or_else(|| "None".to_string());
            let Some(plan) = ctx.plans.get(&key) else {
                continue;
            };
            out.push(render_media(plan, &ctx.options));
            if let Some(transcript) = transcript_of(message, media.get("media_id")) {
                out.push(format!(
                    "<div class=\"transcript details\">{}</div>",
                    esc_str(&transcript)
                ));
            }
        }
    }

    if truthy(message.get("text")) {
        out.push(format!(
            "<div class=\"text\">{}</div>",
            render_text(message.get("text"), raw.and_then(|raw| raw.get("entities")))
        ));
    }
    if let Some(Value::Object(payloads)) = message.get("media_payload") {
        let snapshots = message
            .get("snapshots")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for (kind, payload) in payloads {
            out.push(render_payload(kind, payload, snapshots));
        }
    }
    out.push(render_webpage(raw.and_then(|raw| raw.get("webpage"))));
    out.push(render_reactions(message.get("reactions")));

    let mut marks = Vec::new();
    if truthy(raw.and_then(|raw| raw.get("post_author"))) {
        marks.push(format!(
            "<span class=\"signature\">{}</span>",
            esc_opt(raw.and_then(|raw| raw.get("post_author")))
        ));
    }
    if truthy(message.get("is_pinned")) {
        marks.push("<span class=\"pinned\">Pinned</span>".to_string());
    }
    if let Some(edit_date) = parse_date(message.get("edit_date")) {
        if !is_one_like(message.get("edit_hide")) {
            marks.push(format!(
                "<span class=\"edited\" title=\"{}\">edited</span>",
                esc_str(&date_title(edit_date, ctx.tz))
            ));
        }
    }
    if !marks.is_empty() {
        out.push(format!(
            "<div class=\"marks details\">{}</div>",
            marks.join(" ")
        ));
    }
    if truthy(message.get("is_deleted")) {
        let deleted_at = date_label(message.get("deleted_at"), ctx.tz);
        let note = if deleted_at.is_empty() {
            "Deleted from Telegram".to_string()
        } else {
            format!("Deleted from Telegram on {deleted_at}")
        };
        out.push(format!(
            "<div class=\"deleted_note details\">{}</div>",
            esc_str(&note)
        ));
    }
    out.push(render_versions(message.get("versions"), ctx.tz));
    out.push("</div></div>\n".to_string());
    out.concat()
}

fn is_one_like(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(true)) => true,
        Some(Value::Number(number)) => number.as_i64() == Some(1),
        _ => false,
    }
}

fn python_capitalize(value: &str) -> String {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = first.to_uppercase().to_string();
    out.push_str(&chars.as_str().to_lowercase());
    out
}

// ---------------------------------------------------------------------------
// Pages and index
// ---------------------------------------------------------------------------

fn render_page(chat: &Value, body: &str, page: usize, has_next: bool) -> String {
    let title = esc_str(&chat_title(chat));
    let mut nav = vec!["<a href=\"index.html\">Index</a>".to_string()];
    if page > 1 {
        nav.push(format!(
            "<a href=\"{}\">Previous page</a>",
            page_file(page - 1)
        ));
    }
    if has_next {
        nav.push(format!("<a href=\"{}\">Next page</a>", page_file(page + 1)));
    }
    let navigation = format!("<div class=\"page_nav\">{}</div>", nav.join(" "));
    format!(
        "{}<div class=\"page_wrap\"><div class=\"page_header\"><div class=\"content\">\
         <div class=\"text bold\">{title}</div></div></div>\n{navigation}\
         \n<div class=\"page_body chat_page\"><div class=\"history\">\n{body}</div></div>\n\
         {navigation}\n</div>\n</body>\n</html>\n",
        head(&title)
    )
}

fn render_index(
    chat: &Value,
    filters: Option<&Value>,
    options: &HtmlExportOptions,
    pages: &[PageInfo],
    skipped: &HashMap<&'static str, u64>,
    version: &str,
    files: u64,
) -> String {
    let title = esc_str(&chat_title(chat));
    let mut lines = vec![format!(
        "<div class=\"page_header\"><div class=\"content\"><div class=\"text bold\">{title}</div></div></div>"
    )];
    lines.push("<div class=\"page_body index\">".to_string());
    let when = Utc::now();
    lines.push(format!(
        "<p>Exported {} UTC by Telegram-Archive {}.</p>",
        when.format("%Y-%m-%d %H:%M:%S"),
        esc_str(version)
    ));
    let has_filters = filters.is_some_and(|filters| !filters.as_object().is_none_or(Map::is_empty));
    if has_filters {
        let bits = filters
            .and_then(Value::as_object)
            .map(|filters| {
                filters
                    .iter()
                    .filter(|(_, value)| value_truthy(value))
                    .map(|(key, value)| format!("{}: {}", esc_str(key), esc_opt(Some(value))))
                    .collect::<Vec<_>>()
                    .join("; ")
            })
            .unwrap_or_default();
        lines.push(format!(
            "<p class=\"filters\"><strong>Filtered export, not the full history.</strong> {bits}</p>"
        ));
    } else {
        lines.push("<p class=\"filters\">The whole history the archive holds.</p>".to_string());
    }
    if !options.media.is_empty() {
        let kinds = MEDIA_KINDS
            .iter()
            .filter(|kind| options.media.contains(**kind))
            .copied()
            .collect::<Vec<_>>()
            .join(", ");
        let mb = options.max_file_bytes / (1024 * 1024);
        lines.push(format!(
            "<p>Media included: {}. Files up to {mb} MB. {}. {} file{} copied.</p>",
            esc_str(&kinds),
            if options.players {
                "Players inside the page"
            } else {
                "Links to the files"
            },
            files,
            if files != 1 { "s" } else { "" }
        ));
    } else {
        lines.push("<p>Media included: none (text only).</p>".to_string());
    }
    let skipped_total: u64 = skipped.values().sum();
    if skipped_total != 0 {
        let items = SKIP_REASONS
            .iter()
            .filter(|reason| skipped.get(**reason).copied().unwrap_or(0) != 0)
            .map(|reason| {
                format!(
                    "<li>{}: {}</li>",
                    esc_str(&skip_text(reason, options)),
                    skipped.get(*reason).copied().unwrap_or(0)
                )
            })
            .collect::<Vec<_>>()
            .join("");
        lines.push(format!(
            "<p>Media shown without its file:</p><ul class=\"skip_counts\">{items}</ul>"
        ));
    }
    if pages.iter().any(|page| page.count != 0) {
        let rows = pages
            .iter()
            .map(|page| {
                format!(
                    "<li><a href=\"{}\">Page {}</a> <span class=\"details\">{} to {}, {} message{}</span></li>",
                    page_file(page.number),
                    page.number,
                    esc_str(&page.first),
                    esc_str(&page.last),
                    page.count,
                    if page.count != 1 { "s" } else { "" }
                )
            })
            .collect::<Vec<_>>()
            .join("");
        lines.push(format!("<ol class=\"pages\">{rows}</ol>"));
    } else {
        lines.push(
            "<p><a href=\"messages.html\">messages.html</a>: no messages in this export.</p>"
                .to_string(),
        );
    }
    lines.push("</div>".to_string());
    format!(
        "{}<div class=\"page_wrap\">{}</div>\n</body>\n</html>\n",
        head(&title),
        lines.join("\n")
    )
}

// ---------------------------------------------------------------------------
// Media files and ZIP assembly
// ---------------------------------------------------------------------------

fn media_relative_path(file_path: &str) -> Option<String> {
    if file_path.trim().is_empty() {
        return None;
    }
    let path = file_path.replace('\\', "/");
    let mut relative = path.as_str();
    if relative.starts_with('/') || starts_with_drive(relative) {
        let cut = relative.rfind("/media/")?;
        relative = &relative[cut + "/media/".len()..];
    }
    if relative.is_empty() || relative.starts_with('/') {
        return None;
    }
    if relative
        .split('/')
        .any(|part| part == ".." || part.is_empty())
    {
        return None;
    }
    Some(relative.to_string())
}

fn starts_with_drive(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn resolve_media(file_path: &str, media_root: &Path) -> Option<PathBuf> {
    let relative = media_relative_path(file_path)?;
    let root = media_root.canonicalize().ok()?;
    let resolved = media_root.join(relative).canonicalize().ok()?;
    if resolved.starts_with(&root) && resolved.is_file() {
        Some(resolved)
    } else {
        None
    }
}

async fn media_poster(media: &Value, media_root: &Path, cache_dir: &Path) -> Option<Vec<u8>> {
    let file_path = media.get("file_path").and_then(Value::as_str).unwrap_or("");
    let relative = media_relative_path(file_path)?;
    let (folder, filename) = relative.rsplit_once('/')?;
    let (path, _) = crate::media::ensure_thumbnail(
        media_root,
        crate::media::THUMB_SIZE,
        folder,
        filename,
        Some(cache_dir),
        true,
    )
    .await?;
    fs::read(path).ok()
}

fn file_identity(metadata: &fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        (0, 0)
    }
}

pub async fn write_html_zip(
    path: &Path,
    top: &str,
    chat: &Value,
    messages: &[Value],
    filters: Option<&Value>,
    options: &HtmlExportOptions,
    media_root: &Path,
    tz: chrono_tz::Tz,
    version: &str,
) -> anyhow::Result<()> {
    let file = fs::File::create(path)?;
    let mut zip = zip::ZipWriter::new(file);
    let deflated = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(0o644);
    let stored = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .unix_permissions(0o644);

    let prefix = format!("{top}/");
    let mut ctx = PageContext {
        options: options.clone(),
        tz,
        page_first_ids: Vec::new(),
        exported_ids: Vec::new(),
        plans: HashMap::new(),
    };
    let mut written: HashMap<(u64, u64), String> = HashMap::new();
    let mut skipped: HashMap<&'static str, u64> = HashMap::new();
    let mut pages: Vec<PageInfo> = Vec::new();
    let mut body = String::new();
    let mut page_count = 0usize;
    let mut page_players = 0usize;
    let mut page_first_date = String::new();
    let mut page_last_date = String::new();
    let mut last_day: Option<NaiveDate> = None;
    let mut files = 0u64;
    let mut poster_of: HashMap<String, String> = HashMap::new();
    let cache_dir = crate::media::resolve_cache_dir(Some(media_root));

    for message in messages {
        let message_id = message.get("id").and_then(Value::as_i64).unwrap_or(0);
        ctx.add_message(message_id);
        let mut plans: Vec<MediaPlan> = Vec::new();
        if let Some(media_rows) = message.get("media").and_then(Value::as_array) {
            for (index, media) in media_rows.iter().enumerate() {
                let Some(media_object) = media.as_object() else {
                    continue;
                };
                let media_type = media_object
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let Some(kind) = media_kind(media_type) else {
                    continue; // a map picture, a link-preview image: not one of the seven kinds
                };
                let file_name = media_object
                    .get("file_name")
                    .filter(|value| value_truthy(value))
                    .map(py_str);
                let file_path = media_object
                    .get("file_path")
                    .filter(|value| value_truthy(value))
                    .map(py_str);
                let raw_file_path = media_object.get("file_path").map(py_str);
                let stored = file_name.clone().or_else(|| {
                    file_path.as_deref().map(|path| {
                        path.replace('\\', "/")
                            .rsplit('/')
                            .next()
                            .unwrap_or("")
                            .to_string()
                    })
                });
                let display_name = media_display_filename(
                    stored
                        .as_deref()
                        .filter(|name| !name.is_empty())
                        .unwrap_or(""),
                );
                let mut plan = MediaPlan {
                    media: media.clone(),
                    kind,
                    display_name,
                    entry: None,
                    skip: None,
                    size: None,
                    poster: None,
                    player: None,
                    source: None,
                    duplicate: false,
                };
                if !options.media.contains(kind) {
                    plan.skip = Some("not_included");
                    plans.push(plan);
                    continue;
                }
                if !truthy(media_object.get("downloaded")) {
                    plan.skip = Some("not_downloaded");
                    plans.push(plan);
                    continue;
                }
                let source = file_path
                    .as_deref()
                    .and_then(|path| resolve_media(path, media_root));
                let Some(source) = source else {
                    plan.skip = Some("missing");
                    plans.push(plan);
                    continue;
                };
                let Some(metadata) = fs::metadata(&source).ok() else {
                    plan.skip = Some("missing");
                    plans.push(plan);
                    continue;
                };
                plan.size = Some(metadata.len() as i64);
                if metadata.len() > options.max_file_bytes {
                    plan.skip = Some("too_large");
                    plans.push(plan);
                    continue;
                }
                let key = file_identity(&metadata);
                if let Some(entry) = written.get(&key) {
                    plan.entry = Some(entry.clone());
                    plan.duplicate = true;
                } else {
                    let entry = media_entry_name(
                        media_folder(kind),
                        message_id,
                        index + 1,
                        stored
                            .as_deref()
                            .filter(|name| !name.is_empty())
                            .or(raw_file_path.as_deref())
                            .unwrap_or("None"),
                    );
                    written.insert(key, entry.clone());
                    plan.entry = Some(entry);
                }
                plan.source = Some(source);
                plan.player = player_for(kind, media, options.players);
                plans.push(plan);
            }
        }
        let players = plans
            .iter()
            .filter(|plan| plan.entry.is_some() && matches!(plan.player, Some("video" | "audio")))
            .count();

        // A page ends at MAX_MESSAGES_PER_PAGE messages or before its players pass MAX_PLAYERS_PER_PAGE.
        if page_count != 0
            && (page_count >= MAX_MESSAGES_PER_PAGE
                || page_players + players > MAX_PLAYERS_PER_PAGE)
        {
            let number = pages.len() + 1;
            pages.push(PageInfo {
                number,
                first: page_first_date.clone(),
                last: page_last_date.clone(),
                count: page_count,
            });
            let html = render_page(chat, &body, number, true);
            zip.start_file(format!("{prefix}{}", page_file(number)), deflated)?;
            zip.write_all(html.as_bytes())?;
            body.clear();
            page_count = 0;
            page_players = 0;
            last_day = None;
        }
        if page_count == 0 {
            ctx.page_first_ids.push(message_id);
        }

        for index in 0..plans.len() {
            if let Some(reason) = plans[index].skip {
                *skipped.entry(reason).or_insert(0) += 1;
                continue;
            }
            if plans[index].duplicate {
                plans[index].poster = plans[index]
                    .entry
                    .as_ref()
                    .and_then(|entry| poster_of.get(entry))
                    .cloned();
                continue;
            }
            let Some(source) = plans[index].source.clone() else {
                continue;
            };
            let Some(entry) = plans[index].entry.clone() else {
                continue;
            };
            let mut handle = match fs::File::open(&source) {
                Ok(handle) => handle,
                Err(_) => {
                    // Gone between the check and the copy: drawn as missing, nothing written,
                    // and so is every later media of this message that was to share the entry.
                    written.retain(|_, value| value != &entry);
                    for other in plans.iter_mut() {
                        if other.entry.as_deref() == Some(entry.as_str()) && other.skip.is_none() {
                            other.skip = Some("missing");
                            other.entry = None;
                            other.duplicate = false;
                            other.player = None;
                        }
                    }
                    *skipped.entry("missing").or_insert(0) += 1;
                    continue;
                }
            };
            zip.start_file(format!("{prefix}{entry}"), stored)?;
            std::io::copy(&mut handle, &mut zip)?;
            files += 1;

            if plans[index].player == Some("video")
                && matches!(plans[index].kind, "video" | "video_note")
            {
                let media = plans[index].media.clone();
                if let Some(data) = media_poster(&media, media_root, &cache_dir).await {
                    let poster = match entry.rsplit_once('.') {
                        Some((stem, _)) => format!("{stem}_thumb.webp"),
                        None => format!("{entry}_thumb.webp"),
                    };
                    plans[index].poster = Some(poster.clone());
                    poster_of.insert(entry.clone(), poster.clone());
                    zip.start_file(format!("{prefix}{poster}"), stored)?;
                    zip.write_all(&data)?;
                }
            }
        }

        ctx.plans = plans
            .iter()
            .map(|plan| {
                (
                    plan.media
                        .get("media_id")
                        .map(py_str)
                        .unwrap_or_else(|| "None".to_string()),
                    plan.clone(),
                )
            })
            .collect();
        if let Some(when) = parse_date(message.get("date")) {
            let label = tz
                .from_utc_datetime(&when)
                .format("%d.%m.%Y %H:%M")
                .to_string();
            if page_count == 0 {
                page_first_date = label.clone();
            }
            page_last_date = label;
            let day = local_date(when, tz);
            if last_day != Some(day) {
                body.push_str(&format!(
                    "<div class=\"day_separator\"><div class=\"body details\">{}</div></div>\n",
                    esc_str(&day_label(when, tz))
                ));
                last_day = Some(day);
            }
        } else if page_count == 0 {
            page_first_date.clear();
        }
        body.push_str(&render_message(message, &ctx));
        page_count += 1;
        page_players += players;
    }

    if page_count != 0 || pages.is_empty() {
        let number = pages.len() + 1;
        pages.push(PageInfo {
            number,
            first: page_first_date.clone(),
            last: page_last_date.clone(),
            count: page_count,
        });
        let html = render_page(chat, &body, number, false);
        zip.start_file(format!("{prefix}{}", page_file(number)), deflated)?;
        zip.write_all(html.as_bytes())?;
    }

    zip.start_file(format!("{prefix}css/style.css"), deflated)?;
    zip.write_all(include_bytes!(
        "../../telegram_archive/web/static/export/style.css"
    ))?;
    let index = render_index(chat, filters, options, &pages, &skipped, version, files);
    zip.start_file(format!("{prefix}index.html"), deflated)?;
    zip.write_all(index.as_bytes())?;
    zip.finish()?;
    Ok(())
}
