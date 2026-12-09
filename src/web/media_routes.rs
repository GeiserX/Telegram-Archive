//! Media bytes, thumbnails, avatars, custom emoji and transcript routes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use crate::db::Bind;
use crate::web::auth::{AuthUser, MasterUser};
use crate::web::public::{
    self, cached_avatar_path, exact_avatar_path, media_display_filename, media_relative_path,
    media_version_number, parse_media_key, resolve_media_path,
};
use crate::web::state::{AppState, ChatContext, UserContext};

use super::json_error;

type ApiResult = std::result::Result<Response, Response>;

const GATED_MEDIA_CACHE_CONTROL: &str = "private, no-cache";
const CUSTOM_EMOJI_CACHE_CONTROL: &str = "private, max-age=31536000, immutable";
const THUMBNAIL_SIZES: &[i64] = &[200, 320, 400];
const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "bmp", "tiff"];
const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mkv", "avi", "mov", "webm", "m4v", "3gp"];
const TRANSCRIPT_OPEN_STATUSES: &[&str] = &["queued", "running"];
const TRANSCRIPT_ASK_WINDOW_SECONDS: f64 = 600.0;
const TRANSCRIPT_ASK_WAIT_WINDOW_HOURS: i64 = 24;

fn internal_error(_error: anyhow::Error) -> Response {
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

fn missing(detail: &str) -> Response {
    json_error(StatusCode::NOT_FOUND, detail)
}

fn forbidden(detail: &str) -> Response {
    json_error(StatusCode::FORBIDDEN, detail)
}

fn conflict(detail: &str) -> Response {
    json_error(StatusCode::CONFLICT, detail)
}

// ---------------------------------------------------------------------------
// Media row resolution
// ---------------------------------------------------------------------------

fn row_value(row: &Value) -> Value {
    row.clone()
}

async fn entitled_media_row(
    state: &AppState,
    chat: &ChatContext,
    media_key: &str,
    earlier_media: bool,
) -> Result<Value, Response> {
    let Some((message_id, media_type)) = parse_media_key(media_key) else {
        return Err(missing("File not found"));
    };
    if let Some(number) = media_version_number(&media_type) {
        if !earlier_media {
            return Err(missing("File not found"));
        }
        let row = state
            .db
            .fetch_one(
                "SELECT account_id, media_id AS id, message_id, chat_id, type, file_path, \
                        file_name, file_size, mime_type, width, height, duration, downloaded \
                 FROM media_versions WHERE account_id = ? AND chat_id = ? AND message_id = ? \
                 ORDER BY id ASC LIMIT 1 OFFSET ?",
                &[
                    Bind::I64(chat.account_id),
                    Bind::I64(chat.chat_id),
                    Bind::I64(message_id),
                    Bind::I64(number - 1),
                ],
            )
            .await
            .map_err(internal_error)?;
        return row
            .map(|row| row_value(&row))
            .ok_or_else(|| missing("File not found"));
    }
    // Fast path: Python/Rust media ids are `chat_id_message_id_type`, and the
    // primary key is `(account_id, id)`. The old predicate matched the
    // unindexed `type` and `ORDER BY downloaded` through `idx_media_downloaded`,
    // scanning every media row in a chat (12 ms on the 21k-media production
    // copy). A two-candidate PK lookup is ~0.02 ms; the old query remains the
    // fallback for archives whose ids use another shape.
    let canonical_id = format!("{}_{}_{}", chat.chat_id, message_id, media_type);
    let account_prefixed_id = format!(
        "{}_{}_{}_{}",
        chat.account_id, chat.chat_id, message_id, media_type
    );
    let exact = state
        .db
        .fetch_one(
            "SELECT account_id, id, message_id, chat_id, type, file_path, file_name, file_size, \
                    mime_type, width, height, duration, downloaded \
             FROM media WHERE account_id = ? AND id IN (?, ?) LIMIT 1",
            &[
                Bind::I64(chat.account_id),
                Bind::text(&canonical_id),
                Bind::text(&account_prefixed_id),
            ],
        )
        .await
        .map_err(internal_error)?;
    if let Some(row) = exact {
        let same_shape = row.get("chat_id").and_then(Value::as_i64) == Some(chat.chat_id)
            && row.get("message_id").and_then(Value::as_i64) == Some(message_id)
            && row.get("type").and_then(Value::as_str) == Some(media_type.as_str());
        if same_shape {
            return Ok(row_value(&row));
        }
    }
    let row = state
        .db
        .fetch_one(
            "SELECT account_id, id, message_id, chat_id, type, file_path, file_name, file_size, \
                    mime_type, width, height, duration, downloaded \
             FROM media WHERE account_id = ? AND chat_id = ? AND message_id = ? AND type = ? \
             ORDER BY downloaded DESC, id ASC LIMIT 1",
            &[
                Bind::I64(chat.account_id),
                Bind::I64(chat.chat_id),
                Bind::I64(message_id),
                Bind::text(media_type.as_str()),
            ],
        )
        .await
        .map_err(internal_error)?;
    row.map(|row| row_value(&row))
        .ok_or_else(|| missing("File not found"))
}

fn media_root(state: &AppState) -> Result<&Path, Response> {
    if !state.cfg.media_path.exists() {
        return Err(missing("Media directory not configured"));
    }
    Ok(&state.cfg.media_path)
}

// ---------------------------------------------------------------------------
// Gated file responses (ETag / Range / 304)
// ---------------------------------------------------------------------------

fn parse_etag(metadata: &std::fs::Metadata) -> String {
    let modified = metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    format!("\"{}-{modified}\"", metadata.len())
}

fn if_none_match(headers: &HeaderMap, etag: &str) -> bool {
    let Some(value) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    value.split(',').map(|tag| tag.trim()).any(|tag| {
        let tag = tag.strip_prefix("W/").unwrap_or(tag);
        tag == "*" || tag == etag
    })
}

fn parse_range(value: &str, length: u64) -> Option<(u64, u64)> {
    let value = value.trim().strip_prefix("bytes=")?;
    if value.contains(',') {
        return None;
    }
    let (start, end) = value.split_once('-')?;
    if start.is_empty() {
        let suffix: u64 = end.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = length.saturating_sub(suffix);
        return Some((start, length.saturating_sub(1)));
    }
    let start: u64 = start.parse().ok()?;
    if start >= length {
        return None;
    }
    let end = if end.is_empty() {
        length.saturating_sub(1)
    } else {
        end.parse::<u64>().ok()?.min(length.saturating_sub(1))
    };
    if end < start {
        return None;
    }
    Some((start, end))
}

/// RFC 7233 `Content-Range` for a 206 response: `bytes start-end/total`.
fn content_range_header(start: u64, body_length: u64, total: u64) -> String {
    debug_assert!(body_length > 0);
    let end = start.saturating_add(body_length.saturating_sub(1));
    format!("bytes {start}-{end}/{total}")
}

async fn file_body(path: PathBuf, start: u64, length: u64) -> axum::body::Body {
    let Ok(mut file) = tokio::fs::File::open(&path).await else {
        return axum::body::Body::empty();
    };
    if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return axum::body::Body::empty();
    }
    let stream =
        futures_util::stream::unfold((Some(file), length), |(file, remaining)| async move {
            let mut file = file?;
            if remaining == 0 {
                return None;
            }
            let mut chunk = vec![0u8; remaining.min(64 * 1024) as usize];
            match file.read(&mut chunk).await {
                Ok(0) => None,
                Ok(read) => {
                    chunk.truncate(read);
                    Some((
                        Ok::<_, std::io::Error>(bytes::Bytes::from(chunk)),
                        (Some(file), remaining - read as u64),
                    ))
                }
                Err(error) => Some((Err(error), (None, 0))),
            }
        });
    axum::body::Body::from_stream(stream)
}

