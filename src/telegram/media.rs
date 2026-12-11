//! Media classification, filename rules, payload extraction and downloads.
//!
//! The filename helpers are the port of the gated implementation in
//! `rust/message-utils-rs/src/port.rs`, which in turn mirrors
//! `telegram_archive/message_utils.py`. Media rows live in `store.rs`; this
//! module only decides *what* to download and *where* it goes.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::NaiveDateTime;
use grammers_client::client::DownloadIter;
use grammers_client::media::{Document, Media, Photo, PhotoSize};
use grammers_client::peer::Peer;
use grammers_client::tl;
use grammers_client::{Client, InvocationError};
use grammers_session::types::PeerRef;
use rand::Rng;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};

use crate::config::Config;
use crate::db::{Bind, Database, json_i64, json_str};
use crate::error::{Error, Result};
use crate::telegram::connection::{self, DownloadPool};
use crate::telegram::parallel;
use crate::telegram::session::JsonSession;
use crate::telegram::store::{self, MediaRow};
use crate::util;

/// Metadata-only media kinds: they have a typed viewer chip but no file.
pub const METADATA_ONLY: &[&str] = &[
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

const FALLBACK_EXTENSIONS: &[(&str, &str)] = &[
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

/// `MEDIA_REFRESH_MAX_ATTEMPTS` (default 3, clamped to 1..=10): how many times
/// one media file is attempted within a run. After the last attempt the row is
/// left for a future run, the same budget Python uses.
const MEDIA_REFRESH_MAX_ATTEMPTS_DEFAULT: i64 = 3;
const MEDIA_REFRESH_MAX_ATTEMPTS_LIMIT: i64 = 10;
/// Upper bound on one message refresh, `MEDIA_REFRESH_TIMEOUT_SECONDS`.
const MEDIA_REFRESH_TIMEOUT_SECONDS_DEFAULT: i64 = 120;
const MEDIA_REFRESH_TIMEOUT_SECONDS_LIMIT: i64 = 3600;
/// Between two attempts: `0.5s * 2^(attempt-1)` plus jitter, capped here.
const MEDIA_RETRY_BACKOFF_BASE_SECONDS: f64 = 0.5;
const MEDIA_RETRY_BACKOFF_MAX_SECONDS: f64 = 30.0;
const MEDIA_RETRY_BACKOFF_JITTER_SECONDS: f64 = 0.5;

/// What one Telegram media object is, before any decision to download it.
#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub kind: String,
    pub telegram_file_id: Option<String>,
    pub original_name: Option<String>,
    pub mime_type: Option<String>,
    pub file_size: Option<i64>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration: Option<i64>,
    pub metadata_only: bool,
    pub youtube_video: bool,
}

impl MediaInfo {
    fn metadata(kind: &str) -> Self {
        Self {
            kind: kind.to_string(),
            telegram_file_id: None,
            original_name: None,
            mime_type: None,
            file_size: None,
            width: None,
            height: None,
            duration: None,
            metadata_only: true,
            youtube_video: false,
        }
    }
}

fn windows_reserved(name: &str) -> bool {
    let before_dot = name.split('.').next().unwrap_or(name).to_uppercase();
    if matches!(before_dot.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return true;
    }
    for prefix in ["COM", "LPT"] {
        if let Some(rest) = before_dot.strip_prefix(prefix) {
            if ["1", "2", "3", "4", "5", "6", "7", "8", "9", "¹", "²", "³"].contains(&rest) {
                return true;
            }
        }
    }
    false
}

/// Basename plus Windows-safe character replacement.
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
    let trimmed = trimmed.to_string();
    if windows_reserved(&trimmed) {
        return format!("_{trimmed}");
    }
    trimmed
}

fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(index) if index > 0 && !name[..index].contains('/') => {
            (&name[..index], &name[index..])
        }
        _ => (name, ""),
    }
}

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

fn short_digest(value: &str) -> String {
    // The Python fallback uses SHA-1's first four bytes. SHA-1 is not a direct
    // dependency of this crate, so the short deterministic tag uses SHA-256's
    // first four bytes: same length, different view only for names so long
    // that the hash branch is reached.
    let digest = Sha256::digest(value.as_bytes());
    hex::encode(&digest[..4])
}

/// Storage filename built from Telegram's file id and the original name.
pub fn build_media_filename(file_id: &str, original_name: &str, name_max_bytes: usize) -> String {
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
    let budget: i128 = name_max_bytes as i128
        - PART_SUFFIX_RESERVE as i128
        - prefix.len() as i128
        - ext.len() as i128;

    if budget <= 0 {
        let digest = short_digest(&safe_name);
        let fallback = format!("{safe_id}_{digest}{ext}");
        if fallback.len() <= name_max_bytes {
            return fallback;
        }
        let with_ext = format!("{safe_id}{ext}");
        if with_ext.len() <= name_max_bytes {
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
        let digest = short_digest(&safe_name);
        return format!("{safe_id}_{digest}{ext}");
    }
    format!("{safe_id}_{safe_stem}{ext}")
}

/// A name when the media carries no usable original name.
pub fn fallback_media_filename(
    telegram_file_id: Option<&str>,
    media_type: &str,
    mime_type: Option<&str>,
    message_id: i64,
) -> String {
    let guessed = mime_type.map(guess_extension);
    let extension = guessed
        .flatten()
        .or_else(|| {
            FALLBACK_EXTENSIONS
                .iter()
                .find(|(kind, _)| *kind == media_type)
                .map(|(_, ext)| ext.to_string())
        })
        .unwrap_or_else(|| "bin".to_string());

    match telegram_file_id {
        Some(id) => format!("{}.{extension}", id.replace(['/', '\\'], "_")),
        None => format!("{message_id}_{media_type}.{extension}"),
    }
}

fn guess_extension(mime: &str) -> Option<String> {
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let extension = match base.as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "video/mp4" => "mp4",
        "video/webm" => "webm",
        "video/quicktime" => "mov",
        "audio/ogg" | "audio/opus" => "ogg",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/mp4" => "m4a",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/json" => "json",
        "text/plain" => "txt",
        _ => return None,
    };
    Some(extension.to_string())
}

/// The MIME type as the archive stores it: lower-case, parameters removed.
pub fn normalize_mime(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn text_with_entities(value: &tl::enums::TextWithEntities) -> String {
    match value {
        tl::enums::TextWithEntities::Entities(text) => text.text.clone(),
    }
}

fn base64_bytes(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn geo_fields(geo: &tl::enums::GeoPoint) -> Value {
    match geo {
        tl::enums::GeoPoint::Point(point) => {
            let mut object = serde_json::Map::new();
            object.insert("lat".into(), json!(point.lat));
            object.insert("long".into(), json!(point.long));
            if let Some(radius) = point.accuracy_radius {
                object.insert("accuracy_radius".into(), json!(radius));
            }
            Value::Object(object)
        }
        tl::enums::GeoPoint::Empty => Value::Object(serde_json::Map::new()),
    }
}

fn poll_payload(media: &tl::types::MessageMediaPoll) -> Value {
    let tl::enums::Poll::Poll(poll) = &media.poll;
    let tl::enums::PollResults::Results(results) = &media.results;

    let answers: Vec<Value> = poll
        .answers
        .iter()
        .map(|answer| match answer {
            tl::enums::PollAnswer::Answer(answer) => json!({
                "text": text_with_entities(&answer.text),
                "option": base64_bytes(&answer.option),
            }),
            tl::enums::PollAnswer::InputPollAnswer(answer) => json!({
                "text": text_with_entities(&answer.text),
                "option": "",
            }),
        })
        .collect();

    let mut result_rows: Vec<Value> = Vec::new();
    if let Some(rows) = results.results.as_ref() {
        for row in rows {
            let tl::enums::PollAnswerVoters::Voters(voters) = row;
            result_rows.push(json!({
                "option": base64_bytes(&voters.option),
                "voters": voters.voters.unwrap_or(0),
                "correct": voters.correct,
            }));
        }
    }

    json!({
        "id": poll.id,
        "question": text_with_entities(&poll.question),
        "answers": answers,
        "closed": poll.closed,
        "public_voters": poll.public_voters,
        "multiple_choice": poll.multiple_choice,
        "quiz": poll.quiz,
        "results": {
            "total_voters": results.total_voters,
            "results": result_rows,
        },
    })
}

/// `raw_data` key and payload for metadata-only media and link previews.
///
/// Dispatch is on the wire enum, the same way the Python builders dispatch on
/// class names. `seen_at` only feeds the live-location timestamp.
pub fn extract_payload(
    media: &tl::enums::MessageMedia,
    seen_at: Option<NaiveDateTime>,
) -> Option<(String, Value)> {
    match media {
        tl::enums::MessageMedia::Contact(contact) => {
            let mut object = serde_json::Map::new();
            object.insert("first_name".into(), json!(contact.first_name));
            object.insert("last_name".into(), json!(contact.last_name));
            object.insert("phone_number".into(), json!(contact.phone_number));
            object.insert("vcard".into(), json!(contact.vcard));
            if contact.user_id != 0 {
                object.insert("user_id".into(), json!(contact.user_id));
            }
            Some(("contact".to_string(), Value::Object(object)))
        }
        tl::enums::MessageMedia::Geo(geo) => Some(("geo".into(), geo_fields(&geo.geo))),
        tl::enums::MessageMedia::GeoLive(geo) => {
            let mut object = geo_fields(&geo.geo);
            if let Value::Object(map) = &mut object {
                map.insert("period".into(), json!(geo.period));
                if let Some(heading) = geo.heading {
                    map.insert("heading".into(), json!(heading));
                }
                if let Some(radius) = geo.proximity_notification_radius {
                    map.insert("proximity_notification_radius".into(), json!(radius));
                }
                if let Some(at) = seen_at {
                    map.insert("at".into(), json!(util::format_naive(&at)));
                }
            }
            Some(("geo_live".into(), object))
        }
        tl::enums::MessageMedia::Venue(venue) => {
            let mut object = geo_fields(&venue.geo);
            if let Value::Object(map) = &mut object {
                map.insert("title".into(), json!(venue.title));
                map.insert("address".into(), json!(venue.address));
                map.insert("provider".into(), json!(venue.provider));
                map.insert("venue_id".into(), json!(venue.venue_id));
                map.insert("venue_type".into(), json!(venue.venue_type));
            }
            Some(("venue".into(), object))
        }
        tl::enums::MessageMedia::Dice(dice) => Some((
            "dice".into(),
            json!({"emoticon": dice.emoticon, "value": dice.value}),
        )),
        tl::enums::MessageMedia::Poll(poll) => Some(("poll".into(), poll_payload(poll))),
        tl::enums::MessageMedia::WebPage(webpage) => match &webpage.webpage {
            tl::enums::WebPage::Page(page) => {
                let mut object = serde_json::Map::new();
                for (key, value) in [("url", &page.url), ("display_url", &page.display_url)] {
                    if !value.is_empty() {
                        object.insert(key.into(), json!(value));
                    }
                }
                for (key, value) in [
                    ("site_name", &page.site_name),
                    ("title", &page.title),
                    ("description", &page.description),
                ] {
                    if let Some(value) = value {
                        if !value.is_empty() {
                            object.insert(key.into(), json!(value));
                        }
                    }
                }
                if object.is_empty() {
                    None
                } else {
                    Some(("webpage".into(), Value::Object(object)))
                }
            }
            _ => None,
        },
        _ => None,
    }
}

fn photo_dimensions(photo: &Photo) -> (Option<i64>, Option<i64>) {
    let thumbs = photo.thumbs();
    let largest = thumbs.iter().max_by_key(|thumb| thumb.size());
    match largest {
        Some(PhotoSize::Size(size)) => (Some(size.width as i64), Some(size.height as i64)),
        Some(PhotoSize::Cached(size)) => (Some(size.width as i64), Some(size.height as i64)),
        Some(PhotoSize::Progressive(size)) => (Some(size.width as i64), Some(size.height as i64)),
        _ => (None, None),
    }
}

fn document_from_raw(document: &tl::enums::Document) -> Option<Document> {
    let media = tl::types::MessageMediaDocument {
        nopremium: false,
        spoiler: false,
        video: false,
        round: false,
        voice: false,
        document: Some(document.clone()),
        alt_documents: None,
        video_cover: None,
        video_timestamp: None,
        ttl_seconds: None,
    };
    Some(Document::from_raw_media(media))
}

fn photo_from_raw(photo: &tl::enums::Photo) -> Photo {
    Photo::from_raw(photo.clone())
}

fn document_details(document: &Document, kind_hint: Option<&str>) -> MediaInfo {
    let mut kind = kind_hint.unwrap_or("document").to_string();
    let mime_type = document.mime_type().map(ToString::to_string);
    let mut width = None;
    let mut height = None;
    let mut duration = None;

    if kind_hint.is_none() {
        if let Some(tl::enums::Document::Document(raw)) = &document.raw.document {
            for attribute in &raw.attributes {
                match attribute {
                    tl::enums::DocumentAttribute::Sticker(sticker) => {
                        kind = "sticker".to_string();
                        let _ = sticker;
                    }
                    tl::enums::DocumentAttribute::Video(video) => {
                        width = Some(video.w as i64);
                        height = Some(video.h as i64);
                        duration = Some(video.duration.round() as i64);
                        kind = if video.round_message {
                            "video_note".to_string()
                        } else if document.is_animated() {
                            "animation".to_string()
                        } else {
                            "video".to_string()
                        };
                    }
                    tl::enums::DocumentAttribute::Audio(audio) => {
                        duration = Some(audio.duration as i64);
                        kind = if audio.voice {
                            "voice".to_string()
                        } else {
                            "audio".to_string()
                        };
                    }
                    tl::enums::DocumentAttribute::Animated if kind == "document" => {
                        kind = "animation".to_string();
                    }
                    _ => {}
                }
            }
        }
    } else if let Some((w, h)) = document.resolution() {
        width = Some(w as i64);
        height = Some(h as i64);
    }
    if duration.is_none() {
        duration = document.duration().map(|value| value.round() as i64);
    }

    let telegram_file_id = Some(document.id().to_string());
    let original_name = document.name().map(str::to_string);
    MediaInfo {
        kind,
        telegram_file_id,
        original_name,
        mime_type,
        file_size: document.size().map(|value| value as i64),
        width,
        height,
        duration,
        metadata_only: false,
        youtube_video: false,
    }
}

/// Classify the media grammers' high-level API exposes.
pub fn describe(media: &Media) -> Option<MediaInfo> {
    match media {
        Media::Photo(photo) => {
            let (width, height) = photo_dimensions(photo);
            Some(MediaInfo {
                kind: "photo".to_string(),
                telegram_file_id: Some(photo.id().to_string()),
                original_name: None,
                mime_type: Some("image/jpeg".to_string()),
                file_size: photo.size().map(|value| value as i64),
                width,
                height,
                duration: None,
                metadata_only: false,
                youtube_video: false,
            })
        }
        Media::Document(document) => Some(document_details(document, None)),
        Media::Sticker(sticker) => Some(document_details(&sticker.document, Some("sticker"))),
        Media::Contact(_) => Some(MediaInfo::metadata("contact")),
        Media::Poll(_) => Some(MediaInfo::metadata("poll")),
        Media::Geo(_) => Some(MediaInfo::metadata("geo")),
        Media::Dice(_) => Some(MediaInfo::metadata("dice")),
        Media::Venue(_) => Some(MediaInfo::metadata("venue")),
        Media::GeoLive(_) => Some(MediaInfo::metadata("geo_live")),
        Media::WebPage(webpage) => match &webpage.raw.webpage {
            tl::enums::WebPage::Page(page) => {
                if let Some(document) = page.document.as_ref().and_then(document_from_raw) {
                    let mut info = document_details(&document, Some("webpage"));
                    info.youtube_video = is_youtube_url(Some(page.url.as_str()));
                    Some(info)
                } else if let Some(photo) = page.photo.as_ref() {
                    let photo = photo_from_raw(photo);
                    let (width, height) = photo_dimensions(&photo);
                    Some(MediaInfo {
                        kind: "webpage".to_string(),
                        telegram_file_id: Some(photo.id().to_string()),
                        original_name: None,
                        mime_type: Some("image/jpeg".to_string()),
                        file_size: photo.size().map(|value| value as i64),
                        width,
                        height,
                        duration: None,
                        metadata_only: false,
                        youtube_video: false,
                    })
                } else {
                    None
                }
            }
            _ => None,
        },
        _ => None,
    }
}

fn is_youtube_url(url: Option<&str>) -> bool {
    let Some(raw) = url else { return false };
    let parsed = match url::Url::parse(raw) {
        Ok(parsed) => parsed,
        Err(_) => match url::Url::parse(&format!("https://{raw}")) {
            Ok(parsed) => parsed,
            Err(_) => return false,
        },
    };
    let host = match parsed.host_str() {
        Some(host) => host.trim_end_matches('.').to_ascii_lowercase(),
        None => return false,
    };
    const HOSTS: &[&str] = &[
        "youtube.com",
        "youtu.be",
        "youtube-nocookie.com",
        "youtubekids.com",
    ];
    HOSTS
        .iter()
        .any(|candidate| host == *candidate || host.ends_with(&format!(".{candidate}")))
}

/// The storage filename for this media, following the shared Python rules.
pub fn filename_for(info: &MediaInfo, cfg: &Config, message_id: i64) -> String {
    match (&info.telegram_file_id, &info.original_name) {
        (Some(file_id), Some(original)) => {
            build_media_filename(file_id, original, cfg.max_filename_bytes)
        }
        (None, Some(original)) => sanitize_media_filename(original),
        _ => fallback_media_filename(
            info.telegram_file_id.as_deref(),
            &info.kind,
            info.mime_type.as_deref(),
            message_id,
        ),
    }
}

/// The `DOWNLOAD_DOCUMENT_MIME_TYPES` / extension gate for a document.
fn document_mime_allowed(
    mime_types: &BTreeSet<String>,
    extensions: &BTreeSet<String>,
    mime_type: Option<&str>,
    original_name: Option<&str>,
) -> bool {
    if mime_types.is_empty() {
        return true;
    }
    if let Some(mime) = mime_type {
        if mime_types.contains(&normalize_mime(mime)) {
            return true;
        }
    }
    if let Some(name) = original_name {
        if let Some((_, extension)) = name.rsplit_once('.') {
            let extension = format!(".{}", extension.to_ascii_lowercase());
            if extensions.contains(&extension) {
                return true;
            }
        }
    }
    false
}

/// The DOWNLOAD_MEDIA_TYPES / DOWNLOAD_DOCUMENT_MIME_TYPES gate.
pub fn media_download_allowed(cfg: &Config, info: &MediaInfo) -> bool {
    if info.metadata_only {
        return true;
    }
    if !cfg.download_media_types.is_empty() && !cfg.download_media_types.contains(&info.kind) {
        return false;
    }
    if info.kind == "document" && !cfg.download_document_mime_types.is_empty() {
        return document_mime_allowed(
            &cfg.download_document_mime_types,
            &cfg.download_document_mime_extensions,
            info.mime_type.as_deref(),
            info.original_name.as_deref(),
        );
    }
    true
}

/// The object whose `.photo`/`.document` carries the file. Link previews keep
/// theirs on the embedded page, so they are unwrapped here.
fn downloadable_media(media: &Media) -> Option<Media> {
    match media {
        Media::WebPage(webpage) => match &webpage.raw.webpage {
            tl::enums::WebPage::Page(page) => {
                if let Some(document) = page.document.as_ref().and_then(document_from_raw) {
                    Some(Media::Document(document))
                } else {
                    page.photo
                        .as_ref()
                        .map(|photo| Media::Photo(photo_from_raw(photo)))
                }
            }
            _ => None,
        },
        _ => Some(media.clone()),
    }
}

fn media_id(chat_id: i64, message_id: i64, media_type: &str) -> String {
    format!("{chat_id}_{message_id}_{media_type}")
}

fn failed_row(
    chat_id: i64,
    message_id: i64,
    info: &MediaInfo,
    filename: Option<String>,
    download_attempts: i64,
) -> MediaRow {
    MediaRow {
        id: media_id(chat_id, message_id, &info.kind),
        message_id,
        chat_id,
        kind: info.kind.clone(),
        file_path: None,
        file_name: filename,
        file_size: info.file_size,
        mime_type: info.mime_type.clone(),
        width: info.width,
        height: info.height,
        duration: info.duration,
        content_hash: None,
        downloaded: false,
        download_attempts,
        skip_reason: None,
        download_date: None,
        telegram_file_id: info.telegram_file_id.clone(),
        freshly_downloaded: false,
    }
}

fn metadata_row(chat_id: i64, message_id: i64, info: &MediaInfo, skip: Option<&str>) -> MediaRow {
    MediaRow {
        id: media_id(chat_id, message_id, &info.kind),
        message_id,
        chat_id,
        kind: info.kind.clone(),
        file_path: None,
        file_name: None,
        file_size: if info.metadata_only {
            Some(0)
        } else {
            info.file_size
        },
        mime_type: info.mime_type.clone(),
        width: info.width,
        height: info.height,
        duration: info.duration,
        content_hash: None,
        downloaded: false,
        download_attempts: 0,
        skip_reason: skip.map(str::to_string),
        download_date: None,
        telegram_file_id: info.telegram_file_id.clone(),
        freshly_downloaded: false,
    }
}

fn hash_file(path: &Path) -> Option<String> {
    util::sha256_file_chunked(path)
}

/// How many download attempts one file gets in this run.
fn media_refresh_max_attempts() -> u32 {
    clamp_media_attempts(util::env_int(
        "MEDIA_REFRESH_MAX_ATTEMPTS",
        MEDIA_REFRESH_MAX_ATTEMPTS_DEFAULT,
    ))
}

fn clamp_media_attempts(value: i64) -> u32 {
    value.clamp(1, MEDIA_REFRESH_MAX_ATTEMPTS_LIMIT) as u32
}

fn media_refresh_timeout() -> Duration {
    let seconds = util::env_int(
        "MEDIA_REFRESH_TIMEOUT_SECONDS",
        MEDIA_REFRESH_TIMEOUT_SECONDS_DEFAULT,
    )
    .clamp(1, MEDIA_REFRESH_TIMEOUT_SECONDS_LIMIT);
    Duration::from_secs(seconds as u64)
}

/// Pause between two attempts: `0.5s * 2^(attempt-1)` plus up to 0.5s jitter.
///
/// `attempt` is the 1-based number of the attempt that just failed, so the
/// first retry waits ~0.5s and the second ~1s. The cap keeps a long file's
/// exhausted budget from turning into a multi-minute stall.
fn backoff(attempt: u32) -> Duration {
    let exponent = attempt.saturating_sub(1).min(16);
    let base = (MEDIA_RETRY_BACKOFF_BASE_SECONDS * 2f64.powi(exponent as i32))
        .min(MEDIA_RETRY_BACKOFF_MAX_SECONDS);
    let jitter = rand::rng().random_range(0.0..MEDIA_RETRY_BACKOFF_JITTER_SECONDS);
    Duration::from_secs_f64(base + jitter)
}

/// RPC names worth retrying after re-fetching the message.
///
/// Mirrors Python's `FileReferenceExpiredError` plus `is_media_location_error`:
/// an expired/invalid reference is fixed by a refresh, and `LOCATION_*` is the
/// transient server-side storage condition Telegram documents as
/// "re-fetch the message and retry". Matching is exact, never a substring.
fn is_refreshable_rpc(name: &str) -> bool {
    matches!(
        name,
        "FILE_REFERENCE_EXPIRED"
            | "FILE_REFERENCE_INVALID"
            | "LOCATION_NOT_AVAILABLE"
            | "LOCATION_INVALID"
    )
}

/// Whether this download error can be cured by a fresh message reference.
pub(super) fn should_refresh(error: &InvocationError) -> bool {
    connection::rpc_error_in_chain(error).is_some_and(|rpc| is_refreshable_rpc(&rpc.name))
}

/// Whether a finished download is shorter than the byte count Telegram declared.
///
/// Python's `check_complete_download` only tests `actual < declared`: there is
/// no percentage tolerance and a larger file is accepted. Only photos and
/// documents carry a declared size, so a metadata-only kind can never be short.
fn is_short_download(declared: Option<i64>, actual: i64, kind: &str) -> bool {
    if METADATA_ONLY.contains(&kind) {
        return false;
    }
    matches!(declared, Some(declared) if declared > 0 && actual < declared)
}

/// Telegram's largest `upload.getFile` request, used for every transfer chunk.
///
/// Resume alignment is to this size, so at most one partial chunk is re-fetched
/// after a flood when the iterator is reopened.
const DOWNLOAD_CHUNK_SIZE: i32 = 512 * 1024;

/// How a pre-existing `.part` file maps onto a resumed transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartPlan {
    /// No usable prefix: start at byte zero (the file is truncated).
    Restart,
    /// The part already holds exactly the declared size; finalize it offline.
    Complete,
    /// Keep `keep` aligned bytes and start the iterator `skip` chunks in.
    Resume { keep: u64, skip: i32 },
}

/// The deterministic sibling a download writes before it is finalized.
///
/// Deliberately no pid component: a crashed or rate-limited run leaves bytes a
/// later run can resume instead of re-fetching the file from zero.
fn part_path(target: &Path) -> PathBuf {
    let mut name = target.as_os_str().to_os_string();
    name.push(".part");
    PathBuf::from(name)
}

fn part_len(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|metadata| metadata.len())
}