async fn gated_file(
    headers: &HeaderMap,
    path: &Path,
    media_type: &str,
    cache_control: &str,
    extra: &[(HeaderName, HeaderValue)],
) -> Response {
    let Ok(metadata) = tokio::fs::metadata(path).await else {
        return missing("File not found");
    };
    if !metadata.is_file() {
        return missing("File not found");
    }
    let etag = parse_etag(&metadata);
    if if_none_match(headers, &etag) {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_str(cache_control)
                .unwrap_or_else(|_| HeaderValue::from_static(GATED_MEDIA_CACHE_CONTROL)),
        );
        if let Ok(value) = HeaderValue::from_str(&etag) {
            response.headers_mut().insert(header::ETAG, value);
        }
        return response;
    }
    let length = metadata.len();
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_range(value, length));
    let (status, start, body_length) = match range {
        Some((start, end)) => (StatusCode::PARTIAL_CONTENT, start, end - start + 1),
        None => (StatusCode::OK, 0, length),
    };
    let body = file_body(path.to_path_buf(), start, body_length).await;
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(media_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    response
        .headers_mut()
        .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_str(cache_control)
            .unwrap_or_else(|_| HeaderValue::from_static(GATED_MEDIA_CACHE_CONTROL)),
    );
    if let Ok(value) = HeaderValue::from_str(&etag) {
        response.headers_mut().insert(header::ETAG, value);
    }
    if let Ok(value) = HeaderValue::from_str(&body_length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    if let Ok(modified) = metadata.modified() {
        let modified: DateTime<Utc> = modified.into();
        if let Ok(value) =
            HeaderValue::from_str(&modified.format("%a, %d %b %Y %H:%M:%S GMT").to_string())
        {
            response.headers_mut().insert(header::LAST_MODIFIED, value);
        }
    }
    if status == StatusCode::PARTIAL_CONTENT {
        if let Ok(value) = HeaderValue::from_str(&content_range_header(start, body_length, length))
        {
            response.headers_mut().insert(header::CONTENT_RANGE, value);
        }
    }
    for (name, value) in extra {
        response.headers_mut().insert(name.clone(), value.clone());
    }
    response
}

fn file_extension(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default()
}

fn inline_media_type(name: &str) -> Option<String> {
    let ext = file_extension(name);
    if ext == "tgs" {
        return Some("application/x-tgsticker".to_string());
    }
    let guessed = mime_guess::from_path(name)
        .first_raw()
        .map(ToString::to_string)?;
    let lower = guessed.to_ascii_lowercase();
    if lower == "image/svg+xml" {
        return None;
    }
    let family = lower.split('/').next().unwrap_or("");
    if matches!(family, "image" | "video" | "audio") || lower == "application/pdf" {
        Some(guessed)
    } else {
        None
    }
}