/// Byte offset -> iterator chunk skip, truncating a trailing partial chunk.
///
/// grammers can only seek by whole chunks, so `part_bytes` is rounded down to
/// the last full chunk; the leftover bytes are discarded before the resume.
fn resume_plan(part_bytes: u64, chunk_size: i32) -> (u64, i32) {
    let chunk = u64::try_from(chunk_size).unwrap_or(0);
    if chunk == 0 {
        return (0, 0);
    }
    let chunks = part_bytes / chunk;
    let skip = i32::try_from(chunks).unwrap_or(i32::MAX);
    (chunks * chunk, skip)
}

/// Decide what to do with an existing part before one attempt.
///
/// A part larger than Telegram's declared size cannot be a prefix of this file
/// (and may be left over from a different one), so it is discarded. An exact
/// match is already complete; only a strictly smaller part is resumable.
fn plan_part(part_bytes: Option<u64>, declared: Option<i64>, chunk_size: i32) -> PartPlan {
    let Some(len) = part_bytes else {
        return PartPlan::Restart;
    };
    if let Some(declared) = declared.filter(|value| *value > 0) {
        let declared = declared as u64;
        if len > declared {
            return PartPlan::Restart;
        }
        if len == declared {
            return PartPlan::Complete;
        }
    }
    let (keep, skip) = resume_plan(len, chunk_size);
    PartPlan::Resume { keep, skip }
}

/// Whether `MEDIA_MAX_DOWNLOAD_ATTEMPTS` has already given up on this row.
fn attempts_exhausted(previous: i64, max: i64) -> bool {
    max <= 0 || previous >= max
}

/// Charge one failed run only when that run made no progress.
///
/// A run that wrote at least one byte advanced the part; charging the lifetime
/// attempt cap for it would abandon a 63 %/94 % part after five transient
/// proxy failures while a future run could still finish it. A run that added
/// nothing is a genuinely consumed attempt and counts as before.
fn attempts_after_failure(previous: i64, made_progress: bool) -> i64 {
    if made_progress {
        previous.max(0)
    } else {
        previous.max(0).saturating_add(1)
    }
}

/// Whether the part grew during this run.
fn part_grew_since(part: &Path, start_bytes: u64) -> bool {
    part_len(part).unwrap_or(0) > start_bytes
}

/// Why media downloads stopped for this run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaCapacityStop {
    /// The media filesystem would drop below `MEDIA_DISK_RESERVE_MB`.
    DiskReserve,
    /// `MEDIA_RUN_BUDGET_GB` is spent.
    RunBudget,
}

impl MediaCapacityStop {
    fn describe(self) -> &'static str {
        match self {
            Self::DiskReserve => "free disk reserve reached",
            Self::RunBudget => "per-run media byte budget spent",
        }
    }
}

/// Pure capacity decision, separate from global run state for testability.
///
/// `next_bytes` is the declared (or remaining) size of the file about to start;
/// `free_bytes=None` means the platform could not report it, in which case only
/// the byte budget applies. A non-positive `run_cap` disables the budget.
pub fn media_capacity_stop(
    free_bytes: Option<u64>,
    reserve_bytes: u64,
    run_bytes: u64,
    run_cap: u64,
    next_bytes: u64,
) -> Option<MediaCapacityStop> {
    if run_cap > 0 && run_bytes >= run_cap {
        return Some(MediaCapacityStop::RunBudget);
    }
    if let Some(free) = free_bytes {
        if free < reserve_bytes.saturating_add(next_bytes) {
            return Some(MediaCapacityStop::DiskReserve);
        }
    }
    if run_cap > 0 && run_bytes.saturating_add(next_bytes) > run_cap {
        return Some(MediaCapacityStop::RunBudget);
    }
    None
}

static MEDIA_RUN_BYTES: AtomicU64 = AtomicU64::new(0);
static MEDIA_CAPACITY_WARNING_LOGGED: AtomicBool = AtomicBool::new(false);
static MEDIA_CAPACITY_PAUSED: AtomicBool = AtomicBool::new(false);

/// Reset the per-run media budget and warning latch at the start of a backup.
pub fn reset_media_capacity_guard() {
    MEDIA_RUN_BYTES.store(0, Ordering::Relaxed);
    MEDIA_CAPACITY_WARNING_LOGGED.store(false, Ordering::Relaxed);
    MEDIA_CAPACITY_PAUSED.store(false, Ordering::Relaxed);
}

/// Clear only the per-run pause latch so the next capacity check can see a
/// recovered disk. The byte counter and warning latch stay: the run budget is
/// not reset. The idle request worker calls this between lock-held batches.
pub fn reset_media_capacity_pause() {
    MEDIA_CAPACITY_PAUSED.store(false, Ordering::Relaxed);
}

/// Bytes still available on the filesystem holding `path`.
#[cfg(unix)]
fn available_disk_bytes(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: `statvfs` only fills the provided struct; the path is a valid
    // NUL-terminated C string that outlives the call.
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) } == 0;
    if !ok {
        return None;
    }
    let bytes = (stats.f_bavail as u128).saturating_mul(stats.f_frsize as u128);
    Some(u64::try_from(bytes).unwrap_or(u64::MAX))
}

#[cfg(not(unix))]
fn available_disk_bytes(_path: &Path) -> Option<u64> {
    None
}

/// Check the capacity guard before starting one media download.
///
/// Once tripped the guard stays latched for this run so the sweep can continue
/// inserting message/media rows without probing the filesystem per file. The
/// rows stay pending with the attempt counter untouched, so a later run with
/// free space retries them.
fn media_capacity_allows(cfg: &Config, next_bytes: u64) -> bool {
    if MEDIA_CAPACITY_PAUSED.load(Ordering::Relaxed) {
        return false;
    }
    let free = available_disk_bytes(&cfg.media_path);
    let run_bytes = MEDIA_RUN_BYTES.load(Ordering::Relaxed);
    let stop = media_capacity_stop(
        free,
        cfg.media_disk_reserve_bytes(),
        run_bytes,
        cfg.media_run_budget_bytes(),
        next_bytes,
    );
    let Some(stop) = stop else {
        return true;
    };
    MEDIA_CAPACITY_PAUSED.store(true, Ordering::Relaxed);
    if !MEDIA_CAPACITY_WARNING_LOGGED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            "Media downloads paused for this run ({}): free={free:?} reserve={} \
             run_bytes={run_bytes} run_cap={} next={next_bytes}; media rows stay pending \
             and new media work is held for the rest of this run",
            stop.describe(),
            cfg.media_disk_reserve_bytes(),
            cfg.media_run_budget_bytes(),
        );
    }
    false
}

/// Whether the capacity policy authorizes releasing historical `oversize`
/// reasons so those rows can become pending again.
///
/// Off by default via `MEDIA_ALLOW_OVERSIZE`. Even when enabled, the whole
/// released set must fit above the free-space reserve; otherwise the reasons
/// stay in place and the caller logs a deferral instead of starting an
/// open-ended 863 GB download.
pub fn oversize_release_allowed(
    enabled: bool,
    oversize_bytes: u64,
    free_bytes: Option<u64>,
    reserve_bytes: u64,
) -> bool {
    if !enabled {
        return false;
    }
    if oversize_bytes == 0 {
        return true;
    }
    let Some(free) = free_bytes else {
        return false;
    };
    let Some(headroom) = free.checked_sub(reserve_bytes) else {
        return false;
    };
    oversize_bytes <= headroom
}

/// Whether the run is already paused (used before selecting pending rows).
pub fn media_capacity_paused(cfg: &Config) -> bool {
    !media_capacity_allows(cfg, 0)
}

/// Account the bytes of a finalized media file against the run budget.
pub fn record_media_download(bytes: i64) {
    if bytes > 0 {
        MEDIA_RUN_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
    }
}

/// Whether a stored media row must hold the message cursor behind it.
///
/// Only an actionable pending download blocks: `downloaded = 0`, no explicit
/// operator/filter reason, a real file kind, and attempts still below the
/// lifetime cap. An `oversize`/`filtered` decision and an exhausted-attempt
/// row are terminal for the sweep, so they must not stall it forever. A
/// metadata-only row carries no file and never blocks.
pub fn media_row_blocks_cursor(row: &MediaRow, max_attempts: i64) -> bool {
    !row.downloaded
        && row.skip_reason.is_none()
        && !METADATA_ONLY.contains(&row.kind.as_str())
        && !attempts_exhausted(row.download_attempts, max_attempts)
}

/// `DOWNLOAD_TIMEOUT_SECONDS`, where non-positive disables the bound.
pub(super) fn attempt_timeout(seconds: i64) -> Option<Duration> {
    if seconds > 0 {
        Some(Duration::from_secs(seconds as u64))
    } else {
        None
    }
}

/// `MEDIA_FLOOD_SLEEP_THRESHOLD`: a flood at or below it keeps the transfer
/// alive and resumes from the part's current offset.
fn flood_resume_allowed(seconds: u64, threshold: i64) -> bool {
    threshold > 0 && i64::try_from(seconds).unwrap_or(i64::MAX) <= threshold
}

fn flood_exceeds_max_wait(seconds: u64, max_wait_seconds: i64) -> bool {
    i64::try_from(seconds).unwrap_or(i64::MAX) > max_wait_seconds
}

/// Sleep inside one attempt: the server's wait plus Python's 0.5..2.0s jitter.
pub(super) fn flood_resume_delay(seconds: u64) -> Duration {
    let jitter = rand::rng().random_range(0.5..2.0);
    Duration::from_secs_f64(seconds as f64 + jitter)
}

/// What an above-threshold flood does to the surrounding media attempt loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FloodDecision {
    /// At or below `MEDIA_FLOOD_SLEEP_THRESHOLD`: sleep and resume in place
    /// without spending a media attempt, like Telethon's in-request sleep.
    Absorb,
    /// Above the threshold but legal: sleep with the outer retry policy and
    /// spend one `MEDIA_REFRESH_MAX_ATTEMPTS` slot, resuming from the part.
    Retry,
    /// `MAX_FLOOD_WAIT_SECONDS` or the media attempt cap is exceeded.
    Stop,
}

/// Decide what a FloodWait does, given the configured thresholds and attempt.
pub(super) fn flood_decision(
    seconds: u64,
    threshold: i64,
    max_wait_seconds: i64,
    attempt: u32,
    max_attempts: u32,
) -> FloodDecision {
    if flood_exceeds_max_wait(seconds, max_wait_seconds) {
        return FloodDecision::Stop;
    }
    if flood_resume_allowed(seconds, threshold) {
        return FloodDecision::Absorb;
    }
    if attempt >= max_attempts {
        FloodDecision::Stop
    } else {
        FloodDecision::Retry
    }
}

/// The connection helper's exponential flood floor: `min * 2^(retries-1)`,
/// capped at `max` (same formula as `connection::flood_backoff`, kept local
/// because this module must not change the connection policy).
fn flood_backoff_seconds(retries: u32, min_seconds: f64, max_seconds: f64) -> f64 {
    let exponent = retries.saturating_sub(1);
    let factor = 2f64.powi(i32::try_from(exponent).unwrap_or(i32::MAX));
    (min_seconds * factor).min(max_seconds)
}

/// Outside-the-threshold flood sleep: `max(seconds, backoff) + 0.5..2.0s`.
fn flood_retry_delay(seconds: u64, retries: u32, min_seconds: f64, max_seconds: f64) -> Duration {
    let backoff = flood_backoff_seconds(retries, min_seconds, max_seconds);
    let jitter = rand::rng().random_range(0.5..2.0);
    Duration::try_from_secs_f64((seconds as f64).max(backoff) + jitter)
        .unwrap_or(Duration::from_secs(seconds))
}

fn open_download(
    client: &Client,
    media: &Media,
    chunk_size: i32,
    skip_chunks: i32,
) -> DownloadIter {
    let iter = client.iter_download(media).chunk_size(chunk_size);
    if skip_chunks > 0 {
        // `skip_chunks` offsets by `chunk_size * n`, so it must be applied while
        // the iterator still has the transfer's chunk size.
        iter.skip_chunks(skip_chunks)
    } else {
        iter
    }
}

/// Why one transfer attempt stopped before the part was complete.
#[derive(Debug)]
pub(super) enum TransferFailure {
    /// FloodWait above the in-request threshold: the outer attempt loop sleeps
    /// with the flood policy, spends one media attempt, and resumes the part.
    FloodRetry { seconds: u64, reason: String },
    /// FloodWait above `MAX_FLOOD_WAIT_SECONDS`, or the media attempt budget is
    /// already spent: leave the part and the row for a future run.
    FloodStop(String),
    /// `DOWNLOAD_TIMEOUT_SECONDS` expired while waiting for one chunk.
    Timeout(String),
    /// An expired/invalid reference or unavailable location: refresh and resume.
    Refresh(String),
    /// The parallel chunk path cannot serve this file (wrong chunk shape,
    /// unusable configuration): fall back to single-stream for this file
    /// without spending an attempt, like Python `ParallelDownloadUnavailable`.
    Unavailable(String),
    /// Any other error (RPC, transport, local write).
    Fatal(String),
}

/// One sequential transfer into `part`, resumable across in-transfer floods.
///
/// On success the file is flushed and left at `part`; the caller checks the
/// declared size and finalizes it. Every error keeps the bytes written so far
/// except when the caller decides the media is gone.
async fn transfer_to_part(
    client: &Client,
    cfg: &Config,
    media: &Media,
    part: &Path,
    declared: Option<i64>,
    plan: PartPlan,
    attempt: u32,
    max_attempts: u32,
) -> std::result::Result<(), TransferFailure> {
    let (keep, skip) = match plan {
        PartPlan::Complete => return Ok(()),
        PartPlan::Restart => (0, 0),
        PartPlan::Resume { keep, skip } => (keep, skip),
    };

    let mut file = tokio::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(part)
        .await
        .map_err(|error| TransferFailure::Fatal(format!("opening {}: {error}", part.display())))?;
    file.set_len(keep)
        .await
        .map_err(|error| TransferFailure::Fatal(format!("truncating part file: {error}")))?;
    file.seek(SeekFrom::Start(keep))
        .await
        .map_err(|error| TransferFailure::Fatal(format!("seeking part file: {error}")))?;

    let mut written = keep;
    let timeout = attempt_timeout(cfg.download_timeout_seconds);
    let mut iter = open_download(client, media, DOWNLOAD_CHUNK_SIZE, skip);

    loop {
        let next = match timeout {
            Some(limit) => match tokio::time::timeout(limit, iter.next()).await {
                Ok(result) => result,
                Err(_) => {
                    return Err(TransferFailure::Timeout(format!(
                        "no chunk within {limit:?}"
                    )));
                }
            },
            None => iter.next().await,
        };

        let chunk = match next {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(error) => {
                let flood_seconds = connection::rpc_error_in_chain(&error).and_then(|rpc| {
                    connection::flood_wait_seconds(&InvocationError::Rpc(rpc.clone()))
                });
                if let Some(seconds) = flood_seconds {
                    let decision = flood_decision(
                        seconds,
                        cfg.media_flood_sleep_threshold,
                        cfg.max_flood_wait_seconds,
                        attempt,
                        max_attempts,
                    );
                    if decision == FloodDecision::Stop {
                        return Err(TransferFailure::FloodStop(format!(
                            "FloodWait of {seconds}s (threshold {}s, max {}s, \
                             attempt {attempt}/{max_attempts})",
                            cfg.media_flood_sleep_threshold, cfg.max_flood_wait_seconds
                        )));
                    }
                    if decision == FloodDecision::Retry {
                        // Leave the bytes for the next attempt; it truncates any
                        // partial chunk and reopens the iterator at that offset.
                        file.flush().await.map_err(|error| {
                            TransferFailure::Fatal(format!("flushing part file: {error}"))
                        })?;
                        return Err(TransferFailure::FloodRetry {
                            seconds,
                            reason: format!(
                                "FloodWait of {seconds}s above the {}s in-request threshold",
                                cfg.media_flood_sleep_threshold
                            ),
                        });
                    }
                    // The part may end mid-chunk; truncate it before reopening
                    // the iterator at the last whole chunk.
                    file.flush().await.map_err(|error| {
                        TransferFailure::Fatal(format!("flushing part file: {error}"))
                    })?;
                    let (keep, skip) = resume_plan(written, DOWNLOAD_CHUNK_SIZE);
                    file.set_len(keep).await.map_err(|error| {
                        TransferFailure::Fatal(format!("truncating part file: {error}"))
                    })?;
                    file.seek(SeekFrom::Start(keep)).await.map_err(|error| {
                        TransferFailure::Fatal(format!("seeking part file: {error}"))
                    })?;
                    written = keep;
                    tracing::warn!(
                        "Media FloodWait of {seconds}s absorbed (<= {}s); resuming at byte {written}",
                        cfg.media_flood_sleep_threshold
                    );
                    tokio::time::sleep(flood_resume_delay(seconds)).await;
                    iter = open_download(client, media, DOWNLOAD_CHUNK_SIZE, skip);
                    continue;
                }
                let reason = format!("{error}");
                return Err(if should_refresh(&error) {
                    TransferFailure::Refresh(reason)
                } else {
                    TransferFailure::Fatal(reason)
                });
            }
        };

        // The iterator should stop at the declared size, but never let a stale
        // server response push the part past it.
        let chunk = match declared.filter(|value| *value > 0) {
            Some(declared) if written + chunk.len() as u64 > declared as u64 => {
                let remaining = declared as u64 - written;
                &chunk[..remaining as usize]
            }
            _ => chunk.as_slice(),
        };
        if let Err(error) = file.write_all(chunk).await {
            return Err(TransferFailure::Fatal(format!(
                "writing part file: {error}"
            )));
        }
        written += chunk.len() as u64;
        if declared.is_some_and(|value| value > 0 && written >= value as u64) {
            break;
        }
    }

    file.flush()
        .await
        .map_err(|error| TransferFailure::Fatal(format!("flushing part file: {error}")))?;
    drop(file);
    Ok(())
}

/// What a message re-fetch produced.
enum RefreshOutcome {
    /// The message (and its media) came back with a new reference/location.
    Fresh(Box<Media>, Box<MediaInfo>),
    /// The message is gone, or no longer carries downloadable media.
    Gone,
    /// The refresh call itself failed; retry with the current reference.
    Failed,
}

/// The reference a refresh must use: the message's session-backed one when the
/// caller had it, else the ambient fallback.
///
/// Only users and basic groups are addressable by message id alone; a channel
/// refresh needs the access hash the session holds, which is why callers with a
/// `Message` pass `peer_ref()` down.
fn refresh_peer(peer: Option<PeerRef>, chat_id: i64) -> Option<PeerRef> {
    peer.or_else(|| connection::ambient_peer_ref(chat_id))
}

/// Re-fetch one message so Telegram issues an updated media reference/location.
///
/// Bounded by [`media_refresh_timeout`] and best-effort: a failed refresh is
/// reported as [`RefreshOutcome::Failed`] so the retry loop keeps going with
/// the reference it has, exactly like Python's "retrying anyway".
async fn refresh_message_media(
    client: &Client,
    peer: Option<PeerRef>,
    chat_id: i64,
    message_id: i64,
) -> RefreshOutcome {
    let Some(peer) = refresh_peer(peer, chat_id) else {
        return RefreshOutcome::Failed;
    };
    let Ok(id) = i32::try_from(message_id) else {
        return RefreshOutcome::Gone;
    };
    let refreshed = match connection::get_messages_by_id_with_retry_timeout(
        client,
        peer,
        &[id],
        media_refresh_timeout(),
    )
    .await
    {
        Ok(mut messages) => messages.pop().flatten(),
        Err(error) => {
            tracing::debug!("Could not refresh media reference: {error}");
            return RefreshOutcome::Failed;
        }
    };
    let Some(message) = refreshed else {
        return RefreshOutcome::Gone;
    };
    let Some(media) = message.media() else {
        return RefreshOutcome::Gone;
    };
    let Some(info) = describe(&media) else {
        return RefreshOutcome::Gone;
    };
    match downloadable_media(&media) {
        Some(download) => RefreshOutcome::Fresh(Box::new(download), Box::new(info)),
        None => RefreshOutcome::Gone,
    }
}

/// Download (or reuse) this media and return the row to persist.
///
/// One file gets [`media_refresh_max_attempts`] sequential attempts into a
/// deterministic `<target>.part`. A refreshable Telegram error
/// (`FILE_REFERENCE_EXPIRED`, `FILE_REFERENCE_INVALID`, `LOCATION_NOT_AVAILABLE`,
/// `LOCATION_INVALID`) re-fetches the message and resumes from the part, and a
/// short transfer is retried within the same budget. Floods at or below
/// `MEDIA_FLOOD_SLEEP_THRESHOLD` are slept inside one attempt; larger ones end
/// this run and leave the part for a future run. `DOWNLOAD_TIMEOUT_SECONDS`
/// bounds each chunk read (0 disables it).
///
/// A row whose `download_attempts` already reached
/// `MEDIA_MAX_DOWNLOAD_ATTEMPTS` is returned as-is without touching the
/// network. A failed run writes `previous + 1`, a success writes 0.
///
/// `None` means the archive deliberately stores nothing for this media (a
/// YouTube link-preview video the operator did not ask for). Download failures
/// still return a row with `downloaded = false` so the next run retries it.
pub async fn download_for_message(
    downloads: &DownloadPool,
    cfg: &Config,
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
    media: &Media,
    info: &MediaInfo,
) -> Option<MediaRow> {
    download_for_message_with_peer(
        downloads, cfg, db, account_id, chat_id, message_id, media, info, None,
    )
    .await
}

/// [`download_for_message`] with the message's session-backed peer reference.
///
/// A media refresh re-fetches the message by id, and for a channel that request
/// needs the access hash only the session holds. Callers that have the message
/// pass `message.peer_ref()`; without it the refresh falls back to an ambient
/// reference, which only works for users and basic groups.
pub async fn download_for_message_with_peer(
    downloads: &DownloadPool,
    cfg: &Config,
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
    media: &Media,
    info: &MediaInfo,
    peer: Option<PeerRef>,
) -> Option<MediaRow> {
    let filename = filename_for(info, cfg, message_id);

    if info.metadata_only {
        return Some(metadata_row(chat_id, message_id, info, None));
    }
    if !media_download_allowed(cfg, info) {
        return Some(metadata_row(chat_id, message_id, info, Some("filtered")));
    }
    if info.youtube_video && !cfg.download_youtube_videos {
        return None;
    }

    if let Some(size) = info.file_size {
        let max = cfg.max_media_size_bytes();
        if size > max {
            return Some(metadata_row(chat_id, message_id, info, Some("oversize")));
        }
    }

    let chat_dir = cfg.media_path.join(chat_id.to_string());
    let target = chat_dir.join(&filename);
    let part = part_path(&target);

    if let Ok(metadata) = std::fs::metadata(&target) {
        if metadata.len() > 0 {
            // The final file is already here; a leftover part cannot add anything.
            let _ = std::fs::remove_file(&part);
            let content_hash = hash_file(&target);
            return Some(MediaRow {
                id: media_id(chat_id, message_id, &info.kind),
                message_id,
                chat_id,
                kind: info.kind.clone(),
                file_path: Some(target.to_string_lossy().into_owned()),
                file_name: Some(filename),
                file_size: Some(metadata.len() as i64),
                mime_type: info.mime_type.clone(),
                width: info.width,
                height: info.height,
                duration: info.duration,
                content_hash,
                downloaded: true,
                download_attempts: 0,
                skip_reason: None,
                download_date: Some(util::now_naive()),
                telegram_file_id: info.telegram_file_id.clone(),
                freshly_downloaded: false,
            });
        }
    }

    let row_id = media_id(chat_id, message_id, &info.kind);
    let previous_attempts = match store::get_media_download_attempts(db, account_id, &row_id).await
    {
        Ok(value) => value.unwrap_or(0),
        Err(error) => {
            tracing::warn!("Could not read media download attempts: {error}");
            0
        }
    };
    // A part that already holds the declared bytes needs only finalizing; that
    // is not a download, so the attempt cap must not strand it forever.
    let part_complete =
        plan_part(part_len(&part), info.file_size, DOWNLOAD_CHUNK_SIZE) == PartPlan::Complete;
    if !part_complete && attempts_exhausted(previous_attempts, cfg.max_media_download_attempts) {
        let held = part_len(&part).unwrap_or(0);
        if held > 0 {
            tracing::warn!(
                "Media download skipped ({}) after {previous_attempts} failed attempt(s) \
                 (MEDIA_MAX_DOWNLOAD_ATTEMPTS={}), but its .part still holds {held} byte(s); \
                 not deleting it — review the row or raise MEDIA_MAX_DOWNLOAD_ATTEMPTS",
                info.kind,
                cfg.max_media_download_attempts
            );
        } else {
            tracing::warn!(
                "Media download skipped ({}) after {previous_attempts} failed attempt(s) \
                 (MEDIA_MAX_DOWNLOAD_ATTEMPTS={}); leaving it as-is",
                info.kind,
                cfg.max_media_download_attempts
            );
        }
        return Some(failed_row(
            chat_id,
            message_id,
            info,
            Some(filename),
            previous_attempts,
        ));
    }

    let next_bytes = info
        .file_size
        .and_then(|size| u64::try_from(size).ok())
        .unwrap_or(0)
        .saturating_sub(part_len(&part).unwrap_or(0));
    if !media_capacity_allows(cfg, next_bytes) {
        // Capacity pause is a run-level condition, not a failed attempt: keep
        // the counter and the part, and let the next run retry.
        return Some(failed_row(
            chat_id,
            message_id,
            info,
            Some(filename),
            previous_attempts,
        ));
    }

    if let Err(error) = std::fs::create_dir_all(&chat_dir) {
        tracing::warn!("Could not create media directory: {error}");
        return Some(failed_row(
            chat_id,
            message_id,
            info,
            Some(filename),
            attempts_after_failure(previous_attempts, false),
        ));
    }

    let mut download = match downloadable_media(media) {
        Some(value) => value,
        None => {
            // No file on the message any more: this part can never be finished.
            let _ = std::fs::remove_file(&part);
            return Some(failed_row(
                chat_id,
                message_id,
                info,
                Some(filename),
                attempts_after_failure(previous_attempts, false),
            ));
        }
    };

    let max_attempts = media_refresh_max_attempts();
    let start_part_bytes = part_len(&part).unwrap_or(0);
    let mut attempt = 1u32;
    let mut current_info = info.clone();
    // Once the parallel path reports itself unusable for this file, the rest of
    // its attempts stay on the proven single-stream path (Python
    // `_fetch_media_bytes` falls back for the file, not just one chunk).
    let mut parallel_allowed = true;
    loop {
        let declared = current_info.file_size;
        let plan = plan_part(part_len(&part), declared, DOWNLOAD_CHUNK_SIZE);
        if plan == PartPlan::Complete {
            tracing::debug!("Media part already holds the declared size; finalizing");
            break;
        }

        let failure: Option<String>;
        let mut refreshable = false;
        let use_parallel = parallel_allowed
            && parallel::should_parallelize(cfg, downloads, &download, &current_info);
        let keep = match plan {
            PartPlan::Restart => 0,
            PartPlan::Resume { keep, .. } => keep,
            // `Complete` returned above, so this arm cannot be reached.
            PartPlan::Complete => 0,
        };
        let outcome = match (use_parallel, declared.filter(|value| *value > 0)) {
            (true, Some(declared_size)) => {
                parallel::transfer_to_part(
                    downloads,
                    cfg,
                    &download,
                    &part,
                    declared_size,
                    keep,
                    attempt,
                    max_attempts,
                )
                .await
            }
            _ => {
                transfer_to_part(
                    downloads.primary(),
                    cfg,
                    &download,
                    &part,
                    declared,
                    plan,
                    attempt,
                    max_attempts,
                )
                .await
            }
        };
        if let Err(TransferFailure::Unavailable(reason)) = &outcome {
            tracing::info!(
                "Parallel download not applicable for {}; falling back to single-stream: {reason}",
                current_info.kind
            );
            parallel_allowed = false;
            // No attempt is spent: the single-stream attempt resumes from the
            // valid `.part` prefix that the parallel path may have left.
            continue;
        }
        match outcome {
            Ok(()) => {
                let actual = part_len(&part).map(|value| value as i64).unwrap_or(-1);
                if is_short_download(current_info.file_size, actual, &current_info.kind) {
                    failure = Some(format!(
                        "download stopped at {actual} of {} bytes",
                        current_info.file_size.unwrap_or(0)
                    ));
                } else {
                    break;
                }
            }
            Err(TransferFailure::FloodRetry { seconds, reason }) => {
                let delay = flood_retry_delay(
                    seconds,
                    attempt,
                    cfg.backoff_min_seconds,
                    cfg.backoff_max_seconds,
                );
                tracing::warn!(
                    "Media FloodWait of {seconds}s is above the in-request threshold; \
                     sleeping {:.2}s and retrying (attempt {attempt}/{max_attempts}) \
                     from byte {}: {reason}",
                    delay.as_secs_f64(),
                    part_len(&part).unwrap_or(0),
                );
                tokio::time::sleep(delay).await;
                // An above-threshold flood spends a media attempt, like Python's
                // outer retry helper.
                attempt += 1;
                continue;
            }
            Err(TransferFailure::FloodStop(reason)) => {
                tracing::warn!(
                    "Media download paused ({}) for this run, keeping the part file: {reason}",
                    info.kind
                );
                return Some(failed_row(
                    chat_id,
                    message_id,
                    info,
                    Some(filename),
                    attempts_after_failure(
                        previous_attempts,
                        part_grew_since(&part, start_part_bytes),
                    ),
                ));
            }
            Err(TransferFailure::Timeout(reason)) => {
                failure = Some(reason);
            }
            Err(TransferFailure::Refresh(reason)) => {
                refreshable = true;
                failure = Some(reason);
            }
            // The `Unavailable` case returned above so this arm is dead code;
            // spell it out so a future refactor cannot retry it silently.
            Err(TransferFailure::Unavailable(reason)) => {
                unreachable!("parallel unavailable was handled before the outcome match: {reason}")
            }
            Err(TransferFailure::Fatal(reason)) => {
                tracing::warn!("Media download failed ({}): {reason}", info.kind);
                return Some(failed_row(
                    chat_id,
                    message_id,
                    info,
                    Some(filename),
                    attempts_after_failure(
                        previous_attempts,
                        part_grew_since(&part, start_part_bytes),
                    ),
                ));
            }
        }

        let Some(reason) = failure else { break };
        if attempt >= max_attempts {
            tracing::warn!(
                "Media download failed ({}) after {attempt} attempt(s), \
                 leaving it for a future backup run: {reason}",
                info.kind
            );
            return Some(failed_row(
                chat_id,
                message_id,
                info,
                Some(filename),
                attempts_after_failure(previous_attempts, part_grew_since(&part, start_part_bytes)),
            ));
        }
        tracing::warn!(
            "Media download attempt {attempt}/{max_attempts} failed ({}); retrying from byte {}: {reason}",
            info.kind,
            part_len(&part).unwrap_or(0),
        );
        if refreshable {
            match refresh_message_media(downloads.primary(), peer, chat_id, message_id).await {
                RefreshOutcome::Fresh(media, fresh_info) => {
                    // A refresh that returns a different file must not resume
                    // the old file's bytes.
                    if fresh_info.telegram_file_id != current_info.telegram_file_id {
                        let _ = std::fs::remove_file(&part);
                    }
                    download = *media;
                    current_info = *fresh_info;
                    tracing::info!(
                        "Refreshed media reference (attempt {attempt}/{max_attempts}); retrying"
                    );
                }
                RefreshOutcome::Gone => {
                    let _ = std::fs::remove_file(&part);
                    tracing::warn!(
                        "Media message is no longer available ({}), \
                         leaving it for a future backup run",
                        info.kind
                    );
                    return Some(failed_row(
                        chat_id,
                        message_id,
                        info,
                        Some(filename),
                        attempts_after_failure(previous_attempts, false),
                    ));
                }
                RefreshOutcome::Failed => {
                    tracing::debug!(
                        "Could not refresh media reference (attempt {attempt}/{max_attempts}); \
                         retrying anyway"
                    );
                }
            }
        }
        tokio::time::sleep(backoff(attempt)).await;
        attempt += 1;
    }

    let content_hash = hash_file(&part);
    let mut file_path = target.clone();
    let mut final_path = target.clone();

    if cfg.deduplicate_media {
        let shared_dir = cfg.media_path.join("_shared");
        let bucket = content_hash
            .as_deref()
            .filter(|hash| hash.len() >= 2)
            .map(|hash| hash[..2].to_string());
        let shared = match bucket {
            Some(bucket) => shared_dir.join(bucket).join(&filename),
            None => shared_dir.join(&filename),
        };
        if let Some(parent) = shared.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if std::fs::metadata(&shared).map(|m| m.len()).unwrap_or(0) > 0 {
            let _ = std::fs::remove_file(&part);
        } else if std::fs::rename(&part, &shared).is_err() {
            match std::fs::copy(&part, &shared) {
                Ok(_) => {
                    let _ = std::fs::remove_file(&part);
                }
                Err(error) => {
                    tracing::warn!("Could not move media into the shared store: {error}");
                    let _ = std::fs::remove_file(&shared);
                    // Keep the complete part: a later run can finalize it
                    // without re-downloading the file.
                    return Some(failed_row(
                        chat_id,
                        message_id,
                        info,
                        Some(filename),
                        attempts_after_failure(previous_attempts, true),
                    ));
                }
            }
        }

        let _ = std::fs::remove_file(&target);
        match std::os::unix::fs::symlink(&shared, &target) {
            Ok(()) => {
                file_path = target.clone();
                final_path = target;
            }
            Err(_) => match std::fs::hard_link(&shared, &target) {
                Ok(()) => {
                    file_path = target.clone();
                    final_path = target;
                }
                Err(_) => {
                    final_path = shared;
                    file_path = final_path.clone();
                }
            },
        }
    } else if std::fs::rename(&part, &target).is_err() {
        if let Err(error) = std::fs::copy(&part, &target) {
            tracing::warn!("Could not place downloaded media: {error}");
            // Keep the complete part for a later finalize attempt.
            return Some(failed_row(
                chat_id,
                message_id,
                info,
                Some(filename),
                attempts_after_failure(previous_attempts, true),
            ));
        }
        let _ = std::fs::remove_file(&part);
    }

    let file_size = std::fs::metadata(&final_path)
        .map(|metadata| metadata.len() as i64)
        .ok()
        .or(info.file_size);
    let content_hash = content_hash.or_else(|| hash_file(&final_path));
    record_media_download(file_size.unwrap_or(0));

    Some(MediaRow {
        id: media_id(chat_id, message_id, &info.kind),
        message_id,
        chat_id,
        kind: info.kind.clone(),
        file_path: Some(file_path.to_string_lossy().into_owned()),
        file_name: Some(filename),
        file_size,
        mime_type: info.mime_type.clone(),
        width: info.width,
        height: info.height,
        duration: info.duration,
        content_hash,
        downloaded: true,
        download_attempts: 0,
        skip_reason: None,
        download_date: Some(util::now_naive()),
        telegram_file_id: info.telegram_file_id.clone(),
        freshly_downloaded: true,
    })
}

/// One media row selected for the pending-download drain.
#[derive(Debug, Clone)]
pub struct PendingMediaRecord {
    pub id: String,
    pub message_id: i64,
    pub chat_id: i64,
    pub kind: String,
    pub mime_type: Option<String>,
    pub file_name: Option<String>,
    pub file_size: Option<i64>,
    pub download_attempts: i64,
    pub skip_reason: Option<String>,
}

/// The configured filters a pending row must pass before Telegram is touched.
///
/// Kept separate from `Config` so the selection predicate is unit-testable
/// without building the whole process configuration.
#[derive(Debug, Clone)]
struct MediaRetryFilters {
    max_attempts: i64,
    max_size_bytes: i64,
    skip_chats: HashSet<i64>,
    media_types: BTreeSet<String>,
    document_mime_types: BTreeSet<String>,
    document_mime_extensions: BTreeSet<String>,
}

impl MediaRetryFilters {
    fn from_config(cfg: &Config) -> Self {
        Self {
            max_attempts: cfg.max_media_download_attempts,
            max_size_bytes: cfg.max_media_size_bytes(),
            skip_chats: cfg.skip_media_chat_ids.clone(),
            media_types: cfg.download_media_types.clone(),
            document_mime_types: cfg.download_document_mime_types.clone(),
            document_mime_extensions: cfg.download_document_mime_extensions.clone(),
        }
    }
}

/// Counts of one skip-reason reconciliation, named like Python's result dict.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SkipReasonCounts {
    pub oversize: u64,
    pub filtered: u64,
    pub cleared: u64,
    /// Historical oversize rows were left alone because the capacity policy
    /// did not authorize releasing them (`MEDIA_ALLOW_OVERSIZE` off or
    /// the release would exceed the free-space reserve).
    pub oversize_deferred: bool,
}

impl SkipReasonCounts {
    fn changed(self) -> bool {
        self.oversize != 0 || self.filtered != 0 || self.cleared != 0
    }
}

/// `type NOT IN (...)` for the metadata-only kinds, pushing their binds.
fn metadata_only_exclusion(binds: &mut Vec<Bind>) -> String {
    let mut sql = String::from("type NOT IN (");
    push_placeholders(&mut sql, METADATA_ONLY.len());
    sql.push(')');
    for kind in METADATA_ONLY {
        binds.push(Bind::text(*kind));
    }
    sql
}