fn attachment_header(name: &str) -> HeaderValue {
    let safe = name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-' | '~'));
    let value = if safe {
        format!("attachment; filename=\"{name}\"")
    } else {
        format!("attachment; filename*=utf-8''{}", urlencoding::encode(name))
    };
    HeaderValue::from_str(&value).unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

// ---------------------------------------------------------------------------
// Thumbnails
// ---------------------------------------------------------------------------

fn resolve_cache_dir(state: &AppState) -> Option<PathBuf> {
    if let Ok(value) = std::env::var("THUMBNAIL_CACHE_DIR") {
        if !value.trim().is_empty() {
            let path = PathBuf::from(value);
            if std::fs::create_dir_all(&path).is_ok() {
                return Some(path);
            }
        }
    }
    let candidate = state.cfg.media_path.join(".thumbs");
    if std::fs::create_dir_all(&candidate).is_ok() {
        return Some(candidate);
    }
    let fallback = std::env::temp_dir().join("telegram-archive-thumbs");
    std::fs::create_dir_all(&fallback).ok()?;
    Some(fallback)
}

pub async fn thumbnail(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    headers: HeaderMap,
    AxumPath((size, chat_ref, media_key)): AxumPath<(i64, String, String)>,
) -> ApiResult {
    let root = media_root(&state)?;
    if user.no_download {
        return Err(forbidden("Downloads disabled for this account"));
    }
    if !THUMBNAIL_SIZES.contains(&size) {
        return Err(missing("Thumbnail not available"));
    }
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let row = entitled_media_row(&state, &chat, &media_key, true).await?;
    let Some(file_path) = public::value_str(&row, "file_path") else {
        return Err(missing("Thumbnail not available"));
    };
    let Some(relative) = media_relative_path(file_path, root) else {
        return Err(missing("Thumbnail not available"));
    };
    let (folder, filename) = match relative.rsplit_once('/') {
        Some((folder, filename)) if !folder.is_empty() => {
            (folder.to_string(), filename.to_string())
        }
        _ => return Err(missing("Thumbnail not available")),
    };
    let extension = file_extension(&filename);
    let is_image = IMAGE_EXTENSIONS.contains(&extension.as_str());
    let is_video = VIDEO_EXTENSIONS.contains(&extension.as_str());
    if !is_image && !is_video {
        return Err(missing("Thumbnail not available"));
    }
    let Some(cache_dir) = resolve_cache_dir(&state) else {
        return Err(missing("Thumbnail not available"));
    };
    // One generator for both kinds: `crate::media::ensure_thumbnail` decodes an
    // image or runs ffmpeg for a video, honours the requested size, and stores
    // a WebP. Serving the original video here (as this route used to) sends
    // 200 `video/mp4` bytes into an `<img>` and leaves the still broken.
    let Some((thumb, _resolved_folder)) = crate::media::ensure_thumbnail(
        root,
        size as u32,
        &folder,
        &filename,
        Some(&cache_dir),
        true,
    )
    .await
    else {
        return Err(missing("Thumbnail not available"));
    };
    Ok(gated_file(
        &headers,
        &thumb,
        "image/webp",
        GATED_MEDIA_CACHE_CONTROL,
        &[],
    )
    .await)
}

// ---------------------------------------------------------------------------
// Avatars
// ---------------------------------------------------------------------------

async fn serve_avatar_path(state: &AppState, headers: &HeaderMap, relative: &str) -> Response {
    let root = match media_root(state) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let Some(path) = resolve_media_path(relative, root) else {
        return missing("File not found");
    };
    let media_type = mime_guess::from_path(&path)
        .first_raw()
        .unwrap_or("image/jpeg")
        .to_string();
    gated_file(headers, &path, &media_type, GATED_MEDIA_CACHE_CONTROL, &[]).await
}

pub async fn sender_avatar(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    headers: HeaderMap,
    AxumPath((chat_ref, message_id)): AxumPath<(String, i64)>,
) -> ApiResult {
    if !state.cfg.media_path.exists() {
        return Err(missing("Media directory not configured"));
    }
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let sender_id = state
        .db
        .fetch_one(
            "SELECT sender_id FROM messages WHERE chat_id = ? AND account_id = ? AND id = ? LIMIT 1",
            &[
                Bind::I64(chat.chat_id),
                Bind::I64(chat.account_id),
                Bind::I64(message_id),
            ],
        )
        .await
        .map_err(internal_error)?
        .and_then(|row| row.get("sender_id").and_then(Value::as_i64));
    let Some(sender_id) = sender_id.filter(|id| *id > 0) else {
        return Err(missing("File not found"));
    };
    let photo_id = state
        .db
        .fetch_one(
            "SELECT avatar_photo_id FROM chats WHERE account_id = ? AND id = ? LIMIT 1",
            &[Bind::I64(chat.account_id), Bind::I64(sender_id)],
        )
        .await
        .map_err(internal_error)?
        .and_then(|row| row.get("avatar_photo_id").and_then(Value::as_i64));
    if photo_id.is_none() && public::avatar_seen_removed(&state, sender_id, chat.account_id).await {
        return Err(missing("File not found"));
    }
    let Some(relative) = cached_avatar_path(&state, sender_id, "private", photo_id) else {
        return Err(missing("File not found"));
    };
    Ok(serve_avatar_path(&state, &headers, &relative).await)
}

#[derive(Debug, Default, Deserialize)]
pub struct AvatarQuery {
    pub photo_id: Option<i64>,
}

pub async fn chat_avatar(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    headers: HeaderMap,
    AxumPath(chat_ref): AxumPath<String>,
    Query(query): Query<AvatarQuery>,
) -> ApiResult {
    if !state.cfg.media_path.exists() {
        return Err(missing("Media directory not configured"));
    }
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let recorded = state
        .db
        .fetch_one(
            "SELECT avatar_photo_id FROM chats WHERE account_id = ? AND id = ? LIMIT 1",
            &[Bind::I64(chat.account_id), Bind::I64(chat.chat_id)],
        )
        .await
        .map_err(internal_error)?
        .and_then(|row| row.get("avatar_photo_id").and_then(Value::as_i64));
    if let Some(photo_id) = query.photo_id {
        if Some(photo_id) != recorded {
            let history = state
                .db
                .fetch_all(
                    "SELECT photo_id FROM avatar_history WHERE account_id = ? AND chat_id = ?",
                    &[Bind::I64(chat.account_id), Bind::I64(chat.chat_id)],
                )
                .await
                .map_err(internal_error)?;
            let known = history
                .iter()
                .any(|row| row.get("photo_id").and_then(Value::as_i64) == Some(photo_id));
            if !known {
                return Err(missing("File not found"));
            }
        }
        let Some(relative) = exact_avatar_path(
            &state,
            chat.chat_id,
            chat.kind.as_deref().unwrap_or(public::PRIVATE_CHAT_TYPE),
            photo_id,
        ) else {
            return Err(missing("File not found"));
        };
        return Ok(serve_avatar_path(&state, &headers, &relative).await);
    }
    if recorded.is_none()
        && public::avatar_seen_removed(&state, chat.chat_id, chat.account_id).await
    {
        return Err(missing("File not found"));
    }
    let Some(relative) = cached_avatar_path(
        &state,
        chat.chat_id,
        chat.kind.as_deref().unwrap_or(public::PRIVATE_CHAT_TYPE),
        recorded,
    ) else {
        return Err(missing("File not found"));
    };
    Ok(serve_avatar_path(&state, &headers, &relative).await)
}

// ---------------------------------------------------------------------------
// Custom emoji
// ---------------------------------------------------------------------------

fn require_some_chat(user: &UserContext) -> Result<(), Response> {
    if user
        .allowed_chat_refs
        .as_ref()
        .map(|set| set.is_empty())
        .unwrap_or(false)
        || user
            .allowed_accounts
            .as_ref()
            .map(|set| set.is_empty())
            .unwrap_or(false)
    {
        return Err(forbidden("No chat granted"));
    }
    Ok(())
}

fn custom_emoji_id(value: &str) -> Option<i64> {
    if value.is_empty() || value.len() > 19 || !value.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    if value.starts_with('0') {
        return None;
    }
    value.parse::<i64>().ok().filter(|id| *id > 0)
}

fn custom_emoji_file(row: &Value, document_id: i64) -> Option<String> {
    if !public::value_bool(row, "downloaded") {
        return None;
    }
    let name = public::value_str(row, "file_name")?;
    let (stem, extension) = name.rsplit_once('.')?;
    if !matches!(extension, "webp" | "tgs" | "webm") {
        return None;
    }
    if stem.is_empty() || stem.len() > 19 || !stem.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    if stem != document_id.to_string() {
        return None;
    }
    Some(name.to_string())
}

fn custom_emoji_kind(name: &str) -> Option<&'static str> {
    match file_extension(name).as_str() {
        "webp" => Some("image"),
        "webm" => Some("webm"),
        "tgs" => Some("tgs"),
        _ => None,
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct CustomEmojiQuery {
    pub ids: Option<String>,
}

pub async fn custom_emoji_info(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(query): Query<CustomEmojiQuery>,
) -> ApiResult {
    require_some_chat(&user)?;
    let Some(ids_text) = query.ids.as_deref().filter(|value| !value.is_empty()) else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "ids must be 1 to 100 document ids",
        ));
    };
    let parts: Vec<&str> = ids_text.split(',').collect();
    let numbers: Vec<Option<i64>> = parts
        .iter()
        .map(|part| custom_emoji_id(part.trim()))
        .collect();
    if !(1..=100).contains(&parts.len()) || numbers.iter().any(|value| value.is_none()) {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "ids must be 1 to 100 document ids",
        ));
    }
    let numbers: Vec<i64> = numbers.into_iter().flatten().collect();
    let placeholders = vec!["?"; numbers.len()].join(",");
    let sql = format!(
        "SELECT document_id, file_name, mime_type, alt, text_color, downloaded, skip_reason \
         FROM custom_emoji WHERE document_id IN ({placeholders})"
    );
    let binds: Vec<Bind> = numbers.iter().copied().map(Bind::I64).collect();
    let rows = state
        .db
        .fetch_all(&sql, &binds)
        .await
        .map_err(internal_error)?;
    let mut answer = Map::new();
    for row in rows {
        let Some(document_id) = row.get("document_id").and_then(Value::as_i64) else {
            continue;
        };
        let name = custom_emoji_file(&row, document_id);
        let kind = name.as_deref().and_then(custom_emoji_kind);
        answer.insert(
            document_id.to_string(),
            json!({
                "kind": kind,
                "alt": row.get("alt").cloned().unwrap_or(Value::Null),
                "text_color": public::value_bool(&row, "text_color"),
                "ready": kind.is_some(),
            }),
        );
    }
    Ok(Json(Value::Object(answer)).into_response())
}