/// SQL mirror of the positive media whitelist (Python's `allowed` list).
///
/// `None` means the current settings have no type/document-MIME restriction,
/// so every row is allowed. The returned predicate includes the
/// "document with neither MIME nor name is kept for the live message check"
/// arm exactly like [`pending_media_filter`].
fn media_filter_allows_sql(filters: &MediaRetryFilters, binds: &mut Vec<Bind>) -> Option<String> {
    let mut clauses: Vec<String> = Vec::new();
    if !filters.media_types.is_empty() {
        let mut sql = String::from("type IN (");
        push_placeholders(&mut sql, filters.media_types.len());
        sql.push(')');
        clauses.push(sql);
        for kind in &filters.media_types {
            binds.push(Bind::text(kind.clone()));
        }
    }
    if !filters.document_mime_types.is_empty() {
        let mut sql =
            String::from("(type <> 'document' OR (mime_type IS NULL AND file_name IS NULL)");
        for mime in &filters.document_mime_types {
            sql.push_str(" OR lower(mime_type) = ?");
            binds.push(Bind::text(mime.clone()));
            sql.push_str(" OR lower(mime_type) LIKE ? ESCAPE '\\'");
            binds.push(Bind::text(format!("{}%;%", escape_like(mime))));
        }
        for extension in &filters.document_mime_extensions {
            sql.push_str(" OR lower(file_name) LIKE ? ESCAPE '\\'");
            binds.push(Bind::text(format!("%{}", escape_like(extension))));
        }
        sql.push(')');
        clauses.push(sql);
    }
    if clauses.is_empty() {
        None
    } else {
        Some(clauses.join(" AND "))
    }
}

/// The clear predicate for `filtered`: the row the current settings now fetch.
///
/// `None` means no filtered reason can still hold, so every filtered row is
/// cleared (Python builds no "gone" condition when the whitelist is empty).
fn media_filter_allows_after_clear_sql(
    filters: &MediaRetryFilters,
    binds: &mut Vec<Bind>,
) -> Option<String> {
    let mut clauses: Vec<String> = Vec::new();
    if let Some(allowed) = media_filter_allows_sql(filters, binds) {
        clauses.push(allowed);
    }
    if !filters.skip_chats.is_empty() {
        let mut chats: Vec<i64> = filters.skip_chats.iter().copied().collect();
        chats.sort_unstable();
        let mut sql = String::from("chat_id NOT IN (");
        push_placeholders(&mut sql, chats.len());
        sql.push(')');
        clauses.push(sql);
        for chat_id in chats {
            binds.push(Bind::I64(chat_id));
        }
    }
    if clauses.is_empty() {
        None
    } else {
        Some(clauses.join(" AND "))
    }
}

/// The mark predicate for `filtered`: the row the current settings exclude.
fn media_filter_still_filtered_sql(
    filters: &MediaRetryFilters,
    binds: &mut Vec<Bind>,
) -> Option<String> {
    let mut clauses: Vec<String> = Vec::new();
    if let Some(allowed) = media_filter_allows_sql(filters, binds) {
        clauses.push(format!("NOT ({allowed})"));
    }
    if !filters.skip_chats.is_empty() {
        let mut chats: Vec<i64> = filters.skip_chats.iter().copied().collect();
        chats.sort_unstable();
        let mut sql = String::from("chat_id IN (");
        push_placeholders(&mut sql, chats.len());
        sql.push(')');
        clauses.push(sql);
        for chat_id in chats {
            binds.push(Bind::I64(chat_id));
        }
    }
    if clauses.is_empty() {
        None
    } else {
        Some(clauses.join(" OR "))
    }
}

/// Re-derive `skip_reason` for every not-downloaded row from the live settings.
///
/// Port of Python `reconcile_media_skip_reasons` (`adapter.py:6504-6575`):
/// four account-scoped, idempotent UPDATEs. The clears run before the marks so
/// a row whose reason no longer holds is re-classified in the same pass, then
/// rows still over the current size cap / outside the media whitelist (or in
/// `SKIP_MEDIA_CHAT_IDS`) receive the reason again. A downloaded row is never
/// skipped. Metadata-only rows are out of scope on both sides.
///
/// This never fetches media: it only keeps the pending drain's eligibility
/// predicate in sync with the operator's current settings.
async fn reconcile_media_skip_reasons(
    db: &Database,
    account_id: i64,
    filters: &MediaRetryFilters,
    clear_oversize: bool,
) -> Result<SkipReasonCounts> {
    let mut counts = SkipReasonCounts {
        oversize_deferred: !clear_oversize,
        ..SkipReasonCounts::default()
    };

    // Clear rows the current (possibly unlimited) cap now permits. A size of
    // zero means "no cap" in `Config::max_media_size_bytes`, represented here
    // as i64::MAX, so `file_size > ?` can never match and every historic
    // oversize row would become pending again. Bulk release is opt-in and
    // capacity-gated, so there is no one-click 863 GB download by default.
    if clear_oversize {
        let mut binds = vec![Bind::I64(account_id)];
        let metadata = metadata_only_exclusion(&mut binds);
        binds.push(Bind::I64(filters.max_size_bytes));
        let sql = format!(
            "UPDATE media SET skip_reason = NULL \
             WHERE account_id = ? AND {metadata} AND skip_reason = 'oversize' \
               AND (downloaded = 1 OR file_size IS NULL OR file_size <= ?)"
        );
        counts.cleared += db.execute(&sql, &binds).await?;
    }

    // Clear rows the current whitelist now permits. `None` means there is no
    // whitelist at all, so no filtered reason can still hold.
    let mut binds = vec![Bind::I64(account_id)];
    let metadata = metadata_only_exclusion(&mut binds);
    let sql = match media_filter_allows_after_clear_sql(filters, &mut binds) {
        Some(allowed) => format!(
            "UPDATE media SET skip_reason = NULL \
             WHERE account_id = ? AND {metadata} AND skip_reason = 'filtered' \
               AND (downloaded = 1 OR ({allowed}))"
        ),
        None => format!(
            "UPDATE media SET skip_reason = NULL \
             WHERE account_id = ? AND {metadata} AND skip_reason = 'filtered'"
        ),
    };
    counts.cleared += db.execute(&sql, &binds).await?;

    // Classify rows that were never judged (written before migration 030, or
    // skipped under a previous cap) with the reason the current settings still
    // apply. Rows that no longer qualify were cleared above and stay pending.
    let mut binds = vec![Bind::I64(account_id)];
    let metadata = metadata_only_exclusion(&mut binds);
    binds.push(Bind::I64(filters.max_size_bytes));
    let sql = format!(
        "UPDATE media SET skip_reason = 'oversize' \
         WHERE account_id = ? AND {metadata} AND downloaded = 0 \
           AND skip_reason IS NULL AND file_size > ?"
    );
    counts.oversize = db.execute(&sql, &binds).await?;

    let mut binds = vec![Bind::I64(account_id)];
    let metadata = metadata_only_exclusion(&mut binds);
    if let Some(still_filtered) = media_filter_still_filtered_sql(filters, &mut binds) {
        let sql = format!(
            "UPDATE media SET skip_reason = 'filtered' \
             WHERE account_id = ? AND {metadata} AND downloaded = 0 \
               AND skip_reason IS NULL AND ({still_filtered})"
        );
        counts.filtered = db.execute(&sql, &binds).await?;
    }

    Ok(counts)
}

/// One drain pass is bounded; Python's `get_pending_media_downloads` default
/// limit is 1000, and this build uses the same bound.
pub const PENDING_MEDIA_DRAIN_LIMIT: usize = 1000;
/// Telegram accepts a bounded id list per `getMessages` request.
const PENDING_MEDIA_FETCH_BATCH: usize = 100;

fn pending_media_allowed(filters: &MediaRetryFilters, record: &PendingMediaRecord) -> bool {
    if record.skip_reason.is_some() {
        return false;
    }
    if METADATA_ONLY.contains(&record.kind.as_str()) {
        return false;
    }
    if filters.max_attempts <= 0 || record.download_attempts >= filters.max_attempts {
        return false;
    }
    if filters.skip_chats.contains(&record.chat_id) {
        return false;
    }
    if let Some(size) = record.file_size {
        if size > filters.max_size_bytes {
            return false;
        }
    }
    if !filters.media_types.is_empty() && !filters.media_types.contains(&record.kind) {
        return false;
    }
    if record.kind == "document" {
        // Mirrors Python's SQL mirror: a row with neither MIME nor name cannot
        // be judged here, so keep it and let the live message decide.
        if record.mime_type.is_none() && record.file_name.is_none() {
            return true;
        }
        return document_mime_allowed(
            &filters.document_mime_types,
            &filters.document_mime_extensions,
            record.mime_type.as_deref(),
            record.file_name.as_deref(),
        );
    }
    true
}

/// Apply the exact predicate and the pass boundary before grouping.
#[cfg(test)]
fn bounded_pending_records(
    filters: &MediaRetryFilters,
    records: Vec<PendingMediaRecord>,
    limit: usize,
) -> Vec<PendingMediaRecord> {
    records
        .into_iter()
        .filter(|record| pending_media_allowed(filters, record))
        .take(limit)
        .collect()
}

/// Existing `.part` bytes for a pending row, when the DB name lets us locate it.
///
/// The advertised path is the same `media/<chat>/<file_name>` layout the
/// downloader writes; rows without a stored name cannot be matched here and
/// are treated as fresh. This is a preference heuristic only: the live message
/// still decides the final target and the row is charged the same either way.
fn pending_part_bytes(media_path: &Path, record: &PendingMediaRecord) -> u64 {
    let Some(name) = record.file_name.as_deref() else {
        return 0;
    };
    let target = media_path.join(record.chat_id.to_string()).join(name);
    part_len(&part_path(&target)).unwrap_or(0)
}

/// Prefer rows already holding a resumable `.part`, longest prefix first.
///
/// `select_pending_media` orders retried rows before fresh ones, but a
/// pre-existing partial can still share the boundary with fresh rows; this
/// pass makes the 63 %/94 % partials the first work of an in-sweep drain.
fn prioritized_pending_records(
    media_path: &Path,
    filters: &MediaRetryFilters,
    records: Vec<PendingMediaRecord>,
    limit: usize,
) -> Vec<PendingMediaRecord> {
    let mut started: Vec<(u64, PendingMediaRecord)> = Vec::new();
    let mut fresh: Vec<PendingMediaRecord> = Vec::new();
    for record in records {
        if !pending_media_allowed(filters, &record) {
            continue;
        }
        let bytes = pending_part_bytes(media_path, &record);
        if bytes > 0 {
            started.push((bytes, record));
        } else {
            fresh.push(record);
        }
    }
    started.sort_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
    started
        .into_iter()
        .map(|(_, record)| record)
        .chain(fresh)
        .take(limit)
        .collect()
}

/// Whether an automatic pending drain is due at this checkpoint.
///
/// `elapsed_seconds=None` means no drain has run in this sweep yet, so the
/// before-sweep slot owns the first one. A non-positive interval keeps the
/// historical "only after the sweep" behavior.
pub(super) fn pending_drain_due(elapsed_seconds: Option<u64>, interval_seconds: i64) -> bool {
    if interval_seconds <= 0 {
        return false;
    }
    match elapsed_seconds {
        Some(seconds) => seconds >= interval_seconds as u64,
        None => true,
    }
}

/// Whether one pending drain has used its wall-clock budget.
pub(super) fn pending_drain_time_exhausted(elapsed: Duration, budget_seconds: i64) -> bool {
    budget_seconds > 0 && elapsed >= Duration::from_secs(budget_seconds as u64)
}

/// Group in stable selection order so each chat is fetched with one request.
fn group_pending_by_chat(
    records: Vec<PendingMediaRecord>,
) -> BTreeMap<i64, Vec<PendingMediaRecord>> {
    let mut groups: BTreeMap<i64, Vec<PendingMediaRecord>> = BTreeMap::new();
    for record in records {
        groups.entry(record.chat_id).or_default().push(record);
    }
    groups
}

fn pending_media_record(row: &Value) -> Option<PendingMediaRecord> {
    Some(PendingMediaRecord {
        id: json_str(row, "id")?,
        message_id: json_i64(row, "message_id")?,
        chat_id: json_i64(row, "chat_id")?,
        kind: json_str(row, "type")?,
        mime_type: json_str(row, "mime_type"),
        file_name: json_str(row, "file_name"),
        file_size: json_i64(row, "file_size"),
        download_attempts: json_i64(row, "download_attempts").unwrap_or(0),
        skip_reason: json_str(row, "skip_reason"),
    })
}

fn push_placeholders(sql: &mut String, count: usize) {
    for index in 0..count {
        if index > 0 {
            sql.push_str(", ");
        }
        sql.push('?');
    }
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// The portable WHERE shared by selection and the total-count probe.
fn pending_media_filter(filters: &MediaRetryFilters, account_id: i64) -> (String, Vec<Bind>) {
    let mut sql = String::from(
        "WHERE account_id = ? AND downloaded = 0 AND skip_reason IS NULL \
         AND message_id IS NOT NULL AND type NOT IN (",
    );
    push_placeholders(&mut sql, METADATA_ONLY.len());
    sql.push(')');

    let mut binds = vec![Bind::I64(account_id)];
    for kind in METADATA_ONLY {
        binds.push(Bind::text(*kind));
    }

    sql.push_str(" AND COALESCE(download_attempts, 0) < ?");
    binds.push(Bind::I64(filters.max_attempts));
    sql.push_str(" AND (file_size IS NULL OR file_size <= ?)");
    binds.push(Bind::I64(filters.max_size_bytes));

    if !filters.skip_chats.is_empty() {
        let mut chats: Vec<i64> = filters.skip_chats.iter().copied().collect();
        chats.sort_unstable();
        sql.push_str(" AND chat_id NOT IN (");
        push_placeholders(&mut sql, chats.len());
        sql.push(')');
        for chat_id in chats {
            binds.push(Bind::I64(chat_id));
        }
    }
    if !filters.media_types.is_empty() {
        sql.push_str(" AND type IN (");
        push_placeholders(&mut sql, filters.media_types.len());
        sql.push(')');
        for kind in &filters.media_types {
            binds.push(Bind::text(kind.clone()));
        }
    }
    if !filters.document_mime_types.is_empty() {
        sql.push_str(" AND (type <> 'document' OR (mime_type IS NULL AND file_name IS NULL)");
        for mime in &filters.document_mime_types {
            sql.push_str(" OR lower(mime_type) = ?");
            binds.push(Bind::text(mime.clone()));
            sql.push_str(" OR lower(mime_type) LIKE ? ESCAPE '\\'");
            binds.push(Bind::text(format!("{}%;%", escape_like(mime))));
        }
        for extension in &filters.document_mime_extensions {
            sql.push_str(" OR lower(file_name) LIKE ? ESCAPE '\\'");
            binds.push(Bind::text(format!("%{}", escape_like(extension))));
        }
        sql.push(')');
    }
    (sql, binds)
}

async fn select_pending_media(
    db: &Database,
    account_id: i64,
    filters: &MediaRetryFilters,
    limit: usize,
) -> Result<Vec<PendingMediaRecord>> {
    if limit == 0 || filters.max_attempts <= 0 {
        return Ok(Vec::new());
    }
    let (where_clause, mut binds) = pending_media_filter(filters, account_id);
    let sql = format!(
        "SELECT id, message_id, chat_id, type, mime_type, file_name, file_size, \
         download_attempts, skip_reason FROM media {where_clause} \
         ORDER BY CASE WHEN COALESCE(download_attempts, 0) > 0 THEN 0 ELSE 1 END, \
         COALESCE(download_attempts, 0) ASC, id ASC LIMIT ?"
    );
    binds.push(Bind::I64(limit as i64));
    let rows = db.fetch_all(&sql, &binds).await?;
    Ok(rows.iter().filter_map(pending_media_record).collect())
}

/// One bounded page of the oldest eligible pending media, for media-first
/// backfill. Keyset pagination on `(message_id, id)` keeps the query index-
/// ordered and never rescans the rows a previous batch consumed.
async fn select_oldest_pending_media(
    db: &Database,
    account_id: i64,
    filters: &MediaRetryFilters,
    limit: usize,
    after: Option<&(i64, String)>,
) -> Result<Vec<PendingMediaRecord>> {
    if limit == 0 || filters.max_attempts <= 0 {
        return Ok(Vec::new());
    }
    let (mut where_clause, mut binds) = pending_media_filter(filters, account_id);
    if let Some((message_id, id)) = after {
        where_clause.push_str(" AND (message_id > ? OR (message_id = ? AND id > ?))");
        binds.push(Bind::I64(*message_id));
        binds.push(Bind::I64(*message_id));
        binds.push(Bind::text(id.clone()));
    }
    let sql = format!(
        "SELECT id, message_id, chat_id, type, mime_type, file_name, file_size, \
         download_attempts, skip_reason FROM media {where_clause} \
         ORDER BY message_id ASC, id ASC LIMIT ?"
    );
    binds.push(Bind::I64(limit as i64));
    let rows = db.fetch_all(&sql, &binds).await?;
    Ok(rows.iter().filter_map(pending_media_record).collect())
}

async fn count_pending_media(
    db: &Database,
    account_id: i64,
    filters: &MediaRetryFilters,
) -> Result<i64> {
    if filters.max_attempts <= 0 {
        return Ok(0);
    }
    let (where_clause, binds) = pending_media_filter(filters, account_id);
    let sql = format!("SELECT count(*) AS total FROM media {where_clause}");
    Ok(db.scalar_i64(&sql, &binds).await?)
}

/// Total declared bytes of historical `oversize` rows, for release gating.
async fn sum_oversize_bytes(db: &Database, account_id: i64) -> Result<u64> {
    let mut binds = vec![Bind::I64(account_id)];
    let metadata = metadata_only_exclusion(&mut binds);
    let sql = format!(
        "SELECT COALESCE(SUM(file_size), 0) AS total FROM media \
         WHERE account_id = ? AND {metadata} AND downloaded = 0 \
           AND skip_reason = 'oversize'"
    );
    let total = db.scalar_i64(&sql, &binds).await?;
    Ok(u64::try_from(total).unwrap_or(0))
}

/// Rows the drain can never pick up again because they hit the attempt cap.
async fn count_capped_pending_media(
    db: &Database,
    account_id: i64,
    max_attempts: i64,
) -> Result<i64> {
    let mut sql = String::from(
        "SELECT count(*) AS total FROM media \
         WHERE account_id = ? AND downloaded = 0 AND skip_reason IS NULL \
           AND COALESCE(download_attempts, 0) >= ? AND type NOT IN (",
    );
    push_placeholders(&mut sql, METADATA_ONLY.len());
    sql.push(')');
    let mut binds = vec![Bind::I64(account_id), Bind::I64(max_attempts)];
    for kind in METADATA_ONLY {
        binds.push(Bind::text(*kind));
    }
    Ok(db.scalar_i64(&sql, &binds).await?)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PendingDrainSummary {
    pub selected: usize,
    pub downloaded: usize,
    pub skipped: usize,
    pub failed: usize,
    pub capped: i64,
}

/// Reconcile skip reasons and count rows the attempt cap has retired.
///
/// Shared by the ordinary pending drain and the media-first backfill so both
/// select from the same eligibility predicate. A reconcile failure never
/// aborts either pass; the current reasons remain usable.
async fn prepare_pending_media_selection(
    cfg: &Config,
    db: &Database,
    account_id: i64,
) -> (MediaRetryFilters, i64) {
    let filters = MediaRetryFilters::from_config(cfg);
    // Match Python: classify the operator's own skip decisions against the
    // live settings before selecting pending rows.
    let oversize_bytes = match sum_oversize_bytes(db, account_id).await {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!("Could not total historical oversize media: {error}");
            0
        }
    };
    let clear_oversize = oversize_release_allowed(
        cfg.media_allow_oversize,
        oversize_bytes,
        available_disk_bytes(&cfg.media_path),
        cfg.media_disk_reserve_bytes(),
    );
    match reconcile_media_skip_reasons(db, account_id, &filters, clear_oversize).await {
        Ok(counts) if counts.changed() => {
            tracing::info!(
                "Media skip reasons: {} over the size cap, {} outside the media filter, \
                 {} cleared",
                counts.oversize,
                counts.filtered,
                counts.cleared
            );
        }
        Ok(_) => {}
        Err(error) => tracing::warn!("Could not reconcile media skip reasons: {error}"),
    }
    if !clear_oversize {
        if cfg.media_allow_oversize {
            tracing::warn!(
                "Historical oversize media not released: {oversize_bytes} bytes would not \
                 fit above the {} byte free-space reserve",
                cfg.media_disk_reserve_bytes()
            );
        } else if oversize_bytes > 0 {
            tracing::info!(
                "Historical oversize media kept skipped: {oversize_bytes} bytes \
                 (MEDIA_ALLOW_OVERSIZE=false; capacity/release decision pending)"
            );
        }
    }
    let capped = match count_capped_pending_media(db, account_id, filters.max_attempts).await {
        Ok(count) => count,
        Err(error) => {
            tracing::warn!("Could not count capped pending media: {error}");
            0
        }
    };
    if capped > 0 {
        tracing::warn!(
            "{} media file(s) permanently skipped after {} failed download attempts \
             (raise MEDIA_MAX_DOWNLOAD_ATTEMPTS to retry them)",
            capped,
            filters.max_attempts
        );
    }
    (filters, capped)
}

async fn charge_permanent_pending_failure(
    db: &Database,
    account_id: i64,
    record: &PendingMediaRecord,
) -> bool {
    match store::increment_media_download_attempts(db, account_id, &record.id).await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!("Could not charge a permanently failed pending media row: {error}");
            false
        }
    }
}