pub async fn custom_emoji(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    headers: HeaderMap,
    AxumPath(document_id): AxumPath<String>,
) -> ApiResult {
    let root = media_root(&state)?;
    require_some_chat(&user)?;
    let Some(number) = custom_emoji_id(&document_id) else {
        return Err(missing("File not found"));
    };
    let row = state
        .db
        .fetch_one(
            "SELECT document_id, file_name, mime_type, alt, text_color, downloaded, skip_reason \
             FROM custom_emoji WHERE document_id = ? LIMIT 1",
            &[Bind::I64(number)],
        )
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(missing("File not found"));
    };
    let Some(name) = custom_emoji_file(&row, number) else {
        return Err(missing("File not found"));
    };
    let relative = format!("_emoji/{name}");
    let Some(path) = resolve_media_path(&relative, root) else {
        return Err(missing("File not found"));
    };
    let Some(media_type) = inline_media_type(&name) else {
        return Err(missing("File not found"));
    };
    Ok(gated_file(
        &headers,
        &path,
        &media_type,
        CUSTOM_EMOJI_CACHE_CONTROL,
        &[],
    )
    .await)
}

// ---------------------------------------------------------------------------
// Original media bytes and operator open commands
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct DownloadQuery {
    pub download: Option<String>,
}

pub async fn serve_media(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    headers: HeaderMap,
    AxumPath((chat_ref, media_key)): AxumPath<(String, String)>,
    Query(query): Query<DownloadQuery>,
) -> ApiResult {
    let root = media_root(&state)?;
    if user.no_download {
        return Err(forbidden("Downloads disabled for this account"));
    }
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let row = entitled_media_row(&state, &chat, &media_key, true).await?;
    let Some(file_path) = public::value_str(&row, "file_path") else {
        return Err(missing("File not found"));
    };
    let Some(relative) = media_relative_path(file_path, root) else {
        return Err(missing("File not found"));
    };
    let Some(path) = resolve_media_path(&relative, root) else {
        return Err(missing("File not found"));
    };
    let name = path
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_else(|| relative.rsplit('/').next().unwrap_or("file").to_string());
    let inline_type = inline_media_type(&name);
    let download = query
        .download
        .as_deref()
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    let mut extra: Vec<(HeaderName, HeaderValue)> = Vec::new();
    if download || inline_type.is_none() {
        let stored_name = public::value_str(&row, "file_name")
            .filter(|value| !value.is_empty())
            .unwrap_or(&name);
        let display_name = media_display_filename(stored_name);
        extra.push((
            header::CONTENT_DISPOSITION,
            attachment_header(&display_name),
        ));
    }
    let media_type = inline_type.unwrap_or_else(|| "application/octet-stream".to_string());
    Ok(gated_file(
        &headers,
        &path,
        &media_type,
        GATED_MEDIA_CACHE_CONTROL,
        &extra,
    )
    .await)
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn render_media_command(template: &str, path: &Path) -> String {
    let file = shell_quote(&path.to_string_lossy());
    let dir = shell_quote(
        &path
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default(),
    );
    let name = shell_quote(
        &path
            .file_name()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default(),
    );
    let bytes = template.as_bytes();
    let mut out = String::with_capacity(template.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let rest = &template[index + 1..];
            let upper = rest.to_ascii_uppercase();
            for (placeholder, replacement) in
                [("PATH%", &file), ("DIR%", &dir), ("FILENAME%", &name)]
            {
                if upper.starts_with(placeholder) {
                    out.push_str(replacement);
                    index += 1 + placeholder.len();
                    break;
                }
            }
            if index < bytes.len() && bytes[index] == b'%' {
                out.push('%');
                index += 1;
            }
        } else {
            let ch = template[index..].chars().next().unwrap_or('%');
            out.push(ch);
            index += ch.len_utf8();
        }
    }
    out
}

fn media_command_env() -> Vec<(String, String)> {
    std::env::vars()
        .filter(|(key, _)| {
            let upper = key.to_ascii_uppercase();
            ![
                "PASSWORD",
                "SECRET",
                "TOKEN",
                "API_HASH",
                "PRIVATE_KEY",
                "DATABASE_URL",
                "WEBHOOK",
                "TELEGRAM_PHONE",
            ]
            .iter()
            .any(|needle| upper.contains(needle))
        })
        .collect()
}