/// Retire a row excluded by an explicit configuration decision (currently a
/// YouTube link-preview the operator disabled) by moving its attempt counter
/// to the cap. Outside strict backfill such a row is harmless, but in the
/// queue it would otherwise be selected and skipped forever and keep new
/// messages paused. Raising `MEDIA_MAX_DOWNLOAD_ATTEMPTS` (or enabling the
/// kind) retries it.
async fn retire_policy_declined_pending(
    db: &Database,
    account_id: i64,
    record: &PendingMediaRecord,
    max_attempts: i64,
) -> bool {
    let attempts = max_attempts.max(record.download_attempts.saturating_add(1));
    match db
        .execute(
            "UPDATE media SET download_attempts = ? WHERE account_id = ? AND id = ?",
            &[
                Bind::I64(attempts),
                Bind::I64(account_id),
                Bind::text(&record.id),
            ],
        )
        .await
    {
        Ok(_) => true,
        Err(error) => {
            tracing::warn!("Could not retire a policy-declined pending media row: {error}");
            false
        }
    }
}

/// Retry previously failed media rows once per backup, bounded per run.
///
/// Selection is account-scoped and applies the same size/type/MIME/chat filters
/// as a live download. Missing messages and rows whose media is gone are
/// charged one attempt (so they converge on `MEDIA_MAX_DOWNLOAD_ATTEMPTS`);
/// everything else goes through the normal resumable download path and is
/// upserted. Per-chat failures are counted and logged, never propagated.
pub async fn retry_pending_media_downloads(
    client: &Client,
    downloads: &DownloadPool,
    cfg: &Config,
    db: &Database,
    account_id: i64,
    session: &JsonSession,
    limit: usize,
) -> Result<PendingDrainSummary> {
    let limit = limit.clamp(1, PENDING_MEDIA_DRAIN_LIMIT);
    let (filters, capped) = prepare_pending_media_selection(cfg, db, account_id).await;
    let mut summary = PendingDrainSummary {
        capped,
        ..PendingDrainSummary::default()
    };

    if media_capacity_paused(cfg) {
        tracing::info!("Pending media retry paused by the capacity guard");
        return Ok(summary);
    }

    let fetch_limit = limit.saturating_mul(8).min(PENDING_MEDIA_DRAIN_LIMIT);
    let selected = select_pending_media(db, account_id, &filters, fetch_limit).await?;
    let selected = prioritized_pending_records(&cfg.media_path, &filters, selected, limit);
    summary.selected = selected.len();
    if selected.is_empty() {
        return Ok(summary);
    }

    if selected.len() == limit {
        if let Ok(total) = count_pending_media(db, account_id, &filters).await {
            if total > limit as i64 {
                tracing::info!("media retry: processing {} of {total} pending", limit);
            }
        }
    }
    tracing::info!("Retrying {} pending media downloads...", summary.selected);

    let drain_started = Instant::now();
    'drain: for (chat_id, records) in group_pending_by_chat(selected) {
        if media_capacity_paused(cfg) {
            break 'drain;
        }
        let peer = match connection::resolve_marked_peer(client, session, chat_id).await {
            Ok(peer) => peer,
            Err(error) => {
                tracing::warn!("Cannot access a chat for pending media retry: {error}");
                summary.failed += records.len();
                continue;
            }
        };
        let peer_ref = match connection::peer_ref_for(session, &peer).await {
            Ok(reference) => reference,
            Err(error) => {
                tracing::warn!("Cannot address a chat for pending media retry: {error}");
                summary.failed += records.len();
                continue;
            }
        };

        let mut valid = Vec::new();
        for record in records {
            match i32::try_from(record.message_id) {
                Ok(message_id) => valid.push((message_id, record)),
                Err(_) => {
                    if charge_permanent_pending_failure(db, account_id, &record).await {
                        summary.skipped += 1;
                    } else {
                        summary.failed += 1;
                    }
                }
            }
        }
        if valid.is_empty() {
            continue;
        }

        let ids: Vec<i32> = valid.iter().map(|(id, _)| *id).collect();
        let mut by_id: HashMap<i32, grammers_client::message::Message> = HashMap::new();
        let mut fetch_failed: HashSet<i32> = HashSet::new();
        for chunk in ids.chunks(PENDING_MEDIA_FETCH_BATCH) {
            match connection::get_messages_by_id_with_retry_timeout(
                client,
                peer_ref,
                chunk,
                media_refresh_timeout(),
            )
            .await
            {
                Ok(messages) => {
                    for message in messages.into_iter().flatten() {
                        by_id.insert(message.id(), message);
                    }
                }
                Err(error) => {
                    tracing::warn!("Cannot fetch messages for pending media retry: {error}");
                    fetch_failed.extend(chunk.iter().copied());
                }
            }
        }

        for (message_id, record) in valid {
            if pending_drain_time_exhausted(
                drain_started.elapsed(),
                cfg.pending_media_drain_max_seconds,
            ) {
                tracing::info!(
                    "Pending media drain paused after {:.1}s (PENDING_MEDIA_DRAIN_MAX_SECONDS={}); \
                     remaining rows stay pending",
                    drain_started.elapsed().as_secs_f64(),
                    cfg.pending_media_drain_max_seconds
                );
                break 'drain;
            }
            if media_capacity_paused(cfg) {
                break 'drain;
            }
            if fetch_failed.contains(&message_id) {
                summary.failed += 1;
                continue;
            }
            let Some(message) = by_id.get(&message_id).cloned() else {
                if charge_permanent_pending_failure(db, account_id, &record).await {
                    summary.skipped += 1;
                } else {
                    summary.failed += 1;
                }
                continue;
            };
            let Some(media) = message.media() else {
                if charge_permanent_pending_failure(db, account_id, &record).await {
                    summary.skipped += 1;
                } else {
                    summary.failed += 1;
                }
                continue;
            };
            let Some(info) = describe(&media) else {
                if charge_permanent_pending_failure(db, account_id, &record).await {
                    summary.skipped += 1;
                } else {
                    summary.failed += 1;
                }
                continue;
            };
            // The row's type identity changed with an edit; this pending row no
            // longer describes the message's current media. Charge it once so it
            // converges instead of re-requesting the same message forever.
            if info.metadata_only || media_id(chat_id, record.message_id, &info.kind) != record.id {
                if charge_permanent_pending_failure(db, account_id, &record).await {
                    summary.skipped += 1;
                } else {
                    summary.failed += 1;
                }
                continue;
            }
            if info.youtube_video && !cfg.download_youtube_videos {
                // Configuration decline, not a failure: leave the counter alone.
                summary.skipped += 1;
                continue;
            }

            let peer = message.peer_ref().await.ok().flatten();
            match download_for_message_with_peer(
                downloads,
                cfg,
                db,
                account_id,
                chat_id,
                record.message_id,
                &media,
                &info,
                peer,
            )
            .await
            {
                None => summary.skipped += 1,
                Some(row) => match store::upsert_media(db, account_id, &row).await {
                    Ok(()) => {
                        if row.downloaded {
                            summary.downloaded += 1;
                        } else {
                            summary.skipped += 1;
                        }
                    }
                    Err(error) => {
                        tracing::warn!("Could not store a pending media retry row: {error}");
                        summary.failed += 1;
                    }
                },
            }
        }
    }

    if summary.downloaded > 0 || summary.failed > 0 {
        tracing::info!(
            "Pending media retry: {} downloaded, {} skipped, {} failed",
            summary.downloaded,
            summary.skipped,
            summary.failed
        );
    } else {
        tracing::info!("Pending media retry: no actionable items");
    }
    Ok(summary)
}

/// Result of one media-first backlog pass.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MediaBackfillSummary {
    /// Eligible rows when the pass started.
    pub initial_pending: i64,
    /// Rows the pass examined (selected and reached).
    pub processed: usize,
    pub downloaded: usize,
    /// Rows left pending deliberately: explicit skips plus capacity pauses.
    pub skipped: usize,
    /// Fetch/DB failures that left a row pending without charging it.
    pub failed: usize,
    /// Rows already retired by `MEDIA_MAX_DOWNLOAD_ATTEMPTS`.
    pub capped: i64,
    /// Eligible rows still present when the pass ended.
    pub remaining_pending: i64,
    pub capacity_paused: bool,
    pub time_exhausted: bool,
}

impl MediaBackfillSummary {
    /// The message sweep may run only when no actionable pending row remains.
    pub fn allows_sweep(&self) -> bool {
        self.remaining_pending == 0
    }

    pub fn stop_reason(&self) -> &'static str {
        if self.remaining_pending == 0 {
            "media backlog clear"
        } else if self.capacity_paused {
            "capacity guard"
        } else if self.time_exhausted {
            "wall-clock limit"
        } else {
            "retryable failures remain"
        }
    }
}

/// The wall-clock bound of one media-first pass (`0` disables it).
pub(super) fn media_backfill_time_exhausted(elapsed: Duration, budget_seconds: i64) -> bool {
    budget_seconds > 0 && elapsed >= Duration::from_secs(budget_seconds as u64)
}

/// Fetch the messages behind one selected batch, grouped by chat.
///
/// Keys are `(chat_id, message_id)`. A chat whose peer cannot be resolved or a
/// failed `getMessages` chunk is recorded in `failed`; those rows stay pending
/// without an attempt charge. A missing entry that is *not* in `failed` means
/// Telegram says the message is gone, which the caller charges as permanent.
async fn fetch_backfill_messages(
    client: &Client,
    session: &JsonSession,
    peers: &mut HashMap<i64, Option<PeerRef>>,
    records: &[PendingMediaRecord],
) -> (
    HashMap<(i64, i32), grammers_client::message::Message>,
    HashSet<(i64, i32)>,
) {
    let mut by_key = HashMap::new();
    let mut failed = HashSet::new();
    let mut groups: BTreeMap<i64, Vec<i32>> = BTreeMap::new();
    for record in records {
        if let Ok(message_id) = i32::try_from(record.message_id) {
            groups.entry(record.chat_id).or_default().push(message_id);
        }
    }

    for (chat_id, ids) in groups {
        let peer_ref = match peers.get(&chat_id) {
            Some(value) => *value,
            None => {
                let resolved = match connection::resolve_marked_peer(client, session, chat_id).await
                {
                    Ok(peer) => connection::peer_ref_for(session, &peer).await.ok(),
                    Err(error) => {
                        tracing::warn!(
                            "Media-first backfill: cannot resolve chat {chat_id}: {error}"
                        );
                        None
                    }
                };
                if resolved.is_none() {
                    tracing::warn!("Media-first backfill: no peer reference for chat {chat_id}");
                }
                peers.insert(chat_id, resolved);
                resolved
            }
        };
        let Some(peer_ref) = peer_ref else {
            failed.extend(ids.into_iter().map(|id| (chat_id, id)));
            continue;
        };
        for chunk in ids.chunks(PENDING_MEDIA_FETCH_BATCH) {
            match connection::get_messages_by_id_with_retry_timeout(
                client,
                peer_ref,
                chunk,
                media_refresh_timeout(),
            )
            .await
            {
                Ok(messages) => {
                    for message in messages.into_iter().flatten() {
                        by_key.insert((chat_id, message.id()), message);
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        "Media-first backfill: message fetch failed for chat {chat_id}: {error}"
                    );
                    failed.extend(chunk.iter().map(|id| (chat_id, *id)));
                }
            }
        }
    }
    (by_key, failed)
}

/// Drain the eligible pending-media backlog oldest first before any new
/// messages are swept.
///
/// Selection is `downloaded = 0 AND skip_reason IS NULL` plus the live size,
/// type/MIME and chat filters, ordered by `(message_id, id)` with keyset
/// pagination so a batch never rescans the queue. Every row goes through the
/// normal resumable [`download_for_message_with_peer`] path (existing `.part`
/// and attempt accounting included). The pass ends when the queue is empty,
/// the capacity guard latches, `MEDIA_BACKFILL_MAX_SECONDS` elapses, or one
/// full page of rows has been attempted and only retryable failures remain.
pub async fn run_media_backfill(
    client: &Client,
    downloads: &DownloadPool,
    cfg: &Config,
    db: &Database,
    account_id: i64,
    session: &JsonSession,
) -> Result<MediaBackfillSummary> {
    let (filters, capped) = prepare_pending_media_selection(cfg, db, account_id).await;
    let mut summary = MediaBackfillSummary {
        capped,
        ..MediaBackfillSummary::default()
    };
    summary.initial_pending = count_pending_media(db, account_id, &filters).await?;
    tracing::info!(
        "Media-first backfill: {} eligible pending media row(s), {} attempt-capped",
        summary.initial_pending,
        summary.capped
    );
    if summary.initial_pending == 0 {
        summary.remaining_pending = 0;
        tracing::info!("Media-first backfill: backlog clear; message sweep may run");
        return Ok(summary);
    }

    let started = Instant::now();
    let batch_limit = cfg
        .pending_media_drain_batch_limit
        .clamp(1, PENDING_MEDIA_DRAIN_LIMIT);
    let mut after: Option<(i64, String)> = None;
    let mut peers: HashMap<i64, Option<PeerRef>> = HashMap::new();
    let mut last_id = 0i64;

    'backfill: loop {
        if media_backfill_time_exhausted(started.elapsed(), cfg.media_backfill_max_seconds) {
            summary.time_exhausted = true;
            break;
        }
        if media_capacity_paused(cfg) {
            summary.capacity_paused = true;
            break;
        }
        let selected =
            select_oldest_pending_media(db, account_id, &filters, batch_limit, after.as_ref())
                .await?;
        if selected.is_empty() {
            break;
        }
        let complete_page = selected.len() == batch_limit;
        if let Some(last) = selected.last() {
            last_id = last.message_id;
            after = Some((last.message_id, last.id.clone()));
        }
        tracing::info!(
            "Media-first backfill: draining {} row(s) from oldest message_id {} \
             (processed {}, downloaded {})",
            selected.len(),
            last_id,
            summary.processed,
            summary.downloaded
        );

        let (by_key, fetch_failed) =
            fetch_backfill_messages(client, session, &mut peers, &selected).await;
        for record in selected {
            if media_backfill_time_exhausted(started.elapsed(), cfg.media_backfill_max_seconds) {
                summary.time_exhausted = true;
                break 'backfill;
            }
            if media_capacity_paused(cfg) {
                summary.capacity_paused = true;
                break 'backfill;
            }
            summary.processed += 1;
            let message_id = match i32::try_from(record.message_id) {
                Ok(message_id) => message_id,
                Err(_) => {
                    if charge_permanent_pending_failure(db, account_id, &record).await {
                        summary.skipped += 1;
                    } else {
                        summary.failed += 1;
                    }
                    continue;
                }
            };
            if fetch_failed.contains(&(record.chat_id, message_id)) {
                // A fetch/peer failure leaves the row pending, but strict mode
                // cannot wait forever for an unreachable chat: charge one
                // attempt so repeated failures converge on the cap. A transient
                // outage can still be retried until then.
                let _ = charge_permanent_pending_failure(db, account_id, &record).await;
                summary.failed += 1;
                continue;
            }
            let Some(message) = by_key.get(&(record.chat_id, message_id)).cloned() else {
                if charge_permanent_pending_failure(db, account_id, &record).await {
                    summary.skipped += 1;
                } else {
                    summary.failed += 1;
                }
                continue;
            };
            let Some(media) = message.media() else {
                if charge_permanent_pending_failure(db, account_id, &record).await {
                    summary.skipped += 1;
                } else {
                    summary.failed += 1;
                }
                continue;
            };
            let Some(info) = describe(&media) else {
                if charge_permanent_pending_failure(db, account_id, &record).await {
                    summary.skipped += 1;
                } else {
                    summary.failed += 1;
                }
                continue;
            };
            if info.metadata_only
                || media_id(record.chat_id, record.message_id, &info.kind) != record.id
            {
                if charge_permanent_pending_failure(db, account_id, &record).await {
                    summary.skipped += 1;
                } else {
                    summary.failed += 1;
                }
                continue;
            }
            if info.youtube_video && !cfg.download_youtube_videos {
                // Configuration decline: retire it at the attempt cap so it
                // cannot keep the strict queue forever pending.
                if retire_policy_declined_pending(db, account_id, &record, filters.max_attempts)
                    .await
                {
                    summary.skipped += 1;
                } else {
                    summary.failed += 1;
                }
                continue;
            }
            let peer = message.peer_ref().await.ok().flatten();
            match download_for_message_with_peer(
                downloads,
                cfg,
                db,
                account_id,
                record.chat_id,
                record.message_id,
                &media,
                &info,
                peer,
            )
            .await
            {
                None => summary.skipped += 1,
                Some(row) => match store::upsert_media(db, account_id, &row).await {
                    Ok(()) => {
                        if row.downloaded {
                            summary.downloaded += 1;
                        } else {
                            summary.skipped += 1;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            "Media-first backfill: could not store a media row: {error}"
                        );
                        summary.failed += 1;
                    }
                },
            }
        }
        if !complete_page {
            break;
        }
    }

    summary.remaining_pending = count_pending_media(db, account_id, &filters).await?;
    tracing::info!(
        "Media-first backfill: pending {} -> {}; processed {} ({} downloaded, {} skipped, \
         {} failed), last message_id {}, stop={}",
        summary.initial_pending,
        summary.remaining_pending,
        summary.processed,
        summary.downloaded,
        summary.skipped,
        summary.failed,
        last_id,
        summary.stop_reason()
    );
    if summary.remaining_pending > 0 {
        tracing::warn!(
            "Media-first backfill still has {} eligible pending row(s) ({}); \
             message sweep is held this round",
            summary.remaining_pending,
            summary.stop_reason()
        );
    }
    Ok(summary)
}

/// One `VERIFY_MEDIA` pass checks at most this many rows, so a large archive
/// is verified across runs without holding a backup hostage.
pub const VERIFY_MEDIA_LIMIT: usize = 500;
/// Telegram accepts a bounded id list per `getMessages` request.
const VERIFY_MEDIA_FETCH_BATCH: usize = 100;
/// Suffix of the file a verification moves aside before replacing it.
const VERIFY_BACKUP_SUFFIX: &str = ".verify-bak";

/// One media row selected by the verification pass.
#[derive(Debug, Clone)]
struct VerifyMediaRecord {
    id: String,
    message_id: i64,
    chat_id: i64,
    kind: String,
    file_path: Option<String>,
    file_name: Option<String>,
    mime_type: Option<String>,
    file_size: Option<i64>,
    content_hash: Option<String>,
    skip_reason: Option<String>,
}

impl VerifyMediaRecord {
    fn from_row(row: &Value) -> Option<Self> {
        Some(Self {
            id: json_str(row, "id")?,
            message_id: json_i64(row, "message_id")?,
            chat_id: json_i64(row, "chat_id")?,
            kind: json_str(row, "type")?,
            file_path: json_str(row, "file_path"),
            file_name: json_str(row, "file_name"),
            mime_type: json_str(row, "mime_type"),
            file_size: json_i64(row, "file_size"),
            content_hash: json_str(row, "content_hash"),
            skip_reason: json_str(row, "skip_reason"),
        })
    }
}

/// What the filesystem says about one row's stored path.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ObservedMediaFile {
    Missing,
    BrokenSharedLink,
    Symlink,
    File { size: u64, hash: Option<String> },
    Unreadable,
}

/// The action verification takes for one row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VerifyMediaDecision {
    Ok,
    Missing,
    BrokenLink,
    Empty,
    SizeMismatch,
    HashMismatch,
    SkipSymlink,
    SkipMetadataOnly,
    SkipNoPath,
    SkipFiltered,
    SkipUnreadable,
}

impl VerifyMediaDecision {
    fn damaged(self) -> bool {
        matches!(self, Self::Empty | Self::SizeMismatch | Self::HashMismatch)
    }
}

/// Whether the operator's media settings leave this row downloadable.
///
/// Verification only repairs what a download would have stored anyway: a row
/// the size cap, media-type filter or chat skip list excludes is reported as
/// skipped, never fetched behind the operator's back.
fn verify_media_allowed(filters: &MediaRetryFilters, record: &VerifyMediaRecord) -> bool {
    if record.skip_reason.is_some() || METADATA_ONLY.contains(&record.kind.as_str()) {
        return false;
    }
    if filters.skip_chats.contains(&record.chat_id) {
        return false;
    }
    if let Some(size) = record.file_size {
        if size > filters.max_size_bytes {
            return false;
        }
    }
    if !filters.media_types.is_empty() && !filters.media_types.contains(&record.kind) {
        return false;
    }
    if record.kind == "document" {
        if record.mime_type.is_none() && record.file_name.is_none() {
            return true;
        }
        return document_mime_allowed(
            &filters.document_mime_types,
            &filters.document_mime_extensions,
            record.mime_type.as_deref(),
            record.file_name.as_deref(),
        );
    }
    true
}

/// The pure verification decision: config filters first, then the file facts.
///
/// A file is intact when it exists, is not empty, and is within 1% of its
/// declared size (the Python `VERIFY_MEDIA` rule). A stored `content_hash` is
/// compared exactly, but only after the size check passes; a read failure is
/// reported as unreadable rather than damaged.
fn verify_media_decision(
    record: &VerifyMediaRecord,
    filters: &MediaRetryFilters,
    observed: ObservedMediaFile,
) -> VerifyMediaDecision {
    if METADATA_ONLY.contains(&record.kind.as_str()) {
        return VerifyMediaDecision::SkipMetadataOnly;
    }
    if record.file_path.is_none() {
        return VerifyMediaDecision::SkipNoPath;
    }
    if !verify_media_allowed(filters, record) {
        return VerifyMediaDecision::SkipFiltered;
    }
    match observed {
        ObservedMediaFile::Missing => VerifyMediaDecision::Missing,
        ObservedMediaFile::BrokenSharedLink => VerifyMediaDecision::BrokenLink,
        ObservedMediaFile::Symlink => VerifyMediaDecision::SkipSymlink,
        ObservedMediaFile::Unreadable => VerifyMediaDecision::SkipUnreadable,
        ObservedMediaFile::File { size: 0, .. } => VerifyMediaDecision::Empty,
        ObservedMediaFile::File { size, hash } => {
            if let Some(expected) = record.file_size.filter(|value| *value > 0) {
                let delta = (size as f64 - expected as f64).abs();
                if delta > expected as f64 * 0.01 {
                    return VerifyMediaDecision::SizeMismatch;
                }
            }
            if let Some(expected) = record
                .content_hash
                .as_deref()
                .filter(|hash| !hash.is_empty())
            {
                match hash {
                    Some(actual) if actual == expected => {}
                    Some(_) => return VerifyMediaDecision::HashMismatch,
                    None => return VerifyMediaDecision::SkipUnreadable,
                }
            }
            VerifyMediaDecision::Ok
        }
    }
}

/// Read the facts the decision needs from disk.
fn observe_media_file(
    path: Option<&Path>,
    media_root: &Path,
    expected_size: Option<i64>,
    content_hash: Option<&str>,
) -> ObservedMediaFile {
    let Some(path) = path else {
        return ObservedMediaFile::Missing;
    };
    let link_metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ObservedMediaFile::Missing;
        }
        Err(_) => return ObservedMediaFile::Unreadable,
    };
    if link_metadata.file_type().is_symlink() {
        let shared = media_root.join(crate::media::SHARED_DIR_NAME);
        if crate::media::broken_shared_link_target(path, &shared).is_some() {
            return ObservedMediaFile::BrokenSharedLink;
        }
        // Links into a store this process may not follow (git-annex) are
        // trusted, as in Python.
        return ObservedMediaFile::Symlink;
    }
    if !link_metadata.is_file() {
        return ObservedMediaFile::Unreadable;
    }
    let size = link_metadata.len();
    if size == 0 {
        return ObservedMediaFile::File { size, hash: None };
    }
    // Hashing is only useful when the size rule passed; skip a large read for
    // a file already known to be the wrong length.
    let hash = content_hash.and_then(|_| {
        if let Some(expected_size) = expected_size.filter(|value| *value > 0) {
            let delta = (size as f64 - expected_size as f64).abs();
            if delta > expected_size as f64 * 0.01 {
                return None;
            }
        }
        crate::media::compute_file_hash(path)
    });
    ObservedMediaFile::File { size, hash }
}

/// The bounded row selection. Mirrors Python's `iter_media_for_verification`
/// (`downloaded = 1 OR file_path IS NOT NULL`) but stops at the run bound.
async fn select_verify_media(db: &Database, account_id: i64, limit: usize) -> Result<Vec<Value>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let rows = db
        .fetch_all(
            "SELECT id, message_id, chat_id, type, file_path, file_name, mime_type, file_size, \
             downloaded, content_hash, skip_reason FROM media \
             WHERE account_id = ? AND (downloaded = 1 OR file_path IS NOT NULL) \
             ORDER BY id LIMIT ?",
            &[Bind::I64(account_id), Bind::I64(limit as i64)],
        )
        .await?;
    Ok(rows)
}

/// Counters of one `VERIFY_MEDIA` pass. Identifiers and paths never appear.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct VerifyMediaSummary {
    pub checked: usize,
    pub verified: usize,
    pub missing: usize,
    pub corrupt: usize,
    pub restored: usize,
    pub repaired: usize,
    pub failed: usize,
    pub skipped: usize,
    pub broken_links: usize,
}

/// One row waiting for a Telegram re-download.
struct VerifyDownload {
    record: VerifyMediaRecord,
    decision: VerifyMediaDecision,
    resolved: Option<PathBuf>,
}

fn verify_backup_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(VERIFY_BACKUP_SUFFIX);
    PathBuf::from(name)
}

/// Move a corrupt file aside so the normal download path replaces it. A broken
/// `_shared` link is left in place: the download fills its target.
fn sidestep_corrupt_file(
    item: &VerifyDownload,
) -> std::result::Result<Option<PathBuf>, std::io::Error> {
    if !item.decision.damaged() {
        return Ok(None);
    }
    let Some(path) = item.resolved.as_deref() else {
        return Ok(None);
    };
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() {
        return Ok(None);
    }
    let backup = verify_backup_path(path);
    std::fs::rename(path, &backup)?;
    Ok(Some(backup))
}

fn restore_verify_backup(backup: Option<PathBuf>, path: Option<&Path>) {
    let (Some(backup), Some(path)) = (backup, path) else {
        return;
    };
    if std::fs::symlink_metadata(&backup).is_err() {
        return;
    }
    if let Err(error) = std::fs::rename(&backup, path) {
        tracing::warn!("Could not restore a sidestepped media file: {error}");
    }
}

/// Hand a row the download could not repair back to the pending drain.
///
/// Only a provably missing file is marked, and a broken link keeps its path so
/// the next download fills the `_shared` target in place.
async fn mark_verify_failure(
    db: &Database,
    account_id: i64,
    item: &VerifyDownload,
    root: &Path,
    had_backup: bool,
) {
    if had_backup {
        return;
    }
    if !crate::media::missing_under_root(item.resolved.as_deref(), root) {
        return;
    }
    let keep_path = item.decision == VerifyMediaDecision::BrokenLink;
    let sql = if keep_path {
        "UPDATE media SET downloaded = 0, download_date = NULL, download_attempts = 0 \
         WHERE account_id = ? AND id = ?"
    } else {
        "UPDATE media SET downloaded = 0, download_date = NULL, download_attempts = 0, \
         file_path = NULL WHERE account_id = ? AND id = ?"
    };
    if let Err(error) = db
        .execute(
            sql,
            &[Bind::I64(account_id), Bind::text(item.record.id.clone())],
        )
        .await
    {
        tracing::warn!("Could not mark a media row for re-download: {error}");
    }
}

/// Verify this account's archived media and re-download what is missing or
/// damaged, bounded by [`VERIFY_MEDIA_LIMIT`] rows per run.
///
/// Mirrors Python's `_verify_and_redownload_media`: a missing file is first
/// restored from a copy already on disk, and only then fetched from Telegram
/// through the normal resumable path. Counts are logged without ids or paths.
pub async fn verify_media_files(
    client: &Client,
    pool: &DownloadPool,
    cfg: &Config,
    db: &Database,
    account_id: i64,
    session: &JsonSession,
) -> Result<VerifyMediaSummary> {
    let mut summary = VerifyMediaSummary::default();
    if !cfg.download_media {
        tracing::warn!("Media verification skipped: DOWNLOAD_MEDIA is off, nothing was changed");
        return Ok(summary);
    }
    let Some(root) = crate::media::visible_media_root(&cfg.media_path) else {
        tracing::warn!(
            "Media verification skipped: the media folder is missing, unreadable or empty here. Nothing was changed"
        );
        return Ok(summary);
    };
    let filters = MediaRetryFilters::from_config(cfg);
    let rows = select_verify_media(db, account_id, VERIFY_MEDIA_LIMIT).await?;
    summary.checked = rows.len();
    if rows.len() == VERIFY_MEDIA_LIMIT {
        tracing::info!("Media verification: checking the first {VERIFY_MEDIA_LIMIT} rows this run");
    }

    let mut downloads: BTreeMap<i64, Vec<VerifyDownload>> = BTreeMap::new();
    for row in rows {
        let Some(record) = VerifyMediaRecord::from_row(&row) else {
            summary.skipped += 1;
            continue;
        };
        let resolved =
            crate::media::resolve_stored_media_path(record.file_path.as_deref(), &cfg.media_path);
        let observed = observe_media_file(
            resolved.as_deref(),
            &cfg.media_path,
            record.file_size,
            record.content_hash.as_deref(),
        );
        let decision = verify_media_decision(&record, &filters, observed);
        match decision {
            VerifyMediaDecision::Ok => summary.verified += 1,
            VerifyMediaDecision::Missing | VerifyMediaDecision::BrokenLink => {
                if decision == VerifyMediaDecision::BrokenLink {
                    summary.broken_links += 1;
                }
                summary.missing += 1;
                // A missing file is first looked for on disk: under its name
                // in _shared, the chat's other id form, or a row with the same
                // hash (Python's repair_media_row with refetch=False).
                let outcome =
                    crate::media::repair_media_row(db, &row, &cfg.media_path, account_id, false)
                        .await;
                if outcome == crate::media::STATE_RESTORED {
                    summary.restored += 1;
                    summary.repaired += 1;
                } else if outcome == crate::media::STATE_PRESENT {
                    summary.verified += 1;
                } else if outcome == crate::media::STATE_KEPT
                    || outcome == crate::media::STATE_PLACEHOLDER
                    || outcome == crate::media::STATE_NOT_VISIBLE
                {
                    summary.skipped += 1;
                } else {
                    downloads
                        .entry(record.chat_id)
                        .or_default()
                        .push(VerifyDownload {
                            record,
                            decision,
                            resolved,
                        });
                }
            }
            VerifyMediaDecision::Empty
            | VerifyMediaDecision::SizeMismatch
            | VerifyMediaDecision::HashMismatch => {
                summary.corrupt += 1;
                downloads
                    .entry(record.chat_id)
                    .or_default()
                    .push(VerifyDownload {
                        record,
                        decision,
                        resolved,
                    });
            }
            VerifyMediaDecision::SkipSymlink
            | VerifyMediaDecision::SkipMetadataOnly
            | VerifyMediaDecision::SkipNoPath
            | VerifyMediaDecision::SkipFiltered
            | VerifyMediaDecision::SkipUnreadable => summary.skipped += 1,
        }
    }

    for (chat_id, items) in downloads {
        let peer = match connection::resolve_marked_peer(client, session, chat_id).await {
            Ok(peer) => peer,
            Err(error) => {
                tracing::warn!("Cannot access a chat for media verification: {error}");
                summary.failed += items.len();
                continue;
            }
        };
        let peer_ref = match connection::peer_ref_for(session, &peer).await {
            Ok(reference) => reference,
            Err(error) => {
                tracing::warn!("Cannot address a chat for media verification: {error}");
                summary.failed += items.len();
                continue;
            }
        };
        let mut valid: Vec<(i32, VerifyDownload)> = Vec::new();
        for item in items {
            match i32::try_from(item.record.message_id) {
                Ok(message_id) => valid.push((message_id, item)),
                Err(_) => summary.failed += 1,
            }
        }
        if valid.is_empty() {
            continue;
        }
        let ids: Vec<i32> = valid.iter().map(|(id, _)| *id).collect();
        let mut by_id: HashMap<i32, grammers_client::message::Message> = HashMap::new();
        let mut fetch_failed: HashSet<i32> = HashSet::new();
        for chunk in ids.chunks(VERIFY_MEDIA_FETCH_BATCH) {
            match connection::get_messages_by_id_with_retry_timeout(
                client,
                peer_ref,
                chunk,
                media_refresh_timeout(),
            )
            .await
            {
                Ok(messages) => {
                    for message in messages.into_iter().flatten() {
                        by_id.insert(message.id(), message);
                    }
                }
                Err(error) => {
                    tracing::warn!("Cannot fetch messages for media verification: {error}");
                    fetch_failed.extend(chunk.iter().copied());
                }
            }
        }

        for (message_id, item) in valid {
            if fetch_failed.contains(&message_id) {
                summary.failed += 1;
                continue;
            }
            let Some(message) = by_id.get(&message_id).cloned() else {
                summary.failed += 1;
                mark_verify_failure(db, account_id, &item, &root, false).await;
                continue;
            };
            let Some(media) = message.media() else {
                summary.failed += 1;
                mark_verify_failure(db, account_id, &item, &root, false).await;
                continue;
            };
            let Some(info) = describe(&media) else {
                summary.failed += 1;
                mark_verify_failure(db, account_id, &item, &root, false).await;
                continue;
            };
            // The message's media changed since this row was written; an edit
            // owns that replacement, not verification. Leave the old row alone.
            if info.metadata_only
                || media_id(chat_id, item.record.message_id, &info.kind) != item.record.id
            {
                summary.failed += 1;
                continue;
            }
            if info.youtube_video && !cfg.download_youtube_videos {
                summary.skipped += 1;
                continue;
            }

            let backup = match sidestep_corrupt_file(&item) {
                Ok(backup) => backup,
                Err(error) => {
                    tracing::warn!("Could not sidestep a damaged media file: {error}");
                    summary.failed += 1;
                    continue;
                }
            };
            let peer = message.peer_ref().await.ok().flatten();
            let row = download_for_message_with_peer(
                pool,
                cfg,
                db,
                account_id,
                chat_id,
                item.record.message_id,
                &media,
                &info,
                peer,
            )
            .await;
            match row {
                Some(row) if row.downloaded => {
                    match store::upsert_media(db, account_id, &row).await {
                        Ok(()) => {
                            summary.repaired += 1;
                            if let Some(backup) = backup {
                                let _ = std::fs::remove_file(backup);
                            }
                        }
                        Err(error) => {
                            tracing::warn!("Could not store a verified media row: {error}");
                            summary.failed += 1;
                            restore_verify_backup(backup, item.resolved.as_deref());
                        }
                    }
                }
                _ => {
                    summary.failed += 1;
                    let had_backup = backup.is_some();
                    if let Some(backup) = backup {
                        if std::fs::symlink_metadata(&backup).is_ok() {
                            match std::fs::rename(
                                &backup,
                                item.resolved.as_deref().unwrap_or(&backup),
                            ) {
                                Ok(()) => {}
                                Err(error) => {
                                    tracing::warn!(
                                        "Could not restore a sidestepped media file: {error}"
                                    );
                                }
                            }
                        }
                    }
                    mark_verify_failure(db, account_id, &item, &root, had_backup).await;
                }
            }
        }
    }

    tracing::info!(
        "Media verification: verified {}, missing {}, repaired {}, failed {}",
        summary.verified,
        summary.missing + summary.corrupt,
        summary.repaired,
        summary.failed
    );
    tracing::debug!(
        "Media verification details: checked {}, corrupt {}, restored {}, skipped {}, broken links {}",
        summary.checked,
        summary.corrupt,
        summary.restored,
        summary.skipped,
        summary.broken_links
    );
    Ok(summary)
}

/// The profile-photo id this account sees for a peer.
pub fn peer_photo_id(peer: &Peer) -> Option<i64> {
    match peer {
        Peer::User(user) => user.photo().map(|photo| photo.photo_id),
        Peer::Group(group) => group.photo().map(|photo| photo.photo_id),
        Peer::Channel(channel) => channel.photo().map(|photo| photo.photo_id),
        Peer::Community(community) => community.photo().map(|photo| photo.photo_id),
    }
}

/// Download the current avatar when the archive does not already have it.
/// Best-effort: every failure is logged and swallowed.
pub async fn download_avatar(client: &Client, cfg: &Config, peer: &Peer, marked_id: i64) {
    let photo_id = match peer_photo_id(peer) {
        Some(id) => id,
        None => return,
    };
    let folder = match peer {
        Peer::User(_) => "users",
        _ => "chats",
    };
    let directory = cfg.media_path.join("avatars").join(folder);
    let filename = format!("{marked_id}_{photo_id}.jpg");
    let path = directory.join(filename);
    if std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 0 {
        return;
    }
    if let Err(error) = std::fs::create_dir_all(&directory) {
        tracing::debug!("Could not create avatar directory: {error}");
        return;
    }
    match peer.photo(false).await {
        Ok(Some(photo)) => match client.download_media(&photo, &path).await {
            Ok(()) => tracing::debug!("Avatar downloaded"),
            Err(error) => tracing::debug!("Avatar download failed: {error}"),
        },
        Ok(None) => {}
        Err(error) => tracing::debug!("Avatar unavailable: {error}"),
    }
}

/// Turn raw wire media into the payload the viewer reads from `raw_data`.
pub fn extract_message_media_payload(
    message: &grammers_client::message::Message,
    seen_at: Option<NaiveDateTime>,
) -> Option<(String, Value)> {
    match &message.raw {
        tl::enums::Message::Message(raw) => raw
            .media
            .as_ref()
            .and_then(|media| extract_payload(media, seen_at)),
        _ => None,
    }
}

/// Media classification from a raw wire object, for the rare kinds the
/// high-level enum drops (invoice, story, giveaway, ...).
pub fn classify_raw(raw: &tl::enums::MessageMedia) -> Option<MediaInfo> {
    let kind = match raw {
        tl::enums::MessageMedia::Empty | tl::enums::MessageMedia::Unsupported => "unsupported",
        tl::enums::MessageMedia::Game(_) => "game",
        tl::enums::MessageMedia::Invoice(_) => "invoice",
        tl::enums::MessageMedia::Story(_) => "story",
        tl::enums::MessageMedia::Giveaway(_) => "giveaway",
        tl::enums::MessageMedia::GiveawayResults(_) => "giveaway_results",
        tl::enums::MessageMedia::ToDo(_) => "todo",
        tl::enums::MessageMedia::PaidMedia(_) => "paid_media",
        _ => return None,
    };
    Some(MediaInfo::metadata(kind))
}