async fn launch_media_command(
    state: &AppState,
    chat: &ChatContext,
    media_key: &str,
    template: &str,
    inline_only: bool,
) -> ApiResult {
    let root = media_root(state)?;
    let row = entitled_media_row(state, chat, media_key, true).await?;
    let Some(file_path) = public::value_str(&row, "file_path") else {
        return Err(missing("File not found"));
    };
    let Some(relative) = media_relative_path(file_path, root) else {
        return Err(missing("File not found"));
    };
    let Some(path) = resolve_media_path(&relative, root) else {
        return Err(missing("File not found"));
    };
    let name = path
        .file_name()
        .map(|value| value.to_string_lossy().to_string())
        .unwrap_or_default();
    if inline_only {
        match inline_media_type(&name) {
            None => {
                return Err(json_error(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "File type cannot be opened",
                ));
            }
            Some(media_type) if media_type == "application/x-tgsticker" => {
                return Err(json_error(
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "File type cannot be opened",
                ));
            }
            Some(_) => {}
        }
    }
    let command = render_media_command(template, &path);
    let env = media_command_env();
    let mut process = tokio::process::Command::new("sh");
    process
        .arg("-c")
        .arg(command)
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = match process.spawn() {
        Ok(child) => child,
        Err(_) => {
            return Err(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Command failed to start",
            ));
        }
    };
    match tokio::time::timeout(std::time::Duration::from_millis(500), child.wait()).await {
        Ok(Ok(status)) if !status.success() => {
            let code = status.code().unwrap_or(-1);
            Err(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("Command exited with status {code}"),
            ))
        }
        _ => Ok(Json(json!({"ok": true})).into_response()),
    }
}

pub async fn open_media_file(
    State(state): State<AppState>,
    MasterUser(user): MasterUser,
    AxumPath((chat_ref, media_key)): AxumPath<(String, String)>,
) -> ApiResult {
    if state.cfg.media_open_cmd.is_empty() {
        return Err(missing("Not configured"));
    }
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let template = state.cfg.media_open_cmd.clone();
    launch_media_command(&state, &chat, &media_key, &template, true).await
}

pub async fn open_media_folder(
    State(state): State<AppState>,
    MasterUser(user): MasterUser,
    AxumPath((chat_ref, media_key)): AxumPath<(String, String)>,
) -> ApiResult {
    if state.cfg.media_open_path_cmd.is_empty() {
        return Err(missing("Not configured"));
    }
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let template = state.cfg.media_open_path_cmd.clone();
    launch_media_command(&state, &chat, &media_key, &template, false).await
}

// ---------------------------------------------------------------------------
// Transcripts
// ---------------------------------------------------------------------------

fn parse_json_list_value(text: Option<&str>) -> Value {
    match text.and_then(|value| serde_json::from_str::<Value>(value).ok()) {
        Some(Value::Array(items)) => Value::Array(items),
        _ => json!([]),
    }
}

fn real_speaker_label(label: Option<&Value>) -> Option<String> {
    let label = label?.as_str()?;
    let trimmed = label.trim();
    if trimmed.is_empty() || trimmed.contains('?') {
        return None;
    }
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "unknown" | "none" | "null"
    ) {
        return None;
    }
    Some(trimmed.to_string())
}

fn speaker_turns(segments: &Value) -> Value {
    let Some(items) = segments.as_array() else {
        return Value::Null;
    };
    let mut numbers: HashMap<String, i64> = HashMap::new();
    let mut turns: Vec<(i64, String)> = Vec::new();
    let mut leading: Vec<String> = Vec::new();
    for segment in items {
        let Some(text) = segment.get("text").and_then(Value::as_str) else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        let Some(speaker) = real_speaker_label(segment.get("speaker")) else {
            if let Some(last) = turns.last_mut() {
                last.1.push(' ');
                last.1.push_str(text);
            } else {
                leading.push(text.to_string());
            }
            continue;
        };
        let next_number = numbers.len() as i64 + 1;
        let number = *numbers.entry(speaker).or_insert(next_number);
        if let Some(last) = turns.last_mut() {
            if last.0 == number {
                last.1.push(' ');
                last.1.push_str(text);
                continue;
            }
        }
        let mut combined = leading.clone();
        combined.push(text.to_string());
        turns.push((number, combined.join(" ")));
        leading.clear();
    }
    if numbers.len() <= 1 {
        return Value::Null;
    }
    Value::Array(
        turns
            .into_iter()
            .map(|(speaker, text)| json!({"speaker": speaker, "text": text}))
            .collect(),
    )
}

pub(crate) fn transcript_payload_value(row: &Value) -> Value {
    let mut payload = match row {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    for key in ["models", "words", "segments"] {
        if let Some(value) = payload
            .get(key)
            .and_then(Value::as_str)
            .map(ToString::to_string)
        {
            payload.insert(key.to_string(), parse_json_list_value(Some(value.as_str())));
        } else if payload.get(key).map(Value::is_null).unwrap_or(false) {
            payload.insert(key.to_string(), json!([]));
        }
    }
    if let Some(value) = payload.get("diarize") {
        let diarize = match value {
            Value::Bool(value) => *value,
            Value::Number(number) => number.as_i64().unwrap_or(0) != 0,
            _ => false,
        };
        payload.insert("diarize".to_string(), Value::Bool(diarize));
    }
    Value::Object(payload)
}

pub(crate) fn transcript_view_value(row: &Value) -> Value {
    let models = match row.get("models").and_then(Value::as_str) {
        Some(value) => parse_json_list_value(Some(value)),
        None => row
            .get("models")
            .cloned()
            .filter(|value| value.is_array())
            .unwrap_or_else(|| json!([])),
    };
    let segments = match row.get("segments").and_then(Value::as_str) {
        Some(value) => parse_json_list_value(Some(value)),
        None => row
            .get("segments")
            .cloned()
            .filter(|value| value.is_array())
            .unwrap_or_else(|| json!([])),
    };
    let turns = speaker_turns(&segments);
    json!({
        "id": row.get("id").cloned().unwrap_or(Value::Null),
        "status": row.get("status").cloned().unwrap_or(Value::Null),
        "error": row.get("error").cloned().unwrap_or(Value::Null),
        "text": row.get("text").cloned().unwrap_or(Value::Null),
        "language": row.get("language").cloned().unwrap_or(Value::Null),
        "source": row.get("source").cloned().unwrap_or(Value::Null),
        "engine_name": row.get("engine_name").cloned().unwrap_or(Value::Null),
        "engine_version": row.get("engine_version").cloned().unwrap_or(Value::Null),
        "preset": row.get("preset").cloned().unwrap_or(Value::Null),
        "models": models,
        "confidence": row.get("confidence").cloned().unwrap_or(Value::Null),
        "duration_s": row.get("duration_s").cloned().unwrap_or(Value::Null),
        "requested_at": row.get("requested_at").cloned().unwrap_or(Value::Null),
        "completed_at": row.get("completed_at").cloned().unwrap_or(Value::Null),
        "turns": turns,
    })
}

fn transcribable(media_type: Option<&str>, mime_type: Option<&str>) -> bool {
    public::is_transcribable(media_type, mime_type)
}

pub(crate) async fn list_transcripts_for_media_ids(
    state: &AppState,
    media_ids: &[String],
    account_id: i64,
    with_twins: bool,
) -> anyhow::Result<Value> {
    let mut wanted: Vec<String> = media_ids
        .iter()
        .filter(|value| !value.is_empty())
        .cloned()
        .collect();
    wanted.sort();
    wanted.dedup();
    if wanted.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    let placeholders = vec!["?"; wanted.len()].join(",");
    let sql = format!(
        "SELECT * FROM media_transcripts WHERE account_id = ? AND media_id IN ({placeholders}) \
         ORDER BY id DESC"
    );
    let mut binds = vec![Bind::I64(account_id)];
    binds.extend(wanted.iter().cloned().map(Bind::Text));
    let rows = state.db.fetch_all(&sql, &binds).await?;
    let mut by_media: HashMap<String, Vec<Value>> = HashMap::new();
    for row in rows {
        if let Some(media_id) = row.get("media_id").and_then(Value::as_str) {
            by_media
                .entry(media_id.to_string())
                .or_default()
                .push(transcript_payload_value(&row));
        }
    }
    if !with_twins {
        return Ok(Value::Object(
            by_media
                .into_iter()
                .map(|(key, value)| (key, Value::Array(value)))
                .collect(),
        ));
    }
    let missing: Vec<String> = wanted
        .iter()
        .filter(|media_id| !by_media.contains_key(media_id.as_str()))
        .cloned()
        .collect();
    if missing.is_empty() {
        return Ok(Value::Object(
            by_media
                .into_iter()
                .map(|(key, value)| (key, Value::Array(value)))
                .collect(),
        ));
    }
    let missing_placeholders = vec!["?"; missing.len()].join(",");
    let hash_sql = format!(
        "SELECT id, content_hash FROM media WHERE account_id = ? \
         AND id IN ({missing_placeholders}) AND content_hash IS NOT NULL"
    );
    let mut hash_binds = vec![Bind::I64(account_id)];
    hash_binds.extend(missing.iter().cloned().map(Bind::Text));
    let hash_rows = state.db.fetch_all(&hash_sql, &hash_binds).await?;
    let mut media_ids_by_hash: HashMap<String, Vec<String>> = HashMap::new();
    for row in hash_rows {
        if let (Some(media_id), Some(content_hash)) = (
            row.get("id").and_then(Value::as_str),
            row.get("content_hash").and_then(Value::as_str),
        ) {
            media_ids_by_hash
                .entry(content_hash.to_string())
                .or_default()
                .push(media_id.to_string());
        }
    }
    if media_ids_by_hash.is_empty() {
        return Ok(Value::Object(
            by_media
                .into_iter()
                .map(|(key, value)| (key, Value::Array(value)))
                .collect(),
        ));
    }
    let hashes: Vec<String> = media_ids_by_hash.keys().cloned().collect();
    let twins_placeholders = vec!["?"; hashes.len()].join(",");
    let twins_sql = format!(
        "SELECT * FROM media_transcripts WHERE account_id = ? AND status = 'done' \
         AND idempotency_key IN ({twins_placeholders}) ORDER BY id DESC"
    );
    let mut twins_binds = vec![Bind::I64(account_id)];
    twins_binds.extend(hashes.iter().cloned().map(Bind::Text));
    let twin_rows = state.db.fetch_all(&twins_sql, &twins_binds).await?;
    for row in twin_rows {
        let Some(key) = row.get("idempotency_key").and_then(Value::as_str) else {
            continue;
        };
        let payload = transcript_payload_value(&row);
        if let Some(targets) = media_ids_by_hash.get(key) {
            for media_id in targets {
                by_media
                    .entry(media_id.clone())
                    .or_default()
                    .push(payload.clone());
            }
        }
    }
    Ok(Value::Object(
        by_media
            .into_iter()
            .map(|(key, value)| (key, Value::Array(value)))
            .collect(),
    ))
}

async fn newest_transcript(
    state: &AppState,
    media_id: &str,
    account_id: i64,
) -> anyhow::Result<Option<Value>> {
    state
        .db
        .fetch_one(
            "SELECT * FROM media_transcripts WHERE account_id = ? AND media_id = ? \
             ORDER BY id DESC LIMIT 1",
            &[Bind::I64(account_id), Bind::text(media_id)],
        )
        .await
}

async fn transcript_client_key(
    state: &AppState,
    headers: &HeaderMap,
    user: &UserContext,
) -> String {
    if !state.auth_enabled() && state.proxy_header().is_none() {
        return format!("ip:{}", crate::web::state::client_ip(headers));
    }
    if let Some(cookie) = crate::web::state::cookie_value(headers, crate::web::state::AUTH_COOKIE) {
        if let Some(session) = state.resolve_session(&cookie).await {
            if session.username == user.username {
                return format!("session:{cookie}");
            }
        }
    }
    format!("user:{}", user.username)
}

async fn transcript_rate_limit(
    state: &AppState,
    user: &UserContext,
    client: &str,
) -> Option<Response> {
    if user.role == "master" || state.cfg.transcription_ask_rate_limit <= 0 {
        return None;
    }
    let now = crate::util::epoch_now();
    let mut asks = state.transcript_asks.lock().await;
    let entry = asks.entry(client.to_string()).or_default();
    entry.retain(|stamp| now - *stamp < TRANSCRIPT_ASK_WINDOW_SECONDS);
    if entry.len() >= state.cfg.transcription_ask_rate_limit as usize {
        let retry = ((TRANSCRIPT_ASK_WINDOW_SECONDS - (now - entry[0]).max(0.0)) as i64).max(1);
        let minutes = (retry as f64 / 60.0).ceil() as i64;
        let unit = if minutes == 1 { "minute" } else { "minutes" };
        let mut response = json_error(
            StatusCode::TOO_MANY_REQUESTS,
            &format!("Too many transcript requests. Try again in {minutes} {unit}."),
        );
        if let Ok(value) = HeaderValue::from_str(&retry.to_string()) {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        return Some(response);
    }
    entry.push(now);
    None
}

async fn forget_transcript_ask(state: &AppState, client: &str) {
    let mut asks = state.transcript_asks.lock().await;
    if let Some(entry) = asks.get_mut(client) {
        entry.pop();
    }
}

async fn count_waiting_asks(state: &AppState) -> i64 {
    let since =
        crate::util::now_naive() - chrono::Duration::hours(TRANSCRIPT_ASK_WAIT_WINDOW_HOURS);
    state
        .db
        .scalar_i64(
            "SELECT count(*) FROM media_transcripts mt \
             JOIN media md ON md.account_id = mt.account_id AND md.id = mt.media_id \
             WHERE mt.status = 'queued' AND mt.job_id IS NULL AND mt.preset IS NULL \
               AND mt.requested_at >= ? AND md.downloaded = 1",
            &[Bind::Date(since)],
        )
        .await
        .unwrap_or(0)
}

async fn ask_transcript(
    state: &AppState,
    user: &UserContext,
    headers: &HeaderMap,
    media: &Value,
    account_id: i64,
) -> Result<Value, Response> {
    let media_id = public::value_str(media, "id").unwrap_or("").to_string();
    let media_type = public::value_str(media, "type");
    let mime_type = public::value_str(media, "mime_type");
    if !transcribable(media_type, mime_type) {
        return Err(conflict("Only voice, audio and video can be transcribed"));
    }
    if !public::value_bool(media, "downloaded") {
        return Err(conflict("Not downloaded yet"));
    }
    let newest = newest_transcript(state, &media_id, account_id)
        .await
        .map_err(internal_error)?;
    if let Some(newest) = &newest {
        let status = public::value_str(newest, "status").unwrap_or("");
        if TRANSCRIPT_OPEN_STATUSES.contains(&status) {
            return Ok(transcript_payload_value(newest));
        }
    }
    let anonymous = !state.auth_enabled() && state.proxy_header().is_none();
    if anonymous {
        if let Some(newest) = &newest {
            let status = public::value_str(newest, "status").unwrap_or("");
            if matches!(status, "done" | "skipped") {
                return Ok(transcript_payload_value(newest));
            }
        }
    }
    let force = !anonymous;
    let client = transcript_client_key(state, headers, user).await;
    if let Some(response) = transcript_rate_limit(state, user, &client).await {
        return Err(response);
    }
    if user.role != "master"
        && state.cfg.transcription_ask_max_open > 0
        && count_waiting_asks(state).await >= state.cfg.transcription_ask_max_open
    {
        forget_transcript_ask(state, &client).await;
        return Err(json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Many transcripts are waiting to be sent. Try again later.",
        ));
    }
    if newest.is_some() && !force {
        let status = newest
            .as_ref()
            .and_then(|row| row.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if matches!(status, "done" | "skipped") {
            return Err(json_error(StatusCode::SERVICE_UNAVAILABLE, "Try again"));
        }
    }
    let now = crate::util::now_naive();
    let inserted = state
        .db
        .fetch_one(
            "INSERT INTO media_transcripts (account_id, media_id, status, requested_at, created_at) \
             VALUES (?, ?, 'queued', ?, ?) RETURNING id",
            &[
                Bind::I64(account_id),
                Bind::text(media_id.as_str()),
                Bind::Date(now),
                Bind::Date(now),
            ],
        )
        .await;
    if inserted.is_err() {
        // A racing insert may have won the partial unique index.
        if let Some(row) = newest_transcript(state, &media_id, account_id)
            .await
            .map_err(internal_error)?
        {
            return Ok(transcript_payload_value(&row));
        }
        return Err(json_error(StatusCode::SERVICE_UNAVAILABLE, "Try again"));
    }
    let row = newest_transcript(state, &media_id, account_id)
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(json_error(StatusCode::SERVICE_UNAVAILABLE, "Try again"));
    };
    Ok(transcript_payload_value(&row))
}

pub async fn chat_transcripts(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath((chat_ref, media_key)): AxumPath<(String, String)>,
) -> ApiResult {
    if user.no_download {
        return Err(forbidden("Downloads disabled for this account"));
    }
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let media = entitled_media_row(&state, &chat, &media_key, true).await?;
    let media_id = public::value_str(&media, "id").unwrap_or("").to_string();
    let by_media = list_transcripts_for_media_ids(
        &state,
        std::slice::from_ref(&media_id),
        chat.account_id,
        true,
    )
    .await
    .map_err(internal_error)?;
    let rows = by_media
        .get(&media_id)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok(Json(Value::Array(
        rows.iter().map(transcript_view_value).collect(),
    ))
    .into_response())
}

pub async fn ask_chat_transcript(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    headers: HeaderMap,
    AxumPath((chat_ref, media_key)): AxumPath<(String, String)>,
) -> ApiResult {
    if user.no_download {
        return Err(forbidden("Downloads disabled for this account"));
    }
    if !state.cfg.transcription_enabled {
        return Err(conflict("Transcription is off"));
    }
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let media = entitled_media_row(&state, &chat, &media_key, false).await?;
    let row = ask_transcript(&state, &user, &headers, &media, chat.account_id).await?;
    Ok(Json(transcript_view_value(&row)).into_response())
}

pub async fn media_transcripts(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath(media_id): AxumPath<String>,
) -> ApiResult {
    if user.no_download {
        return Err(forbidden("Downloads disabled for this account"));
    }
    let pairs = state
        .db
        .fetch_all(
            "SELECT account_id, chat_id FROM media WHERE id = ? ORDER BY account_id",
            &[Bind::text(media_id.as_str())],
        )
        .await
        .map_err(internal_error)?;
    let scope = user.scope(&state.cfg);
    let mut visible = false;
    let mut rows: Vec<Value> = Vec::new();
    for pair in pairs {
        let Some(account_id) = pair.get("account_id").and_then(Value::as_i64) else {
            continue;
        };
        let Some(chat_id) = pair.get("chat_id").and_then(Value::as_i64) else {
            continue;
        };
        let Some(chat) = state
            .db
            .fetch_one(
                "SELECT id, account_id, ref, type, title FROM chats WHERE account_id = ? AND id = ? LIMIT 1",
                &[Bind::I64(account_id), Bind::I64(chat_id)],
            )
            .await
            .map_err(internal_error)?
        else {
            continue;
        };
        if !scope.allows(&chat)
            || public::value_str(&chat, "ref")
                .map(str::is_empty)
                .unwrap_or(true)
        {
            continue;
        }
        visible = true;
        let transcript_rows = state
            .db
            .fetch_all(
                "SELECT * FROM media_transcripts WHERE account_id = ? AND media_id = ? ORDER BY id DESC",
                &[Bind::I64(account_id), Bind::text(media_id.as_str())],
            )
            .await
            .map_err(internal_error)?;
        rows.extend(transcript_rows.iter().map(transcript_payload_value));
    }
    if !visible {
        return Err(missing("Media not found"));
    }
    rows.sort_by(|a, b| {
        b.get("id")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .cmp(&a.get("id").and_then(Value::as_i64).unwrap_or(0))
    });
    Ok(Json(Value::Array(rows)).into_response())
}

pub async fn ask_media_transcript(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    headers: HeaderMap,
    AxumPath(media_id): AxumPath<String>,
) -> ApiResult {
    if user.no_download {
        return Err(forbidden("Downloads disabled for this account"));
    }
    if !state.cfg.transcription_enabled {
        return Err(conflict("Transcription is off"));
    }
    let pairs = state
        .db
        .fetch_all(
            "SELECT account_id, chat_id FROM media WHERE id = ? ORDER BY account_id",
            &[Bind::text(media_id.as_str())],
        )
        .await
        .map_err(internal_error)?;
    let scope = user.scope(&state.cfg);
    let mut selected_account = None;
    for pair in pairs {
        let Some(account_id) = pair.get("account_id").and_then(Value::as_i64) else {
            continue;
        };
        let Some(chat_id) = pair.get("chat_id").and_then(Value::as_i64) else {
            continue;
        };
        let Some(chat) = state
            .db
            .fetch_one(
                "SELECT id, account_id, ref, type, title FROM chats WHERE account_id = ? AND id = ? LIMIT 1",
                &[Bind::I64(account_id), Bind::I64(chat_id)],
            )
            .await
            .map_err(internal_error)?
        else {
            continue;
        };
        if scope.allows(&chat) && !public::value_str(&chat, "ref").unwrap_or("").is_empty() {
            selected_account = Some(account_id);
            break;
        }
    }
    let Some(account_id) = selected_account else {
        return Err(missing("Media not found"));
    };
    let media = state
        .db
        .fetch_one(
            "SELECT account_id, id, message_id, chat_id, type, file_path, file_name, file_size, \
                    mime_type, width, height, duration, downloaded \
             FROM media WHERE account_id = ? AND id = ? LIMIT 1",
            &[Bind::I64(account_id), Bind::text(media_id.as_str())],
        )
        .await
        .map_err(internal_error)?
        .ok_or_else(|| missing("Media not found"))?;
    let row = ask_transcript(&state, &user, &headers, &media, account_id).await?;
    Ok(Json(transcript_payload_value(&row)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_uses_the_rfc_7233_slash_separator() {
        // A player rejects `bytes 0-651197-651198`: the total must follow a
        // slash, or Chromium reports MEDIA_ELEMENT_ERROR and never plays.
        assert_eq!(
            content_range_header(0, 651_198, 651_198),
            "bytes 0-651197/651198"
        );
        assert_eq!(
            content_range_header(100, 101, 651_198),
            "bytes 100-200/651198"
        );
        assert_eq!(
            content_range_header(651_197, 1, 651_198),
            "bytes 651197-651197/651198"
        );
    }

    #[test]
    fn range_parser_covers_open_suffix_and_closed_forms() {
        assert_eq!(parse_range("bytes=0-", 100), Some((0, 99)));
        assert_eq!(parse_range("bytes=10-19", 100), Some((10, 19)));
        assert_eq!(parse_range("bytes=-20", 100), Some((80, 99)));
        assert_eq!(parse_range("bytes=0-0", 100), Some((0, 0)));
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("bytes=-0", 100), None);
        assert_eq!(parse_range("bytes=0-1,4-5", 100), None);
    }

    #[tokio::test]
    async fn gated_file_206_and_304_carry_valid_headers() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("video.mp4");
        std::fs::write(&path, vec![0xAB; 1000]).expect("write sample");

        let mut range_headers = HeaderMap::new();
        range_headers.insert(header::RANGE, HeaderValue::from_static("bytes=100-199"));
        let response =
            gated_file(&range_headers, &path, "video/mp4", "private, no-cache", &[]).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            response.headers()[header::CONTENT_RANGE].to_str().unwrap(),
            "bytes 100-199/1000"
        );
        assert_eq!(
            response.headers()[header::CONTENT_LENGTH].to_str().unwrap(),
            "100"
        );
        assert_eq!(
            response.headers()[header::ACCEPT_RANGES].to_str().unwrap(),
            "bytes"
        );
        assert_eq!(
            response.headers()[header::CONTENT_TYPE].to_str().unwrap(),
            "video/mp4"
        );

        // An open-ended range is the form Chromium sends for a video.
        let mut open_headers = HeaderMap::new();
        open_headers.insert(header::RANGE, HeaderValue::from_static("bytes=0-"));
        let response =
            gated_file(&open_headers, &path, "video/mp4", "private, no-cache", &[]).await;
        assert_eq!(
            response.headers()[header::CONTENT_RANGE].to_str().unwrap(),
            "bytes 0-999/1000"
        );

        // The full response's ETag must validate to a 304 without a body.
        let full = gated_file(
            &HeaderMap::new(),
            &path,
            "video/mp4",
            "private, no-cache",
            &[],
        )
        .await;
        assert_eq!(full.status(), StatusCode::OK);
        let etag = full.headers()[header::ETAG].to_str().unwrap().to_string();
        let mut conditional = HeaderMap::new();
        conditional.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&etag).expect("etag header"),
        );
        let response = gated_file(&conditional, &path, "video/mp4", "private, no-cache", &[]).await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(response.headers()[header::ETAG].to_str().unwrap(), etag);
        assert!(response.headers().get(header::CONTENT_RANGE).is_none());
    }
}