/// Ensure the parent directory of a media root exists before a run writes to
/// it. A missing volume is a hard failure (same policy as the Python backup).
pub fn prepare_media_root(cfg: &Config) -> Result<()> {
    std::fs::create_dir_all(&cfg.media_path).map_err(|error| {
        Error::Other(anyhow::anyhow!(
            "creating media directory {}: {error}",
            cfg.media_path.display()
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Backend;
    use grammers_client::sender::RpcError;
    use grammers_session::types::PeerAuth;
    use sqlx::sqlite::SqlitePoolOptions;

    fn rpc_error(name: &str, code: i32) -> InvocationError {
        InvocationError::Rpc(RpcError {
            code,
            name: name.to_string(),
            value: None,
            caused_by: None,
        })
    }

    #[test]
    fn refresh_prefers_the_message_peer_reference() {
        let marked = -1_001_332_262_318_i64;
        let peer_id = connection::peer_id_from_marked(marked).expect("channel id");
        let session_peer = PeerRef {
            id: peer_id,
            auth: PeerAuth::from_hash(42),
        };
        assert_eq!(refresh_peer(Some(session_peer), marked), Some(session_peer));

        // Without the message's reference an ambient one is still built (hash
        // 0), and an id outside Telegram's ranges yields none.
        let ambient = refresh_peer(None, marked).expect("ambient ref");
        assert_eq!(ambient.id, peer_id);
        assert_eq!(ambient.auth, PeerAuth::default());
        assert_eq!(refresh_peer(None, 0), None);
    }

    #[test]
    fn refreshable_errors_are_the_exact_python_set() {
        for name in [
            "FILE_REFERENCE_EXPIRED",
            "FILE_REFERENCE_INVALID",
            "LOCATION_NOT_AVAILABLE",
            "LOCATION_INVALID",
        ] {
            assert!(
                should_refresh(&rpc_error(name, 400)),
                "{name} should refresh"
            );
        }
        for name in [
            "CHANNEL_INVALID",
            "MEDIA_EMPTY",
            "FILE_ID_INVALID",
            "FILE_REFERENCE_EXPIRED_EXTRA",
            "FLOOD_WAIT",
        ] {
            assert!(
                !should_refresh(&rpc_error(name, 400)),
                "{name} must not refresh"
            );
        }
    }

    #[test]
    fn refresh_lookup_reaches_through_the_download_io_wrapper() {
        // `Client::download_media` wraps the RPC failure in `io::Error`, so the
        // refresh decision must follow the source chain.
        let expired = InvocationError::Io(std::io::Error::other(rpc_error(
            "FILE_REFERENCE_EXPIRED",
            400,
        )));
        assert!(should_refresh(&expired));
        let location = InvocationError::Io(std::io::Error::other(rpc_error(
            "LOCATION_NOT_AVAILABLE",
            400,
        )));
        assert!(should_refresh(&location));
        let plain = InvocationError::Io(std::io::Error::other("connection reset"));
        assert!(!should_refresh(&plain));
    }

    #[test]
    fn short_downloads_use_pythons_exact_declared_size() {
        // A video document that stopped one byte early is short ...
        assert!(is_short_download(Some(5_000_000), 4_999_999, "video"));
        // ... while the full or a larger file is complete.
        assert!(!is_short_download(Some(5_000_000), 5_000_000, "video"));
        assert!(!is_short_download(Some(5_000_000), 5_000_001, "video"));

        // A photo's declared size is its largest rendition.
        assert!(is_short_download(Some(90_000), 89_999, "photo"));
        assert!(!is_short_download(Some(90_000), 90_000, "photo"));

        // No declared size never fails; a missing file is short when one exists.
        assert!(!is_short_download(None, 0, "video"));
        assert!(is_short_download(Some(10), -1, "video"));

        // Metadata-only kinds never have bytes to compare.
        assert!(!is_short_download(Some(10), 0, "contact"));
    }

    #[test]
    fn attempt_budget_is_clamped_to_one_through_ten() {
        assert_eq!(clamp_media_attempts(0), 1);
        assert_eq!(clamp_media_attempts(1), 1);
        assert_eq!(clamp_media_attempts(3), 3);
        assert_eq!(clamp_media_attempts(10), 10);
        assert_eq!(clamp_media_attempts(11), 10);
        assert_eq!(clamp_media_attempts(i64::MAX), 10);
    }

    #[test]
    fn backoff_is_bounded_exponential_with_jitter() {
        for attempt in 1..=6u32 {
            let base = MEDIA_RETRY_BACKOFF_BASE_SECONDS * 2f64.powi(attempt as i32 - 1);
            let value = backoff(attempt).as_secs_f64();
            assert!(
                value >= base && value < base + MEDIA_RETRY_BACKOFF_JITTER_SECONDS,
                "attempt {attempt}: {value} outside [{base}, {})",
                base + MEDIA_RETRY_BACKOFF_JITTER_SECONDS
            );
        }
        assert!(
            backoff(u32::MAX).as_secs_f64()
                <= MEDIA_RETRY_BACKOFF_MAX_SECONDS + MEDIA_RETRY_BACKOFF_JITTER_SECONDS
        );
    }

    #[test]
    fn part_file_is_a_deterministic_sibling_of_the_target() {
        let target = Path::new("/archive/media/-100123/123_photo.jpg");
        let part = part_path(target);
        assert_eq!(
            part,
            PathBuf::from("/archive/media/-100123/123_photo.jpg.part")
        );
        // No pid component: a later run can find and resume the same part.
        assert_eq!(part_path(target), part);
    }

    #[test]
    fn resume_plan_truncates_a_trailing_partial_chunk() {
        assert_eq!(resume_plan(0, 4096), (0, 0));
        assert_eq!(resume_plan(4095, 4096), (0, 0));
        assert_eq!(resume_plan(4096, 4096), (4096, 1));
        assert_eq!(resume_plan(4097, 4096), (4096, 1));
        assert_eq!(resume_plan(8193, 4096), (8192, 2));

        let chunk = DOWNLOAD_CHUNK_SIZE as u64;
        assert_eq!(
            resume_plan(chunk * 3 + 17, DOWNLOAD_CHUNK_SIZE),
            (chunk * 3, 3)
        );
        // A malformed chunk size must not divide by zero.
        assert_eq!(resume_plan(1234, 0), (0, 0));
    }

    #[test]
    fn a_complete_part_is_finalized_without_a_transfer() {
        assert_eq!(
            plan_part(Some(7_000), Some(7_000), DOWNLOAD_CHUNK_SIZE),
            PartPlan::Complete
        );
        assert_eq!(
            plan_part(Some(7_001), Some(7_000), DOWNLOAD_CHUNK_SIZE),
            PartPlan::Restart
        );
        assert_eq!(
            plan_part(Some(7_000), Some(7_001), DOWNLOAD_CHUNK_SIZE),
            PartPlan::Resume { keep: 0, skip: 0 }
        );
    }

    #[test]
    fn oversize_part_is_discarded_and_smaller_part_resumes() {
        // Larger than declared: cannot be a prefix of this file.
        assert_eq!(
            plan_part(Some(5_000_001), Some(5_000_000), DOWNLOAD_CHUNK_SIZE),
            PartPlan::Restart
        );
        // No declared size: still resume what we have, aligned to a chunk.
        assert_eq!(
            plan_part(Some(10_000), None, 4096),
            PartPlan::Resume {
                keep: 8192,
                skip: 2
            }
        );
        // Missing part starts from zero.
        assert_eq!(plan_part(None, Some(5_000_000), 4096), PartPlan::Restart);
    }

    #[test]
    fn attempts_cap_skips_at_or_above_max_and_increments_on_failure() {
        assert!(!attempts_exhausted(4, 5));
        assert!(attempts_exhausted(5, 5));
        assert!(attempts_exhausted(6, 5));
        // A non-positive cap disables downloads rather than looping forever.
        assert!(attempts_exhausted(0, 0));
        assert!(attempts_exhausted(0, -1));

        assert_eq!(attempts_after_failure(0, false), 1);
        assert_eq!(attempts_after_failure(4, false), 5);
        assert_eq!(attempts_after_failure(-3, false), 1);
        assert_eq!(attempts_after_failure(i64::MAX, false), i64::MAX);
        // A run that advanced the part is progress, not a consumed attempt.
        assert_eq!(attempts_after_failure(0, true), 0);
        assert_eq!(attempts_after_failure(4, true), 4);
        assert_eq!(attempts_after_failure(-3, true), 0);
        assert_eq!(attempts_after_failure(i64::MAX, true), i64::MAX);
    }

    #[test]
    fn part_growth_is_measured_in_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let part = dir.path().join("x.part");
        std::fs::write(&part, vec![0u8; 10]).expect("write");
        assert!(!part_grew_since(&part, 10));
        assert!(part_grew_since(&part, 9));
        assert!(!part_grew_since(&dir.path().join("missing"), 0));
        std::fs::write(&part, vec![0u8; 11]).expect("grow");
        assert!(part_grew_since(&part, 10));
    }

    #[test]
    fn capacity_guard_stops_at_the_disk_reserve_or_run_budget() {
        // Reserve boundary: free == reserve is already below the safety floor
        // unless nothing is about to be downloaded.
        assert_eq!(
            media_capacity_stop(Some(100), 101, 0, 0, 0),
            Some(MediaCapacityStop::DiskReserve)
        );
        assert_eq!(media_capacity_stop(Some(101), 101, 0, 0, 0), None);
        // The next file must fit above the reserve.
        assert_eq!(media_capacity_stop(Some(200), 100, 0, 0, 100), None);
        assert_eq!(
            media_capacity_stop(Some(199), 100, 0, 0, 100),
            Some(MediaCapacityStop::DiskReserve)
        );
        assert_eq!(
            media_capacity_stop(Some(90), 100, 0, 0, 0),
            Some(MediaCapacityStop::DiskReserve)
        );
        // An unknown platform free size leaves only the byte budget.
        assert_eq!(media_capacity_stop(None, 100, 0, 0, 100), None);

        // Per-run budget: reaching the cap stops before the next file.
        assert_eq!(media_capacity_stop(Some(u64::MAX), 0, 99, 100, 1), None);
        assert_eq!(
            media_capacity_stop(Some(u64::MAX), 0, 99, 100, 2),
            Some(MediaCapacityStop::RunBudget)
        );
        assert_eq!(
            media_capacity_stop(Some(u64::MAX), 0, 100, 100, 0),
            Some(MediaCapacityStop::RunBudget)
        );
        // A zero cap disables the budget even with huge counters.
        assert_eq!(media_capacity_stop(Some(u64::MAX), 0, 500, 0, 0), None);
    }

    #[test]
    fn refresh_progress_is_not_charged_as_a_failed_attempt() {
        // A refreshable retry that advanced the part is not a dead attempt:
        // the lifetime counter is preserved, so a 63 %/94 % partial is not
        // abandoned after five transient runs.
        assert_eq!(attempts_after_failure(4, true), 4);
        assert_eq!(attempts_after_failure(0, true), 0);
        // A run that wrote nothing is a consumed attempt.
        assert_eq!(attempts_after_failure(4, false), 5);
    }

    #[test]
    fn the_default_512_mib_reserve_and_64_gib_budget_boundaries_hold() {
        const MIB: u64 = 1024 * 1024;
        const RESERVE: u64 = 512 * MIB;
        // Below / exactly at / above the default reserve.
        assert_eq!(
            media_capacity_stop(Some(RESERVE - 1), RESERVE, 0, 0, 0),
            Some(MediaCapacityStop::DiskReserve)
        );
        assert_eq!(media_capacity_stop(Some(RESERVE), RESERVE, 0, 0, 0), None);
        assert_eq!(
            media_capacity_stop(Some(RESERVE + 1), RESERVE, 0, 0, 0),
            None
        );
        // The next file must fit above the reserve.
        assert_eq!(
            media_capacity_stop(Some(RESERVE + 1023), RESERVE, 0, 0, 1024),
            Some(MediaCapacityStop::DiskReserve)
        );
        assert_eq!(
            media_capacity_stop(Some(RESERVE + 1024), RESERVE, 0, 0, 1024),
            None
        );

        const BUDGET: u64 = 64 * 1024 * MIB;
        assert_eq!(
            media_capacity_stop(Some(u64::MAX), 0, BUDGET - 1, BUDGET, 2),
            Some(MediaCapacityStop::RunBudget)
        );
        assert_eq!(
            media_capacity_stop(Some(u64::MAX), 0, BUDGET - 1, BUDGET, 1),
            None
        );
        assert_eq!(
            media_capacity_stop(Some(u64::MAX), 0, BUDGET, BUDGET, 0),
            Some(MediaCapacityStop::RunBudget)
        );
    }

    #[test]
    fn download_timeout_zero_disables_and_positive_seconds_bound_each_chunk() {
        assert_eq!(attempt_timeout(0), None);
        assert_eq!(attempt_timeout(-1), None);
        assert_eq!(attempt_timeout(3600), Some(Duration::from_secs(3600)));
    }

    #[test]
    fn media_flood_threshold_decides_resume_versus_future_run() {
        assert!(flood_resume_allowed(60, 60));
        assert!(flood_resume_allowed(1, 60));
        assert!(!flood_resume_allowed(61, 60));
        // Non-positive thresholds disable in-transfer absorption, like Python.
        assert!(!flood_resume_allowed(0, 0));
        assert!(!flood_resume_allowed(5, -1));

        assert!(!flood_exceeds_max_wait(3600, 3600));
        assert!(flood_exceeds_max_wait(3601, 3600));
    }

    #[test]
    fn an_absorbed_flood_sleeps_the_server_wait_plus_jitter() {
        for _ in 0..20 {
            let delay = flood_resume_delay(10).as_secs_f64();
            assert!((10.5..12.0).contains(&delay), "delay {delay}");
        }
    }

    #[test]
    fn flood_decision_sleeps_above_threshold_and_stops_at_cap_or_max_wait() {
        // At or below the threshold: in-request absorb, even on the last attempt.
        assert_eq!(flood_decision(60, 60, 3600, 3, 3), FloodDecision::Absorb);
        assert_eq!(flood_decision(0, 60, 3600, 3, 3), FloodDecision::Absorb);
        // Above the threshold but legal: sleep and spend a media attempt.
        assert_eq!(flood_decision(61, 60, 3600, 1, 3), FloodDecision::Retry);
        // Above the threshold on the last attempt: stop for this run.
        assert_eq!(flood_decision(61, 60, 3600, 3, 3), FloodDecision::Stop);
        // MAX_FLOOD_WAIT_SECONDS always wins, threshold or attempt budget.
        assert_eq!(flood_decision(3601, 60, 3600, 1, 3), FloodDecision::Stop);
        assert_eq!(flood_decision(61, 60, 60, 1, 3), FloodDecision::Stop);
        // A non-positive threshold disables in-request absorption.
        assert_eq!(flood_decision(5, 0, 3600, 1, 3), FloodDecision::Retry);
    }

    #[test]
    fn flood_retry_sleep_uses_server_wait_or_backoff_plus_jitter() {
        let short = flood_retry_delay(1, 1, 2.0, 300.0).as_secs_f64();
        assert!((2.5..4.0).contains(&short), "short {short}");

        let long = flood_retry_delay(100, 1, 2.0, 300.0).as_secs_f64();
        assert!((100.5..102.0).contains(&long), "long {long}");

        let capped = flood_retry_delay(1, 10, 2.0, 300.0).as_secs_f64();
        assert!((300.5..302.0).contains(&capped), "capped {capped}");
    }

    fn retry_filters() -> MediaRetryFilters {
        MediaRetryFilters {
            max_attempts: 5,
            max_size_bytes: 1_000,
            skip_chats: HashSet::from([-100]),
            media_types: BTreeSet::from(["video".to_string(), "document".to_string()]),
            document_mime_types: BTreeSet::from(["application/pdf".to_string()]),
            document_mime_extensions: BTreeSet::from([".pdf".to_string()]),
        }
    }

    fn pending_record(
        id: &str,
        chat_id: i64,
        kind: &str,
        download_attempts: i64,
    ) -> PendingMediaRecord {
        PendingMediaRecord {
            id: id.to_string(),
            message_id: 1,
            chat_id,
            kind: kind.to_string(),
            mime_type: None,
            file_name: None,
            file_size: None,
            download_attempts,
            skip_reason: None,
        }
    }

    #[test]
    fn pending_selection_predicate_honors_cap_skip_metadata_size_and_filters() {
        let filters = retry_filters();
        let base = pending_record("1_1_video", 1, "video", 4);
        assert!(pending_media_allowed(&filters, &base));

        let mut capped = base.clone();
        capped.download_attempts = 5;
        assert!(!pending_media_allowed(&filters, &capped));

        let mut skipped = base.clone();
        skipped.skip_reason = Some("filtered".to_string());
        assert!(!pending_media_allowed(&filters, &skipped));

        assert!(!pending_media_allowed(
            &filters,
            &pending_record("1_1_contact", 1, "contact", 0)
        ));

        let mut at_cap = base.clone();
        at_cap.file_size = Some(1_000);
        assert!(pending_media_allowed(&filters, &at_cap));
        let mut over_cap = base.clone();
        over_cap.file_size = Some(1_001);
        assert!(!pending_media_allowed(&filters, &over_cap));

        assert!(!pending_media_allowed(
            &filters,
            &pending_record("1_1_photo", 1, "photo", 0)
        ));
        assert!(!pending_media_allowed(
            &filters,
            &pending_record("1_1_video", -100, "video", 0)
        ));

        let mut pdf = pending_record("1_1_document", 1, "document", 0);
        pdf.mime_type = Some("application/pdf; charset=x".to_string());
        assert!(pending_media_allowed(&filters, &pdf));

        let mut text = pending_record("1_1_document", 1, "document", 0);
        text.mime_type = Some("text/plain".to_string());
        assert!(!pending_media_allowed(&filters, &text));

        let mut by_extension = pending_record("1_1_document", 1, "document", 0);
        by_extension.file_name = Some("report.PDF".to_string());
        assert!(pending_media_allowed(&filters, &by_extension));

        // Neither MIME nor name: keep it so the live message can decide.
        assert!(pending_media_allowed(
            &filters,
            &pending_record("1_1_document", 1, "document", 0)
        ));
    }

    #[test]
    fn pending_media_filter_placeholders_match_binds() {
        let filters = retry_filters();
        let (sql, binds) = pending_media_filter(&filters, 1);
        assert_eq!(sql.matches('?').count(), binds.len());
    }

    #[test]
    fn pending_selection_is_bounded_before_grouping() {
        let filters = retry_filters();
        let rows = vec![
            pending_record("1", 1, "video", 0),
            pending_record("2", 1, "video", 1),
            pending_record("3", 2, "video", 0),
            pending_record("4", 2, "video", 1),
            pending_record("5", 3, "video", 0),
        ];
        let bounded = bounded_pending_records(&filters, rows, 2);
        assert_eq!(
            bounded
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            vec!["1", "2"]
        );
        let groups = group_pending_by_chat(bounded);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups.get(&1).map(Vec::len), Some(2));

        let rows = vec![
            pending_record("1", 1, "video", 0),
            pending_record("2", 1, "video", 1),
            pending_record("3", 2, "video", 0),
        ];
        let groups = group_pending_by_chat(bounded_pending_records(&filters, rows, 10));
        assert_eq!(groups.len(), 2);
        assert_eq!(
            groups[&1]
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            vec!["1", "2"]
        );
        assert_eq!(
            groups[&2]
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            vec!["3"]
        );
    }

    #[test]
    fn automatic_pending_drain_respects_the_interval_and_time_budget() {
        assert!(!pending_drain_due(Some(59), 60));
        assert!(pending_drain_due(Some(60), 60));
        assert!(pending_drain_due(None, 60));
        // A non-positive interval keeps the old "end of sweep only" behavior.
        assert!(!pending_drain_due(Some(3600), 0));

        assert!(!pending_drain_time_exhausted(Duration::from_secs(59), 60));
        assert!(pending_drain_time_exhausted(Duration::from_secs(60), 60));
        assert!(!pending_drain_time_exhausted(Duration::from_secs(600), 0));
        assert!(!pending_drain_time_exhausted(Duration::ZERO, 1));
    }

    #[test]
    fn pending_selection_prioritizes_existing_parts_longest_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("1")).expect("chat dir");
        std::fs::write(root.join("1").join("short.mp4.part"), vec![0u8; 5]).expect("part");
        std::fs::write(root.join("1").join("long.mp4.part"), vec![0u8; 9]).expect("part");
        std::fs::write(root.join("1").join("empty.mp4.part"), Vec::<u8>::new()).expect("part");

        let filters = retry_filters();
        let mut short = pending_record("short", 1, "video", 0);
        short.file_name = Some("short.mp4".to_string());
        let mut long = pending_record("long", 1, "video", 0);
        long.file_name = Some("long.mp4".to_string());
        let mut empty = pending_record("empty", 1, "video", 0);
        empty.file_name = Some("empty.mp4".to_string());
        let mut fresh = pending_record("fresh", 1, "video", 0);
        fresh.file_name = Some("fresh.mp4".to_string());
        let mut unnamed = pending_record("unnamed", 1, "video", 0);
        unnamed.file_name = None;

        let selected = prioritized_pending_records(
            root,
            &filters,
            vec![short, long, empty, fresh, unnamed],
            10,
        );
        assert_eq!(
            selected
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            vec!["long", "short", "empty", "fresh", "unnamed"]
        );
        // The limit is applied after the priority ordering.
        let bounded = prioritized_pending_records(
            root,
            &filters,
            vec![pending_record("fresh", 1, "video", 0), {
                let mut part = pending_record("part", 1, "video", 0);
                part.file_name = Some("long.mp4".to_string());
                part
            }],
            1,
        );
        assert_eq!(bounded[0].id, "part");
    }

    #[test]
    fn media_backfill_wall_clock_zero_disables_and_positive_bounds() {
        assert!(!media_backfill_time_exhausted(Duration::ZERO, 0));
        assert!(!media_backfill_time_exhausted(Duration::from_secs(59), 60));
        assert!(media_backfill_time_exhausted(Duration::from_secs(60), 60));
        assert!(media_backfill_time_exhausted(
            Duration::from_secs(3_600),
            60
        ));
    }

    fn cursor_row(kind: &str, downloaded: bool, skip: Option<&str>, attempts: i64) -> MediaRow {
        MediaRow {
            id: format!("1_10_{kind}"),
            message_id: 10,
            chat_id: 1,
            kind: kind.to_string(),
            file_path: None,
            file_name: None,
            file_size: Some(1),
            mime_type: None,
            width: None,
            height: None,
            duration: None,
            content_hash: None,
            downloaded,
            download_attempts: attempts,
            skip_reason: skip.map(str::to_string),
            download_date: None,
            telegram_file_id: None,
            freshly_downloaded: false,
        }
    }

    #[test]
    fn only_actionable_pending_media_holds_the_message_cursor() {
        // Capacity pause, transient failure and a missing part all leave an
        // actionable row: the cursor must stay behind the message.
        assert!(media_row_blocks_cursor(
            &cursor_row("video", false, None, 0),
            5
        ));
        assert!(media_row_blocks_cursor(
            &cursor_row("video", false, None, 4),
            5
        ));
        // A completed file never blocks, even if a stale counter exists.
        assert!(!media_row_blocks_cursor(
            &cursor_row("video", true, None, 0),
            5
        ));
        // Explicit operator/filter decisions advance the cursor.
        assert!(!media_row_blocks_cursor(
            &cursor_row("video", false, Some("oversize"), 0),
            5
        ));
        assert!(!media_row_blocks_cursor(
            &cursor_row("video", false, Some("filtered"), 0),
            5
        ));
        // The lifetime attempt cap is terminal, not a permanent sweep stall.
        assert!(!media_row_blocks_cursor(
            &cursor_row("video", false, None, 5),
            5
        ));
        assert!(!media_row_blocks_cursor(
            &cursor_row("video", false, None, 9),
            5
        ));
        // Metadata-only rows carry no file at all.
        assert!(!media_row_blocks_cursor(
            &cursor_row("contact", false, None, 0),
            5
        ));
    }

    #[test]
    fn backfill_summary_only_permits_the_sweep_after_the_queue_clears() {
        let mut summary = MediaBackfillSummary {
            initial_pending: 3,
            remaining_pending: 1,
            ..MediaBackfillSummary::default()
        };
        assert!(!summary.allows_sweep());
        assert_eq!(summary.stop_reason(), "retryable failures remain");

        summary.capacity_paused = true;
        assert_eq!(summary.stop_reason(), "capacity guard");

        summary.capacity_paused = false;
        summary.time_exhausted = true;
        assert_eq!(summary.stop_reason(), "wall-clock limit");

        summary.remaining_pending = 0;
        assert!(summary.allows_sweep());
        assert_eq!(summary.stop_reason(), "media backlog clear");
    }

    #[tokio::test]
    async fn oldest_pending_selection_is_keyset_ordered_and_excludes_non_actionable_rows() {
        let db = memory_media_db().await;
        // Eligible rows, inserted out of message order.
        insert_backfill_media(&db, "msg_50_video", 50, 1, "video", 0, None, 0).await;
        insert_backfill_media(&db, "msg_10_video", 10, 1, "video", 0, None, 0).await;
        insert_backfill_media(&db, "msg_10_document", 10, 1, "document", 0, None, 0).await;
        // Not actionable: downloaded, explicit skip, attempt-capped, metadata.
        insert_backfill_media(&db, "msg_20_video", 20, 1, "video", 1, None, 0).await;
        insert_backfill_media(&db, "msg_30_video", 30, 1, "video", 0, Some("oversize"), 0).await;
        insert_backfill_media(&db, "msg_40_video", 40, 1, "video", 0, Some("filtered"), 0).await;
        insert_backfill_media(&db, "msg_35_video", 35, 1, "video", 0, None, 5).await;
        insert_backfill_media(&db, "msg_60_contact", 60, 1, "contact", 0, None, 0).await;

        let filters = retry_filters();
        let first = select_oldest_pending_media(&db, 1, &filters, 2, None)
            .await
            .expect("first page");
        assert_eq!(
            first.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            vec!["msg_10_document", "msg_10_video"]
        );
        assert_eq!(
            first.iter().map(|row| row.message_id).collect::<Vec<_>>(),
            vec![10, 10]
        );

        let after = Some((first[1].message_id, first[1].id.clone()));
        let second = select_oldest_pending_media(&db, 1, &filters, 2, after.as_ref())
            .await
            .expect("second page");
        assert_eq!(
            second.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            vec!["msg_50_video"]
        );
        assert!(
            second.iter().all(|row| row.message_id >= 50),
            "keyset must not return a row before the cursor"
        );
        let after = Some((second[0].message_id, second[0].id.clone()));
        let exhausted = select_oldest_pending_media(&db, 1, &filters, 2, after.as_ref())
            .await
            .expect("exhausted page");
        assert!(exhausted.is_empty());
    }

    #[tokio::test]
    async fn media_backfill_restarts_from_the_oldest_pending_without_a_cursor() {
        let db = memory_media_db().await;
        insert_backfill_media(&db, "msg_10_video", 10, 1, "video", 0, None, 0).await;
        insert_backfill_media(&db, "msg_20_video", 20, 1, "video", 0, None, 0).await;
        insert_backfill_media(&db, "msg_30_video", 30, 1, "video", 0, None, 0).await;

        let filters = retry_filters();
        let first = select_oldest_pending_media(&db, 1, &filters, 2, None)
            .await
            .expect("first pass");
        assert_eq!(
            first.iter().map(|row| row.message_id).collect::<Vec<_>>(),
            vec![10, 20]
        );
        // Simulate a completed batch: those rows leave the eligible queue.
        db.execute(
            "UPDATE media SET downloaded = 1 WHERE id IN (?, ?)",
            &[Bind::text("msg_10_video"), Bind::text("msg_20_video")],
        )
        .await
        .expect("mark downloaded");

        // A fresh process keeps no cursor: selection must resume at the next
        // oldest pending row, never at a later high-water mark.
        let resumed = select_oldest_pending_media(&db, 1, &filters, 2, None)
            .await
            .expect("resumed pass");
        assert_eq!(
            resumed
                .iter()
                .map(|row| row.id.as_str())
                .collect::<Vec<_>>(),
            vec!["msg_30_video"]
        );
        assert_eq!(
            count_pending_media(&db, 1, &filters)
                .await
                .expect("pending count"),
            1
        );
    }

    #[tokio::test]
    async fn policy_declined_row_is_retired_instead_of_blocking_the_queue() {
        let db = memory_media_db().await;
        insert_backfill_media(&db, "msg_10_video", 10, 1, "video", 0, None, 0).await;
        let filters = retry_filters();
        let record = select_oldest_pending_media(&db, 1, &filters, 1, None)
            .await
            .expect("pending row")
            .into_iter()
            .next()
            .expect("one row");
        assert!(
            retire_policy_declined_pending(&db, 1, &record, filters.max_attempts).await,
            "the UPDATE must succeed"
        );
        let row = db
            .fetch_one(
                "SELECT download_attempts FROM media WHERE id = ?",
                &[Bind::text("msg_10_video")],
            )
            .await
            .expect("attempts query")
            .expect("row");
        assert_eq!(
            json_i64(&row, "download_attempts"),
            Some(filters.max_attempts)
        );
        assert!(
            select_oldest_pending_media(&db, 1, &filters, 1, None)
                .await
                .expect("selection")
                .is_empty(),
            "a retired policy row must leave the actionable queue"
        );
    }

    async fn memory_media_db() -> Database {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("sqlite memory");
        sqlx::query(
            "CREATE TABLE media (\
             id TEXT PRIMARY KEY, account_id INTEGER NOT NULL, chat_id INTEGER NOT NULL, \
             message_id INTEGER, type TEXT NOT NULL, downloaded INTEGER NOT NULL, \
             download_attempts INTEGER NOT NULL DEFAULT 0, file_size INTEGER, \
             mime_type TEXT, file_name TEXT, skip_reason TEXT)",
        )
        .execute(&pool)
        .await
        .expect("media schema");
        Database {
            sqlite: Some(pool),
            postgres: None,
            backend: Backend::Sqlite,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_media(
        db: &Database,
        id: &str,
        chat_id: i64,
        kind: &str,
        mime: Option<&str>,
        name: Option<&str>,
        size: Option<i64>,
        downloaded: i64,
        skip: Option<&str>,
    ) {
        db.execute(
            "INSERT INTO media \
             (id, account_id, chat_id, type, mime_type, file_name, file_size, downloaded, skip_reason) \
             VALUES (?, 1, ?, ?, ?, ?, ?, ?, ?)",
            &[
                Bind::text(id),
                Bind::I64(chat_id),
                Bind::text(kind),
                Bind::opt_text(mime),
                Bind::opt_text(name),
                Bind::opt_i64(size),
                Bind::I64(downloaded),
                Bind::opt_text(skip),
            ],
        )
        .await
        .expect("insert media");
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_backfill_media(
        db: &Database,
        id: &str,
        message_id: i64,
        chat_id: i64,
        kind: &str,
        downloaded: i64,
        skip: Option<&str>,
        attempts: i64,
    ) {
        db.execute(
            "INSERT INTO media \
             (id, account_id, chat_id, message_id, type, downloaded, download_attempts, skip_reason) \
             VALUES (?, 1, ?, ?, ?, ?, ?, ?)",
            &[
                Bind::text(id),
                Bind::I64(chat_id),
                Bind::I64(message_id),
                Bind::text(kind),
                Bind::I64(downloaded),
                Bind::I64(attempts),
                Bind::opt_text(skip),
            ],
        )
        .await
        .expect("insert backfill media");
    }

    async fn skip_reason_of(db: &Database, id: &str) -> Option<String> {
        let row = db
            .fetch_one(
                "SELECT skip_reason FROM media WHERE id = ?",
                &[Bind::text(id)],
            )
            .await
            .expect("query skip reason")
            .expect("media row");
        json_str(&row, "skip_reason")
    }

    fn reconcile_filters(max_size_bytes: i64) -> MediaRetryFilters {
        MediaRetryFilters {
            max_attempts: 5,
            max_size_bytes,
            skip_chats: HashSet::new(),
            media_types: BTreeSet::new(),
            document_mime_types: BTreeSet::new(),
            document_mime_extensions: BTreeSet::new(),
        }
    }

    #[tokio::test]
    async fn reconcile_clears_historical_oversize_when_the_cap_is_unlimited() {
        let db = memory_media_db().await;
        insert_media(
            &db,
            "big",
            1,
            "video",
            None,
            None,
            Some(2_060_914_774),
            0,
            Some("oversize"),
        )
        .await;
        insert_media(
            &db,
            "small",
            1,
            "photo",
            None,
            None,
            Some(1),
            0,
            Some("oversize"),
        )
        .await;
        insert_media(
            &db,
            "filtered",
            1,
            "video",
            None,
            None,
            Some(10),
            0,
            Some("filtered"),
        )
        .await;
        insert_media(
            &db,
            "done",
            1,
            "video",
            None,
            None,
            Some(500),
            1,
            Some("oversize"),
        )
        .await;
        // Metadata-only rows are outside the classification.
        insert_media(
            &db,
            "contact",
            1,
            "contact",
            None,
            None,
            Some(0),
            0,
            Some("oversize"),
        )
        .await;

        let filters = reconcile_filters(i64::MAX); // MAX_MEDIA_SIZE_MB=0
        let counts = reconcile_media_skip_reasons(&db, 1, &filters, true)
            .await
            .expect("reconcile");
        assert_eq!(counts.cleared, 4);
        assert_eq!(counts.oversize, 0);
        assert_eq!(counts.filtered, 0);
        assert!(!counts.oversize_deferred);
        for id in ["big", "small", "filtered", "done"] {
            assert_eq!(skip_reason_of(&db, id).await, None, "{id} should clear");
        }
        assert_eq!(
            skip_reason_of(&db, "contact").await.as_deref(),
            Some("oversize"),
            "metadata-only rows must not be rewritten"
        );
    }

    #[tokio::test]
    async fn reconcile_does_not_release_oversize_without_capacity_opt_in() {
        let db = memory_media_db().await;
        insert_media(
            &db,
            "big",
            1,
            "video",
            None,
            None,
            Some(2_060_914_774),
            0,
            Some("oversize"),
        )
        .await;
        insert_media(
            &db,
            "filtered",
            1,
            "photo",
            None,
            None,
            Some(10),
            0,
            Some("filtered"),
        )
        .await;

        // Default policy: historical oversize is deferred, not cleared.
        let filters = reconcile_filters(i64::MAX);
        let counts = reconcile_media_skip_reasons(&db, 1, &filters, false)
            .await
            .expect("reconcile");
        assert!(counts.oversize_deferred);
        assert_eq!(counts.cleared, 1); // filtered still reconciles
        assert_eq!(
            skip_reason_of(&db, "big").await.as_deref(),
            Some("oversize")
        );
        assert_eq!(skip_reason_of(&db, "filtered").await, None);

        // The pure policy is the other half of the gate.
        assert!(!oversize_release_allowed(
            false,
            2_060_914_774,
            Some(u64::MAX),
            0
        ));
        assert!(!oversize_release_allowed(
            true,
            2_060_914_774,
            Some(1_000),
            10
        ));
        assert!(oversize_release_allowed(
            true,
            2_060_914_774,
            Some(u64::MAX),
            0
        ));
    }

    #[tokio::test]
    async fn reconcile_keeps_true_oversize_and_filtered_rows_but_clears_relaxed_ones() {
        const MAX: i64 = 100 * 1024 * 1024;
        let db = memory_media_db().await;
        insert_media(
            &db,
            "under_cap",
            1,
            "video",
            None,
            None,
            Some(50 * 1024 * 1024),
            0,
            Some("oversize"),
        )
        .await;
        insert_media(
            &db,
            "over_cap",
            1,
            "video",
            None,
            None,
            Some(150 * 1024 * 1024),
            0,
            Some("oversize"),
        )
        .await;
        insert_media(
            &db,
            "now_allowed",
            1,
            "video",
            None,
            None,
            Some(10),
            0,
            Some("filtered"),
        )
        .await;
        insert_media(
            &db,
            "still_filtered",
            1,
            "photo",
            None,
            None,
            Some(10),
            0,
            Some("filtered"),
        )
        .await;
        insert_media(
            &db,
            "skipped_chat",
            -100,
            "video",
            None,
            None,
            Some(10),
            0,
            Some("filtered"),
        )
        .await;
        insert_media(
            &db,
            "done_over",
            1,
            "video",
            None,
            None,
            Some(150 * 1024 * 1024),
            1,
            Some("oversize"),
        )
        .await;
        // Unjudged rows (written before migration 030 / a previous cap).
        insert_media(
            &db,
            "unjudged_big",
            1,
            "video",
            None,
            None,
            Some(150 * 1024 * 1024),
            0,
            None,
        )
        .await;
        insert_media(
            &db,
            "unjudged_photo",
            1,
            "photo",
            None,
            None,
            Some(10),
            0,
            None,
        )
        .await;
        insert_media(
            &db,
            "unjudged_video",
            1,
            "video",
            None,
            None,
            Some(10),
            0,
            None,
        )
        .await;
        insert_media(&db, "contact", 1, "contact", None, None, Some(0), 0, None).await;

        let mut filters = reconcile_filters(MAX);
        filters.media_types = BTreeSet::from(["video".to_string()]);
        filters.skip_chats = HashSet::from([-100]);
        let counts = reconcile_media_skip_reasons(&db, 1, &filters, true)
            .await
            .expect("reconcile");
        assert_eq!(counts.cleared, 3); // under_cap, now_allowed, done_over
        assert_eq!(counts.oversize, 1); // unjudged_big
        assert_eq!(counts.filtered, 1); // unjudged_photo

        assert_eq!(skip_reason_of(&db, "under_cap").await, None);
        assert_eq!(
            skip_reason_of(&db, "over_cap").await.as_deref(),
            Some("oversize")
        );
        assert_eq!(skip_reason_of(&db, "now_allowed").await, None);
        assert_eq!(
            skip_reason_of(&db, "still_filtered").await.as_deref(),
            Some("filtered")
        );
        assert_eq!(
            skip_reason_of(&db, "skipped_chat").await.as_deref(),
            Some("filtered")
        );
        assert_eq!(skip_reason_of(&db, "done_over").await, None);
        assert_eq!(
            skip_reason_of(&db, "unjudged_big").await.as_deref(),
            Some("oversize")
        );
        assert_eq!(
            skip_reason_of(&db, "unjudged_photo").await.as_deref(),
            Some("filtered")
        );
        assert_eq!(skip_reason_of(&db, "unjudged_video").await, None);
        assert_eq!(skip_reason_of(&db, "contact").await, None);

        // Idempotent: a second pass changes nothing and clears nothing.
        let again = reconcile_media_skip_reasons(&db, 1, &filters, true)
            .await
            .expect("second reconcile");
        assert_eq!(again, SkipReasonCounts::default());
        assert_eq!(
            skip_reason_of(&db, "over_cap").await.as_deref(),
            Some("oversize")
        );
        assert_eq!(
            skip_reason_of(&db, "unjudged_photo").await.as_deref(),
            Some("filtered")
        );
    }

    #[tokio::test]
    async fn reconcile_document_mime_filter_keeps_only_judgeable_and_matching_rows() {
        let db = memory_media_db().await;
        insert_media(
            &db,
            "pdf",
            1,
            "document",
            Some("application/pdf"),
            Some("a.pdf"),
            Some(10),
            0,
            Some("filtered"),
        )
        .await;
        insert_media(
            &db,
            "txt",
            1,
            "document",
            Some("text/plain"),
            Some("a.txt"),
            Some(10),
            0,
            Some("filtered"),
        )
        .await;
        insert_media(
            &db,
            "unknown",
            1,
            "document",
            None,
            None,
            Some(10),
            0,
            Some("filtered"),
        )
        .await;
        insert_media(
            &db,
            "photo",
            1,
            "photo",
            None,
            None,
            Some(10),
            0,
            Some("filtered"),
        )
        .await;
        insert_media(
            &db,
            "unjudged_txt",
            1,
            "document",
            Some("text/plain"),
            Some("b.txt"),
            Some(10),
            0,
            None,
        )
        .await;

        let mut filters = reconcile_filters(i64::MAX);
        filters.document_mime_types = BTreeSet::from(["application/pdf".to_string()]);
        filters.document_mime_extensions = BTreeSet::from([".pdf".to_string()]);
        let counts = reconcile_media_skip_reasons(&db, 1, &filters, true)
            .await
            .expect("reconcile");

        assert_eq!(counts.cleared, 3); // pdf, unknown, photo
        assert_eq!(counts.filtered, 1); // unjudged_txt
        assert_eq!(skip_reason_of(&db, "pdf").await, None);
        assert_eq!(
            skip_reason_of(&db, "txt").await.as_deref(),
            Some("filtered")
        );
        assert_eq!(skip_reason_of(&db, "unknown").await, None);
        assert_eq!(skip_reason_of(&db, "photo").await, None);
        assert_eq!(
            skip_reason_of(&db, "unjudged_txt").await.as_deref(),
            Some("filtered")
        );
    }

    fn verify_filters() -> MediaRetryFilters {
        MediaRetryFilters {
            max_attempts: 5,
            max_size_bytes: 1_000,
            skip_chats: HashSet::from([-100]),
            media_types: BTreeSet::new(),
            document_mime_types: BTreeSet::new(),
            document_mime_extensions: BTreeSet::new(),
        }
    }

    fn verify_record(
        kind: &str,
        file_size: Option<i64>,
        content_hash: Option<&str>,
    ) -> VerifyMediaRecord {
        VerifyMediaRecord {
            id: format!("1_1_{kind}"),
            message_id: 1,
            chat_id: 1,
            kind: kind.to_string(),
            file_path: Some("/archive/media/1/file.bin".to_string()),
            file_name: Some("file.bin".to_string()),
            mime_type: None,
            file_size,
            content_hash: content_hash.map(str::to_string),
            skip_reason: None,
        }
    }

    fn observed_file(size: u64, hash: Option<&str>) -> ObservedMediaFile {
        ObservedMediaFile::File {
            size,
            hash: hash.map(str::to_string),
        }
    }

    #[test]
    fn verify_present_file_within_one_percent_is_ok() {
        let filters = verify_filters();
        let record = verify_record("video", Some(1_000), None);
        assert_eq!(
            verify_media_decision(&record, &filters, observed_file(1_000, None)),
            VerifyMediaDecision::Ok
        );
        // Python allows a 1% difference for encoding variations.
        assert_eq!(
            verify_media_decision(&record, &filters, observed_file(1_010, None)),
            VerifyMediaDecision::Ok
        );
        assert_eq!(
            verify_media_decision(&record, &filters, observed_file(990, None)),
            VerifyMediaDecision::Ok
        );
    }

    #[test]
    fn verify_size_mismatch_and_empty_file_need_a_download() {
        let filters = verify_filters();
        let record = verify_record("video", Some(1_000), None);
        assert_eq!(
            verify_media_decision(&record, &filters, observed_file(1_011, None)),
            VerifyMediaDecision::SizeMismatch
        );
        assert_eq!(
            verify_media_decision(&record, &filters, observed_file(500, None)),
            VerifyMediaDecision::SizeMismatch
        );
        assert_eq!(
            verify_media_decision(&record, &filters, observed_file(0, None)),
            VerifyMediaDecision::Empty
        );
    }

    #[test]
    fn verify_missing_and_broken_shared_link_are_missing() {
        let filters = verify_filters();
        let record = verify_record("photo", Some(500), None);
        assert_eq!(
            verify_media_decision(&record, &filters, ObservedMediaFile::Missing),
            VerifyMediaDecision::Missing
        );
        assert_eq!(
            verify_media_decision(&record, &filters, ObservedMediaFile::BrokenSharedLink),
            VerifyMediaDecision::BrokenLink
        );
        // A link into a store this process cannot follow is trusted.
        assert_eq!(
            verify_media_decision(&record, &filters, ObservedMediaFile::Symlink),
            VerifyMediaDecision::SkipSymlink
        );
    }

    #[test]
    fn verify_stored_hash_must_match_exactly() {
        let filters = verify_filters();
        let record = verify_record("document", Some(100), Some("abc"));
        assert_eq!(
            verify_media_decision(&record, &filters, observed_file(100, Some("abc"))),
            VerifyMediaDecision::Ok
        );
        assert_eq!(
            verify_media_decision(&record, &filters, observed_file(100, Some("def"))),
            VerifyMediaDecision::HashMismatch
        );
        // A stored hash that cannot be read is not evidence of damage.
        assert_eq!(
            verify_media_decision(&record, &filters, observed_file(100, None)),
            VerifyMediaDecision::SkipUnreadable
        );
    }

    #[test]
    fn verify_filtered_oversize_and_metadata_rows_are_skipped() {
        let mut filters = verify_filters();
        filters.media_types = BTreeSet::from(["video".to_string()]);

        let filtered = verify_record("photo", Some(100), None);
        assert_eq!(
            verify_media_decision(&filtered, &filters, observed_file(100, None)),
            VerifyMediaDecision::SkipFiltered
        );

        let mut oversize = verify_record("video", Some(1_001), None);
        oversize.file_size = Some(1_001);
        assert_eq!(
            verify_media_decision(&oversize, &filters, observed_file(1_001, None)),
            VerifyMediaDecision::SkipFiltered
        );

        let mut skipped = verify_record("video", Some(100), None);
        skipped.skip_reason = Some("oversize".to_string());
        assert_eq!(
            verify_media_decision(&skipped, &filters, observed_file(100, None)),
            VerifyMediaDecision::SkipFiltered
        );

        assert_eq!(
            verify_media_decision(
                &verify_record("contact", Some(0), None),
                &filters,
                ObservedMediaFile::Missing
            ),
            VerifyMediaDecision::SkipMetadataOnly
        );

        let mut no_path = verify_record("video", Some(100), None);
        no_path.file_path = None;
        assert_eq!(
            verify_media_decision(&no_path, &filters, ObservedMediaFile::Missing),
            VerifyMediaDecision::SkipNoPath
        );
    }
}
