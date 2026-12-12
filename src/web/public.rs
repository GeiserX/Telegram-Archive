//! Public viewer API: pages, chat lists, messages, search, stats and export.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeZone, Utc};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::db::{Backend, Bind, Database};
use crate::web::auth::{AuthUser, MasterUser};
use crate::web::media_routes;
use crate::web::state::{AppState, ChatContext, ChatScope, UserContext};

use super::json_error;

pub(crate) const PRIVATE_CHAT_TYPE: &str = "private";
const LISTENER_HEARTBEAT_MAX_AGE_SECONDS: i64 = 180;
const PREVIEW_TEXT_LENGTH: usize = 100;
const THUMBNAIL_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "png", "gif", "webp", "bmp", "tiff", "mp4", "mkv", "avi", "mov", "webm", "m4v",
    "3gp",
];

// The same list as `telegram::media::METADATA_ONLY`: these kinds have a
// viewer chip but no file, so they never hold the cursor or the viewer filter.
const METADATA_ONLY_MEDIA_TYPES: &[&str] = crate::telegram::media::METADATA_ONLY;

/// Set on `/api/chats/{ref}/messages` when `hide_pending_media=1` and the chat
/// still has hidden rows. The viewer shows its notice from this; it carries no
/// number, because the page query never computes one.
const HIDDEN_PENDING_MEDIA_HEADER: &str = "x-viewer-pending-media-hidden";

const SNAPSHOT_RAW_KEYS: &[(&str, &str)] = &[("poll", "poll"), ("preview", "webpage")];
const CHANGE_KIND_ORDER: &[&str] = &["deleted", "edited", "transcript", "reaction"];

type ApiResult = std::result::Result<Response, Response>;

fn internal_error(error: anyhow::Error) -> Response {
    eprintln!("viewer route failed: {error}");
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
}

fn missing(detail: &str) -> Response {
    json_error(StatusCode::NOT_FOUND, detail)
}

fn forbidden(detail: &str) -> Response {
    json_error(StatusCode::FORBIDDEN, detail)
}

// ---------------------------------------------------------------------------
// Small value helpers
// ---------------------------------------------------------------------------

pub(crate) fn value_i64(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
    })
}

pub(crate) fn value_bool(value: &Value, key: &str) -> bool {
    value
        .get(key)
        .map(|v| match v {
            Value::Bool(b) => *b,
            Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
            Value::String(s) => {
                matches!(s.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
            }
            _ => false,
        })
        .unwrap_or(false)
}

pub(crate) fn value_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn bool_query(value: Option<&String>) -> bool {
    value
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn parse_json_value(text: Option<&str>) -> Value {
    text.and_then(|t| serde_json::from_str::<Value>(t).ok())
        .unwrap_or(Value::Null)
}

fn parse_json_object(text: Option<&str>) -> Value {
    let mut value = parse_json_value(text);
    // Archives written through some import paths carry a JSON string that
    // itself holds the JSON document; unwrap that one extra layer.
    if let Value::String(inner) = &value {
        if let Ok(parsed) = serde_json::from_str::<Value>(inner) {
            value = parsed;
        }
    }
    match value {
        Value::Object(map) => Value::Object(map),
        _ => json!({}),
    }
}

fn like_pattern(term: &str) -> String {
    format!("%{}%", crate::util::escape_like(term))
}

fn now_iso() -> String {
    crate::util::format_naive(&crate::util::now_naive())
}

fn account_metadata_key(base: &str, account_id: i64) -> String {
    if account_id == 1 {
        base.to_string()
    } else {
        format!("{base}_account_{account_id}")
    }
}

fn account_chat_stats_key(account_id: i64, chat_id: i64) -> String {
    format!("{account_id}:{chat_id}")
}

fn parse_account_chat_stats_key(key: &str) -> Option<(i64, i64)> {
    let (account, chat) = key.split_once(':')?;
    Some((account.parse().ok()?, chat.parse().ok()?))
}

fn parse_scope_bool(scope: &str) -> Option<&'static str> {
    match scope {
        "chat" => Some("chat"),
        "mine" => Some("mine"),
        "all" => Some("all"),
        _ => None,
    }
}

fn is_metadata_only(media_type: &str) -> bool {
    METADATA_ONLY_MEDIA_TYPES.contains(&media_type)
}

pub(crate) fn is_transcribable(media_type: Option<&str>, mime_type: Option<&str>) -> bool {
    let Some(kind) = media_type else {
        return false;
    };
    if !matches!(
        kind,
        "voice" | "video_note" | "audio" | "video" | "document"
    ) {
        return false;
    }
    if kind == "document" {
        return mime_type
            .map(|m| {
                let lower = m.to_ascii_lowercase();
                lower.starts_with("audio/") || lower.starts_with("video/")
            })
            .unwrap_or(false);
    }
    true
}

fn is_thumbnail_extension(ext: &str) -> bool {
    THUMBNAIL_EXTENSIONS.contains(&ext)
}

// ---------------------------------------------------------------------------
// Media paths and URL keys
// ---------------------------------------------------------------------------

fn is_windows_drive_prefix(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

pub(crate) fn media_relative_path(file_path: &str, media_root: &Path) -> Option<String> {
    if file_path.is_empty() {
        return None;
    }
    let mut path = file_path.replace('\\', "/");
    let root = media_root.to_string_lossy().replace('\\', "/");
    if (path.starts_with('/') || is_windows_drive_prefix(&path)) && !root.is_empty() {
        let prefix = format!("{root}/");
        if let Some(rest) = path.strip_prefix(&prefix) {
            path = rest.to_string();
        } else {
            let root_name = media_root
                .file_name()
                .map(|v| v.to_string_lossy().to_string())
                .unwrap_or_default();
            if root_name.is_empty() {
                return None;
            }
            let anchor = format!("/{root_name}/");
            {
                let cut = path.rfind(&anchor)?;
                path = path[cut + anchor.len()..].to_string()
            }
        }
    }
    if path.is_empty()
        || path.starts_with('/')
        || path.split('/').any(|part| part == "..")
        || is_windows_drive_prefix(&path)
    {
        return None;
    }
    Some(path)
}

pub(crate) fn legacy_folder_alternates(folder: &str) -> Vec<String> {
    let Ok(folder_int) = folder.parse::<i64>() else {
        return Vec::new();
    };
    if folder_int >= 0 {
        if folder_int == 0 {
            return Vec::new();
        }
        return vec![
            format!("-{folder}"),
            format!("-{}", 1_000_000_000_000i64 + folder_int),
        ];
    }
    let raw = -folder_int;
    if raw > 1_000_000_000_000 {
        vec![format!("{}", raw - 1_000_000_000_000)]
    } else {
        vec![format!("{}", raw)]
    }
}

pub(crate) fn resolve_media_path(relative_path: &str, media_root: &Path) -> Option<PathBuf> {
    let canonical_root = std::fs::canonicalize(media_root).ok()?;
    let candidate = media_root.join(relative_path);
    let resolved = match std::fs::canonicalize(&candidate) {
        Ok(path) => path,
        Err(_) => {
            let mut parts = relative_path.splitn(2, '/');
            let folder = parts.next().unwrap_or("");
            let rest = parts.next();
            let mut found = None;
            if let Some(rest) = rest {
                for alt in legacy_folder_alternates(folder) {
                    if let Ok(path) = std::fs::canonicalize(media_root.join(&alt).join(rest)) {
                        found = Some(path);
                        break;
                    }
                }
            }
            found?
        }
    };
    if !resolved.starts_with(&canonical_root) || !resolved.is_file() {
        return None;
    }
    Some(resolved)
}

pub(crate) fn media_display_filename(stored_name: &str) -> String {
    fn digits_then_underscore(text: &str) -> Option<usize> {
        let mut seen = false;
        for (index, ch) in text.char_indices() {
            if ch.is_ascii_digit() {
                seen = true;
            } else if ch == '_' && seen {
                return Some(index + 1);
            } else {
                return None;
            }
        }
        None
    }

    let mut rest = stored_name;
    if let Some(after_import) = stored_name.strip_prefix("import_") {
        let without_sign = after_import.strip_prefix('-').unwrap_or(after_import);
        if let Some(first) = digits_then_underscore(without_sign) {
            let after_first = &without_sign[first..];
            if let Some(second) = digits_then_underscore(after_first) {
                rest = &after_first[second..];
            }
        }
    }
    if let Some(pos) = digits_then_underscore(rest) {
        return rest[pos..].to_string();
    }
    stored_name.to_string()
}

pub(crate) fn is_map_preview_name(file_name: Option<&str>) -> bool {
    let Some(name) = file_name else {
        return false;
    };
    let Some(rest) = name.strip_prefix("map_") else {
        return false;
    };
    let Some(stem) = rest
        .strip_suffix(".jpg")
        .or_else(|| rest.strip_suffix(".png"))
    else {
        return false;
    };
    stem.len() == 16 && stem.chars().all(|ch| ch.is_ascii_hexdigit())
}

pub(crate) fn parse_media_key(media_key: &str) -> Option<(i64, String)> {
    let (message_part, type_part) = media_key.split_once('_')?;
    if type_part.is_empty() {
        return None;
    }
    let message_id = message_part.parse::<i64>().ok()?;
    Some((message_id, type_part.to_string()))
}

pub(crate) fn media_version_number(type_part: &str) -> Option<i64> {
    let digits = type_part.strip_prefix('v')?;
    if digits.is_empty() || digits.len() > 9 || digits.starts_with('0') {
        return None;
    }
    if !digits.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let number = digits.parse::<i64>().ok()?;
    if number >= 1 { Some(number) } else { None }
}

pub(crate) fn url_media_key(message_id: Option<i64>, media_type: Option<&str>) -> Option<String> {
    let message_id = message_id?;
    let media_type = media_type.filter(|t| !t.is_empty())?;
    Some(format!("{message_id}_{media_type}"))
}

pub(crate) fn encode_media_key(media_key: &str) -> String {
    urlencoding::encode(media_key).into_owned()
}

pub(crate) fn current_media_url(
    chat_ref: &str,
    media_key: &str,
    storage_id: Option<&str>,
    prefix: &str,
) -> String {
    let url = format!("{prefix}{chat_ref}/{}", encode_media_key(media_key));
    let Some(storage_id) = storage_id else {
        return url;
    };
    match storage_id.rfind("_v") {
        Some(index) => {
            let suffix = &storage_id[index + 2..];
            if !suffix.is_empty() && suffix.chars().all(|ch| ch.is_ascii_digit()) {
                format!("{url}?v={suffix}")
            } else {
                url
            }
        }
        None => url,
    }
}

// ---------------------------------------------------------------------------
// Chat entitlement / scope helpers
// ---------------------------------------------------------------------------

pub(crate) fn fold_predicate(scope: &ChatScope, alias: &str) -> (String, Vec<Bind>) {
    let (inner, binds) = scope.sql_predicates("lower_copy");
    (
        format!(
            "({alias}.type = 'private' OR NOT EXISTS (SELECT 1 FROM chats lower_copy \
             WHERE lower_copy.id = {alias}.id AND lower_copy.account_id < {alias}.account_id \
             AND lower_copy.type <> 'private'{inner}))"
        ),
        binds,
    )
}

pub(crate) async fn visible_chat_pairs(
    state: &AppState,
    user: &UserContext,
) -> anyhow::Result<Option<HashSet<(i64, i64)>>> {
    let scope = user.scope(&state.cfg);
    if scope.ids.is_none() && scope.accounts.is_none() && scope.refs.is_none() {
        return Ok(None);
    }
    let (predicates, binds) = scope.sql_predicates("c");
    let sql = format!("SELECT c.account_id, c.id FROM chats c WHERE 1=1{predicates}");
    let rows = state.db.fetch_all(&sql, &binds).await?;
    let pairs = rows
        .iter()
        .filter_map(|row| {
            Some((
                row.get("account_id").and_then(Value::as_i64)?,
                row.get("id").and_then(Value::as_i64)?,
            ))
        })
        .collect();
    Ok(Some(pairs))
}

pub(crate) async fn visible_account_ids_by_refs(
    state: &AppState,
    refs: &HashSet<String>,
) -> anyhow::Result<HashSet<i64>> {
    if refs.is_empty() {
        return Ok(HashSet::new());
    }
    let placeholders = vec!["?"; refs.len()].join(",");
    let sql = format!("SELECT DISTINCT c.account_id FROM chats c WHERE c.ref IN ({placeholders})");
    let binds: Vec<Bind> = refs.iter().cloned().map(Bind::Text).collect();
    let rows = state.db.fetch_all(&sql, &binds).await?;
    Ok(rows
        .iter()
        .filter_map(|row| row.get("account_id").and_then(Value::as_i64))
        .collect())
}

async fn sender_accounts_visible_to(
    state: &AppState,
    user: &UserContext,
) -> anyhow::Result<Option<HashSet<i64>>> {
    if let Some(accounts) = &user.allowed_accounts {
        return Ok(Some(accounts.clone()));
    }
    if let Some(refs) = &user.allowed_chat_refs {
        return Ok(Some(visible_account_ids_by_refs(state, refs).await?));
    }
    Ok(None)
}

pub(crate) async fn mask_unentitled_sender_accounts(
    state: &AppState,
    user: &UserContext,
    rows: &mut [Value],
) {
    if rows.is_empty() {
        return;
    }
    let Ok(visible) = sender_accounts_visible_to(state, user).await else {
        return;
    };
    let Some(visible) = visible else {
        return;
    };
    for row in rows {
        let sender_account = row.get("sender_account_id").and_then(Value::as_i64);
        if !sender_account
            .map(|id| visible.contains(&id))
            .unwrap_or(false)
        {
            if let Some(object) = row.as_object_mut() {
                object.insert("sender_account_id".to_string(), Value::Null);
            }
        }
    }
}

pub(crate) async fn account_owner_ids(state: &AppState) -> anyhow::Result<HashMap<i64, i64>> {
    let rows = state
        .db
        .fetch_all(
            "SELECT id, telegram_user_id FROM accounts WHERE telegram_user_id IS NOT NULL",
            &[],
        )
        .await?;
    let mut owners = HashMap::new();
    for row in rows {
        if let (Some(account), Some(owner)) = (
            row.get("id").and_then(Value::as_i64),
            row.get("telegram_user_id").and_then(Value::as_i64),
        ) {
            owners.insert(owner, account);
        }
    }
    Ok(owners)
}

// ---------------------------------------------------------------------------
// Avatar helpers
// ---------------------------------------------------------------------------

fn avatar_folder(chat_type: &str) -> &'static str {
    if chat_type == PRIVATE_CHAT_TYPE {
        "users"
    } else {
        "chats"
    }
}

fn avatar_dir(state: &AppState, chat_type: &str) -> PathBuf {
    state
        .cfg
        .media_path
        .join("avatars")
        .join(avatar_folder(chat_type))
}

fn avatar_candidates(dir: &Path) -> HashMap<i64, Vec<String>> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return HashMap::new();
    };
    let mut listing: HashMap<i64, Vec<String>> = HashMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.ends_with(".jpg") {
            continue;
        }
        let stem = &name[..name.len() - 4];
        let id_part = stem.split('_').next().unwrap_or("");
        if let Ok(chat_id) = id_part.parse::<i64>() {
            listing.entry(chat_id).or_default().push(name);
        }
    }
    listing
}

fn newest_avatar_file(dir: &Path, names: &[String]) -> Option<String> {
    let mut newest: Option<(String, std::time::SystemTime)> = None;
    for name in names {
        let Ok(metadata) = std::fs::metadata(dir.join(name)) else {
            continue;
        };
        let modified = metadata
            .modified()
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if newest
            .as_ref()
            .map(|(_, stamp)| modified > *stamp)
            .unwrap_or(true)
        {
            newest = Some((name.clone(), modified));
        }
    }
    newest.map(|(name, _)| name)
}

fn cached_avatar_path_from(
    dir: &Path,
    folder: &str,
    listing: &HashMap<i64, Vec<String>>,
    chat_id: i64,
    photo_id: Option<i64>,
) -> Option<String> {
    let candidates = listing.get(&chat_id);
    if let (Some(photo_id), Some(candidates)) = (photo_id, candidates) {
        let wanted = format!("{chat_id}_{photo_id}.jpg");
        if candidates.iter().any(|name| name == &wanted) && dir.join(&wanted).is_file() {
            return Some(format!("avatars/{folder}/{wanted}"));
        }
    }
    let name = newest_avatar_file(dir, candidates.map(Vec::as_slice).unwrap_or(&[]))?;
    Some(format!("avatars/{folder}/{name}"))
}

pub(crate) fn cached_avatar_path(
    state: &AppState,
    chat_id: i64,
    chat_type: &str,
    photo_id: Option<i64>,
) -> Option<String> {
    let folder = avatar_folder(chat_type);
    let dir = avatar_dir(state, chat_type);
    let listing = avatar_candidates(&dir);
    cached_avatar_path_from(&dir, folder, &listing, chat_id, photo_id)
}

/// Request-scoped memo of avatar directory listings and resolved paths.
///
/// A page of search results normally shares one or two chats, so listing the
/// same `media/avatars/{users,chats}` directory and stat-ing the same avatar
/// files once per row repeated the same filesystem work up to `limit` times.
/// The cache lives for one response only: no cross-request state can go stale.
#[derive(Default)]
struct AvatarPathCache {
    listings: HashMap<PathBuf, HashMap<i64, Vec<String>>>,
    resolved: HashMap<(i64, &'static str, Option<i64>), Option<String>>,
}

impl AvatarPathCache {
    fn cached_path(
        &mut self,
        state: &AppState,
        chat_id: i64,
        chat_type: &str,
        photo_id: Option<i64>,
    ) -> Option<String> {
        let folder = avatar_folder(chat_type);
        if let Some(path) = self.resolved.get(&(chat_id, folder, photo_id)) {
            return path.clone();
        }
        let dir = avatar_dir(state, chat_type);
        let path = {
            let listing = self
                .listings
                .entry(dir.clone())
                .or_insert_with(|| avatar_candidates(&dir));
            cached_avatar_path_from(&dir, folder, listing, chat_id, photo_id)
        };
        self.resolved
            .insert((chat_id, folder, photo_id), path.clone());
        path
    }
}

fn chat_avatar_url_cached(
    state: &AppState,
    cache: &mut AvatarPathCache,
    chat_id: Option<i64>,
    chat_type: Option<&str>,
    reference: Option<&str>,
    photo_id: Option<i64>,
    seen_removed: bool,
) -> Option<String> {
    if seen_removed {
        return None;
    }
    let chat_id = chat_id?;
    let reference = reference.filter(|r| !r.is_empty())?;
    cache.cached_path(
        state,
        chat_id,
        chat_type.unwrap_or(PRIVATE_CHAT_TYPE),
        photo_id,
    )?;
    Some(format!("/media/avatar/{reference}"))
}

pub(crate) fn exact_avatar_path(
    state: &AppState,
    chat_id: i64,
    chat_type: &str,
    photo_id: i64,
) -> Option<String> {
    let folder = avatar_folder(chat_type);
    let dir = avatar_dir(state, chat_type);
    let wanted = format!("{chat_id}_{photo_id}.jpg");
    let listing = avatar_candidates(&dir);
    let candidates = listing.get(&chat_id)?;
    if candidates.iter().any(|name| name == &wanted) && dir.join(&wanted).is_file() {
        Some(format!("avatars/{folder}/{wanted}"))
    } else {
        None
    }
}

pub(crate) async fn avatar_seen_removed(state: &AppState, chat_id: i64, account_id: i64) -> bool {
    let Ok(row) = state
        .db
        .fetch_one(
            "SELECT photo_id FROM avatar_history WHERE account_id = ? AND chat_id = ? \
             ORDER BY seen_at DESC, id DESC LIMIT 1",
            &[Bind::I64(account_id), Bind::I64(chat_id)],
        )
        .await
    else {
        return false;
    };
    row.map(|row| row.get("photo_id").map(Value::is_null).unwrap_or(false))
        .unwrap_or(false)
}

/// Batch form of [`avatar_seen_removed`] for a page of search results.
///
/// One query answers every distinct `(account_id, chat_id)` pair; a page of
/// results usually shares one chat, so this replaces up to `limit` primary
/// key lookups with one statement. A pair with no history row is absent from
/// the map, which the caller treats as "not removed" exactly like the single
/// query does.
async fn avatar_seen_removed_pairs(
    state: &AppState,
    pairs: &[(i64, i64)],
) -> HashMap<(i64, i64), bool> {
    let mut seen = HashMap::new();
    if pairs.is_empty() {
        return seen;
    }
    let values =
        vec!["SELECT CAST(? AS BIGINT), CAST(? AS BIGINT)"; pairs.len()].join(" UNION ALL ");
    let sql = format!(
        "WITH want(account_id, chat_id) AS ({values}) \
         SELECT account_id, chat_id, photo_id FROM ( \
           SELECT a.account_id, a.chat_id, a.photo_id, \
                  ROW_NUMBER() OVER (PARTITION BY a.account_id, a.chat_id \
                                     ORDER BY a.seen_at DESC, a.id DESC) AS rn \
           FROM want w JOIN avatar_history a \
             ON a.account_id = w.account_id AND a.chat_id = w.chat_id \
         ) AS latest WHERE rn = 1"
    );
    let mut binds = Vec::with_capacity(pairs.len() * 2);
    for (account_id, chat_id) in pairs {
        binds.push(Bind::I64(*account_id));
        binds.push(Bind::I64(*chat_id));
    }
    let Ok(rows) = state.db.fetch_all(&sql, &binds).await else {
        return seen;
    };
    for row in rows {
        let Some(account_id) = value_i64(&row, "account_id") else {
            continue;
        };
        let Some(chat_id) = value_i64(&row, "chat_id") else {
            continue;
        };
        seen.insert(
            (account_id, chat_id),
            row.get("photo_id").map(Value::is_null).unwrap_or(false),
        );
    }
    seen
}

pub(crate) fn chat_avatar_url(
    state: &AppState,
    chat_id: Option<i64>,
    chat_type: Option<&str>,
    reference: Option<&str>,
    photo_id: Option<i64>,
    seen_removed: bool,
) -> Option<String> {
    let mut cache = AvatarPathCache::default();
    chat_avatar_url_cached(
        state,
        &mut cache,
        chat_id,
        chat_type,
        reference,
        photo_id,
        seen_removed,
    )
}

// ---------------------------------------------------------------------------
// Message media URLs
// ---------------------------------------------------------------------------

pub(crate) fn string_document_ids(entities: &mut Value) {
    let Value::Array(items) = entities else {
        return;
    };
    for item in items.iter_mut() {
        let Some(object) = item.as_object_mut() else {
            continue;
        };
        let numeric = object
            .get("document_id")
            .map(|value| value.as_i64().is_some() && !value.is_boolean())
            .unwrap_or(false);
        if numeric {
            if let Some(value) = object.get("document_id").and_then(Value::as_i64) {
                object.insert("document_id".to_string(), Value::String(value.to_string()));
            }
        }
    }
}

pub(crate) fn with_string_document_ids(raw_data: &mut Value) {
    let Some(object) = raw_data.as_object_mut() else {
        return;
    };
    if let Some(entities) = object.get_mut("entities") {
        string_document_ids(entities);
    }
}

pub(crate) fn without_contact_vcard(raw_data: &mut Value) {
    let Some(object) = raw_data.as_object_mut() else {
        return;
    };
    let Some(contact) = object.get_mut("contact").and_then(Value::as_object_mut) else {
        return;
    };
    contact.remove("vcard");
}

pub(crate) fn attach_media_url(
    media: &mut Value,
    message_id: Option<i64>,
    chat_ref: &str,
    media_root: &Path,
) {
    let media_key = url_media_key(message_id, value_str(media, "type"));
    let storage_id = value_str(media, "id").map(ToString::to_string);
    if let Some(object) = media.as_object_mut() {
        object.insert(
            "id".to_string(),
            media_key.clone().map(Value::String).unwrap_or(Value::Null),
        );
    }
    let media_type = value_str(media, "type").unwrap_or("");
    let file_name = value_str(media, "file_name");
    let relative =
        value_str(media, "file_path").and_then(|path| media_relative_path(path, media_root));
    let url = match &media_key {
        Some(key)
            if (!is_metadata_only(media_type) || is_map_preview_name(file_name))
                && relative.is_some() =>
        {
            Some(current_media_url(
                chat_ref,
                key,
                storage_id.as_deref(),
                "/media/",
            ))
        }
        _ => None,
    };
    if let Some(object) = media.as_object_mut() {
        object.insert(
            "url".to_string(),
            url.map(Value::String).unwrap_or(Value::Null),
        );
    }
}

pub(crate) fn strip_original_media_paths(messages: &mut [Value]) {
    for message in messages {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        if let Some(raw_data) = object.get_mut("raw_data") {
            without_contact_vcard(raw_data);
        }
        if let Some(media) = object.get_mut("media").and_then(Value::as_object_mut) {
            media.insert("file_path".to_string(), Value::Null);
            media.insert("url".to_string(), Value::Null);
            media.insert("downloaded".to_string(), Value::Bool(false));
            media.insert("no_download".to_string(), Value::Bool(true));
            media.remove("transcript");
            media.remove("transcripts");
        }
        if let Some(items) = object.get_mut("media_items").and_then(Value::as_array_mut) {
            for item in items {
                if let Some(media) = item.as_object_mut() {
                    media.insert("file_path".to_string(), Value::Null);
                    media.insert("url".to_string(), Value::Null);
                    media.insert("downloaded".to_string(), Value::Bool(false));
                    media.insert("no_download".to_string(), Value::Bool(true));
                    media.remove("transcript");
                    media.remove("transcripts");
                }
            }
        }
    }
}

pub(crate) async fn attach_message_payload_urls(
    state: &AppState,
    chat: &ChatContext,
    messages: &mut [Value],
) {
    for message in messages {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        if let Some(raw_data) = object.get_mut("raw_data") {
            with_string_document_ids(raw_data);
        }
        let sender_id = object.get("sender_id").and_then(Value::as_i64);
        let message_id = object.get("id").and_then(Value::as_i64);
        let sender_avatar_url = match (sender_id, message_id) {
            (Some(sender_id), Some(message_id)) if sender_id > 0 => {
                cached_avatar_path(state, sender_id, PRIVATE_CHAT_TYPE, None)
                    .map(|_| format!("/media/avatar/{}/{message_id}", chat.reference))
            }
            _ => None,
        };
        object.insert(
            "sender_avatar_url".to_string(),
            sender_avatar_url.map(Value::String).unwrap_or(Value::Null),
        );
        if let Some(media) = object.get_mut("media") {
            if media.is_object() {
                attach_media_url(media, message_id, &chat.reference, &state.cfg.media_path);
            }
        }
    }
}

pub(crate) async fn attach_message_transcripts(
    state: &AppState,
    chat: &ChatContext,
    messages: &mut [Value],
) {
    let mut media_dicts: Vec<(usize, String)> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if let Some(media) = message.get("media") {
            if let Some(id) = media.get("id").and_then(Value::as_str) {
                media_dicts.push((index, id.to_string()));
            }
        }
    }
    if media_dicts.is_empty() {
        return;
    }
    let ids: Vec<String> = media_dicts.iter().map(|(_, id)| id.clone()).collect();
    let by_media = match media_routes::list_transcripts_for_media_ids(
        state,
        &ids,
        chat.account_id,
        true,
    )
    .await
    {
        Ok(value) => value,
        Err(_) => return,
    };
    for (index, media_id) in media_dicts {
        let Some(media) = messages[index]
            .get_mut("media")
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        let rows = by_media
            .get(&media_id)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let media_type = media.get("type").and_then(Value::as_str).unwrap_or("");
        let mime_type = media.get("mime_type").and_then(Value::as_str);
        if !rows.is_empty() || is_transcribable(Some(media_type), mime_type) {
            let views: Vec<Value> = rows
                .iter()
                .map(media_routes::transcript_view_value)
                .collect();
            let done = views
                .iter()
                .find(|view| view.get("status").and_then(Value::as_str) == Some("done"))
                .cloned()
                .unwrap_or(Value::Null);
            media.insert("transcripts".to_string(), Value::Array(views));
            media.insert("transcript".to_string(), done);
        }
    }
}

// ---------------------------------------------------------------------------
// Message page shaping
// ---------------------------------------------------------------------------

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json(map.get(*key).unwrap_or(&Value::Null)));
            }
            out.push('}');
            out
        }
        Value::Array(items) => {
            let mut out = String::from("[");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item));
            }
            out.push(']');
            out
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn row_to_message_base(row: &Value) -> Map<String, Value> {
    let sender_name = value_str(row, "sender_name")
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let mut map = Map::new();
    map.insert("id".into(), json!(value_i64(row, "id")));
    map.insert("chat_id".into(), json!(value_i64(row, "chat_id")));
    map.insert("sender_id".into(), json!(value_i64(row, "sender_id")));
    map.insert(
        "sender_name".into(),
        sender_name
            .map(|v| Value::String(v.to_string()))
            .unwrap_or(Value::Null),
    );
    map.insert(
        "date".into(),
        row.get("date").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "text".into(),
        row.get("text").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "reply_to_msg_id".into(),
        json!(value_i64(row, "reply_to_msg_id")),
    );
    map.insert(
        "reply_to_top_id".into(),
        json!(value_i64(row, "reply_to_top_id")),
    );
    map.insert(
        "reply_to_text".into(),
        row.get("reply_to_text").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "forward_from_id".into(),
        json!(value_i64(row, "forward_from_id")),
    );
    map.insert(
        "edit_date".into(),
        row.get("edit_date").cloned().unwrap_or(Value::Null),
    );
    map.insert("edit_hide".into(), json!(value_i64(row, "edit_hide")));
    map.insert(
        "raw_data".into(),
        parse_json_value(value_str(row, "raw_data")),
    );
    map.insert(
        "created_at".into(),
        row.get("created_at").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "is_outgoing".into(),
        json!(value_i64(row, "is_outgoing").unwrap_or(0)),
    );
    map.insert(
        "is_pinned".into(),
        json!(value_i64(row, "is_pinned").unwrap_or(0)),
    );
    map.insert(
        "is_deleted".into(),
        json!(value_i64(row, "is_deleted").unwrap_or(0)),
    );
    map.insert(
        "deleted_at".into(),
        row.get("deleted_at").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "first_name".into(),
        row.get("first_name").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "last_name".into(),
        row.get("last_name").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "username".into(),
        row.get("username").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "sender_account_deleted_at".into(),
        row.get("sender_account_deleted_at")
            .cloned()
            .unwrap_or(Value::Null),
    );
    map.insert("media".into(), Value::Null);
    map.insert("snapshots".into(), json!({}));
    map.insert("version_count".into(), json!(0));
    map.insert("reactions".into(), json!([]));
    map.insert("reaction_history".into(), json!([]));
    map.insert("reaction_history_omitted".into(), json!(0));
    map.insert("removed_reactions".into(), json!([]));
    map.insert("sender_account_id".into(), Value::Null);
    map.insert("sender_avatar_url".into(), Value::Null);
    map
}

fn fts_match_query(search: &str) -> Option<String> {
    use std::sync::OnceLock;
    static WORDS: OnceLock<regex::Regex> = OnceLock::new();
    let words = WORDS.get_or_init(|| regex::Regex::new(r"[^\W_]+").expect("word regex"));
    let tokens: Vec<String> = words
        .find_iter(search)
        .map(|word| format!("\"{}\"*", word.as_str()))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" "))
    }
}

fn pg_tsquery_expression() -> &'static str {
    "(SELECT to_tsquery('simple', string_agg(quote_literal(lexeme) || ':*', ' & ')) \
     FROM unnest(to_tsvector('simple', ?)))"
}

fn message_search_clause(
    search: &str,
    with_transcripts: bool,
    backend: Backend,
) -> (String, Vec<Bind>) {
    let word_query = fts_match_query(search);
    if let Some(word_query) = word_query {
        let message_predicate = match backend {
            Backend::Sqlite => {
                "m.rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?)".to_string()
            }
            Backend::Postgres => format!("m.text_search @@ {}", pg_tsquery_expression()),
        };
        let transcript_predicate = match backend {
            Backend::Sqlite => {
                "mt.id IN (SELECT rowid FROM media_transcripts_fts WHERE media_transcripts_fts MATCH ?)"
                    .to_string()
            }
            Backend::Postgres => format!("mt.text_search @@ {}", pg_tsquery_expression()),
        };
        let bind = if backend == Backend::Sqlite {
            Bind::text(word_query)
        } else {
            Bind::text(search)
        };
        if with_transcripts {
            return (
                format!(
                    "({message_predicate} OR EXISTS (\
                       SELECT 1 FROM media_transcripts mt \
                       JOIN (SELECT account_id, id AS media_id, chat_id, message_id FROM media \
                             UNION ALL SELECT account_id, media_id, chat_id, message_id FROM media_versions) mo \
                         ON mo.account_id = mt.account_id AND mo.media_id = mt.media_id \
                       WHERE mt.account_id = m.account_id AND mo.chat_id = m.chat_id \
                         AND mo.message_id = m.id \
                         AND {transcript_predicate}\
                     ))"
                ),
                vec![bind.clone(), bind],
            );
        }
        return (message_predicate, vec![bind]);
    }
    // Punctuation-only input: Python falls back to the substring scan too.
    let pattern = like_pattern(search);
    if with_transcripts {
        (
            "(LOWER(COALESCE(m.text, '')) LIKE LOWER(?) ESCAPE '\\' OR EXISTS (\
               SELECT 1 FROM media_transcripts mt \
               JOIN (SELECT account_id, id AS media_id, chat_id, message_id FROM media \
                     UNION ALL SELECT account_id, media_id, chat_id, message_id FROM media_versions) mo \
                 ON mo.account_id = mt.account_id AND mo.media_id = mt.media_id \
               WHERE mt.account_id = m.account_id AND mo.chat_id = m.chat_id \
                 AND mo.message_id = m.id \
                 AND LOWER(COALESCE(mt.text, '')) LIKE LOWER(?) ESCAPE '\\'\
             ))"
                .to_string(),
            vec![Bind::text(&pattern), Bind::text(&pattern)],
        )
    } else {
        (
            "LOWER(COALESCE(m.text, '')) LIKE LOWER(?) ESCAPE '\\'".to_string(),
            vec![Bind::text(&pattern)],
        )
    }
}

/// The message-text side of a global search, as an indexed key predicate.
///
/// This is the key-set form of `message_search_clause`: the transcript side is
/// a separate SELECT that is UNIONed with this one, never an `OR`/`EXISTS`
/// folded into the message predicate (`_global_search_side_keys` in Python).
/// A wordless search is rejected by the route before either side runs (Python
/// `search_has_words`); the LIKE branch remains only as a defensive fallback.
fn global_message_side_predicate(search: &str, backend: Backend) -> (String, Vec<Bind>) {
    if let Some(word_query) = fts_match_query(search) {
        let predicate = match backend {
            Backend::Sqlite => {
                "m.rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?)".to_string()
            }
            Backend::Postgres => format!("m.text_search @@ {}", pg_tsquery_expression()),
        };
        let bind = if backend == Backend::Sqlite {
            Bind::text(word_query)
        } else {
            Bind::text(search)
        };
        return (predicate, vec![bind]);
    }
    (
        "LOWER(COALESCE(m.text, '')) LIKE LOWER(?) ESCAPE '\\'".to_string(),
        vec![Bind::text(like_pattern(search))],
    )
}

/// The transcript side of a global search, as an indexed predicate on
/// `media_transcripts` (`mt`). The caller joins it through media/media_versions
/// to the message key, matching Python's `_transcript_hit_messages`.
fn global_transcript_side_predicate(search: &str, backend: Backend) -> (String, Vec<Bind>) {
    if let Some(word_query) = fts_match_query(search) {
        let predicate = match backend {
            Backend::Sqlite => {
                "mt.id IN (SELECT rowid FROM media_transcripts_fts WHERE media_transcripts_fts MATCH ?)"
                    .to_string()
            }
            Backend::Postgres => format!("mt.text_search @@ {}", pg_tsquery_expression()),
        };
        let bind = if backend == Backend::Sqlite {
            Bind::text(word_query)
        } else {
            Bind::text(search)
        };
        return (predicate, vec![bind]);
    }
    (
        "LOWER(COALESCE(mt.text, '')) LIKE LOWER(?) ESCAPE '\\'".to_string(),
        vec![Bind::text(like_pattern(search))],
    )
}

/// One materialised row that answers "can this archive fold anything?" inside
/// the same statement as the hit set.
///
/// The fold predicate's `NOT EXISTS` has a per-hit cost. When no chat has a
/// lower-account non-private copy, the predicate is true for every chat and
/// can be skipped without changing the hit set. The old route probed that fact
/// with a separate `SELECT` before it could build the hit SQL; the probe is
/// now an uncorrelated `CROSS JOIN` row, so SQLite evaluates it once per side
/// statement and the count/page still start immediately. The materialised
/// one-row subquery also keeps the query plan identical whether or not the
/// archive can fold: an archive that can fold pays the real per-hit predicate,
/// one that cannot pays only the cheap `any_fold = 0` short-circuit.
const GLOBAL_SEARCH_FOLDABLE: &str = " CROSS JOIN (SELECT CASE WHEN EXISTS (\
       SELECT 1 FROM chats fold_probe WHERE EXISTS (\
         SELECT 1 FROM chats lower_copy WHERE lower_copy.id = fold_probe.id \
           AND lower_copy.account_id < fold_probe.account_id AND lower_copy.type <> 'private'\
       )\
     ) THEN 1 ELSE 0 END AS any_fold) AS foldable";

/// Scope + folding predicate shared by both key sides of a global search.
///
/// `fold_predicate` already carries the scope re-applied to the lower account
/// copy; the leading `1=1` form keeps its ` AND ...` fragments composable.
fn global_search_scope_where(scope: &ChatScope) -> (String, Vec<Bind>) {
    let (predicates, mut binds) = scope.sql_predicates("c");
    let mut where_sql = String::from("1=1");
    if !predicates.is_empty() {
        where_sql.push_str(&predicates);
    }
    let (fold, mut fold_binds) = fold_predicate(scope, "c");
    where_sql.push_str(&format!(" AND (foldable.any_fold = 0 OR {fold})"));
    binds.append(&mut fold_binds);
    (where_sql, binds)
}

/// One SELECT per hit side, selecting only the message key and date.
///
/// Stage A of the two-stage search: `(account_id, chat_id, id, date)` from the
/// message-text index UNION the same key reached through transcript hits. The
/// caller sorts these keys and cuts the page before joining display columns.
fn global_search_side_sqls(
    search: &str,
    scope: &ChatScope,
    with_transcripts: bool,
    backend: Backend,
) -> Vec<(String, Vec<Bind>)> {
    let (where_sql, where_binds) = global_search_scope_where(scope);
    // SQLite's planner otherwise starts from `idx_messages_topic` when the
    // scope adds a `c.id IN (...)` predicate and tests the FTS subquery for
    // every message in the visible chats: 78 ms for a 0-hit search on the
    // 115k production copy. `CROSS JOIN` pins the virtual table as the outer
    // loop (the same shape the in-chat search uses), so an empty hit set never
    // touches `messages`. The transcript side gets the same treatment.
    // Unrestricted search keeps the original plan, which is already optimal
    // for a dense archive-wide hit set and does not scan a chat index first.
    let restricted = scope.ids.is_some() || scope.accounts.is_some() || scope.refs.is_some();
    if backend == Backend::Sqlite && restricted {
        if let Some(word_query) = fts_match_query(search) {
            let fts_bind = Bind::text(word_query);
            let mut message_binds = vec![fts_bind.clone()];
            message_binds.extend(where_binds.clone());
            let mut sides = vec![(
                format!(
                    "SELECT m.account_id AS account_id, m.chat_id AS chat_id, m.id AS id, \
                            m.date AS date, 0 AS via_transcript \
                     FROM (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?) AS f \
                     CROSS JOIN messages m \
                     JOIN chats c ON c.account_id = m.account_id AND c.id = m.chat_id\
                     {GLOBAL_SEARCH_FOLDABLE} \
                     WHERE m.rowid = f.rowid AND {where_sql}"
                ),
                message_binds,
            )];
            if with_transcripts {
                let mut transcript_binds = vec![fts_bind];
                transcript_binds.extend(where_binds);
                sides.push((
                    format!(
                        "SELECT m.account_id, m.chat_id, m.id, m.date, 1 AS via_transcript \
                         FROM (SELECT rowid FROM media_transcripts_fts \
                               WHERE media_transcripts_fts MATCH ?) AS f \
                         CROSS JOIN media_transcripts mt \
                         JOIN (SELECT account_id, id AS media_id, chat_id, message_id FROM media \
                               UNION ALL \
                               SELECT account_id, media_id, chat_id, message_id FROM media_versions) mo \
                           ON mo.account_id = mt.account_id AND mo.media_id = mt.media_id \
                         JOIN messages m ON m.account_id = mo.account_id AND m.chat_id = mo.chat_id \
                           AND m.id = mo.message_id \
                         JOIN chats c ON c.account_id = m.account_id AND c.id = m.chat_id\
                         {GLOBAL_SEARCH_FOLDABLE} \
                         WHERE mt.id = f.rowid AND {where_sql}"
                    ),
                    transcript_binds,
                ));
            }
            return sides;
        }
    }
    // PostgreSQL (and the defensive wordless LIKE fallback): the planner has
    // the statistics to choose the bounded plan itself, so keep the original
    // indexed predicate and bind order.
    let (message_predicate, message_bind) = global_message_side_predicate(search, backend);
    let mut message_binds = where_binds.clone();
    message_binds.extend(message_bind);
    let mut sides = vec![(
        format!(
            "SELECT m.account_id AS account_id, m.chat_id AS chat_id, m.id AS id, m.date AS date, \
             0 AS via_transcript \
             FROM messages m \
             JOIN chats c ON c.account_id = m.account_id AND c.id = m.chat_id{GLOBAL_SEARCH_FOLDABLE} \
             WHERE {where_sql} AND {message_predicate}"
        ),
        message_binds,
    )];
    if with_transcripts {
        let (transcript_predicate, transcript_bind) =
            global_transcript_side_predicate(search, backend);
        let mut transcript_binds = where_binds;
        transcript_binds.extend(transcript_bind);
        sides.push((
            format!(
                "SELECT m.account_id, m.chat_id, m.id, m.date, 1 AS via_transcript \
                 FROM media_transcripts mt \
                 JOIN (SELECT account_id, id AS media_id, chat_id, message_id FROM media \
                       UNION ALL \
                       SELECT account_id, media_id, chat_id, message_id FROM media_versions) mo \
                   ON mo.account_id = mt.account_id AND mo.media_id = mt.media_id \
                 JOIN messages m ON m.account_id = mo.account_id AND m.chat_id = mo.chat_id \
                   AND m.id = mo.message_id \
                 JOIN chats c ON c.account_id = m.account_id AND c.id = m.chat_id{GLOBAL_SEARCH_FOLDABLE} \
                 WHERE {where_sql} AND {transcript_predicate}"
            ),
            transcript_binds,
        ));
    }
    sides
}

fn flatten_side_sqls(sides: Vec<(String, Vec<Bind>)>) -> (Vec<String>, Vec<Bind>) {
    let mut sqls = Vec::with_capacity(sides.len());
    let mut binds = Vec::new();
    for (sql, mut side_binds) in sides {
        sqls.push(sql);
        binds.append(&mut side_binds);
    }
    (sqls, binds)
}

fn global_search_page_sql(side_sqls: &[String]) -> String {
    format!(
        "SELECT account_id, chat_id, id, date, MIN(via_transcript) AS via_transcript \
         FROM ({}) AS hits \
         GROUP BY account_id, chat_id, id, date \
         ORDER BY date DESC, account_id DESC, chat_id DESC, id DESC LIMIT ? OFFSET ?",
        side_sqls.join(" UNION ALL ")
    )
}

/// Python `GLOBAL_SEARCH_DENSE_HITS`: the hit count is capped at 10,000.
const GLOBAL_SEARCH_HIT_CAP: i64 = 10_000;

/// The total query: every side stops at the cap, the distinct key union stops
/// at the cap again, then `count(*)` reads it (adapter.py `_global_search_hit_count`).
fn global_search_count_sql(side_sqls: &[String]) -> String {
    let capped_sides: Vec<String> = side_sqls
        .iter()
        .map(|side_sql| {
            format!(
                "SELECT account_id, chat_id, id FROM ({side_sql} LIMIT {GLOBAL_SEARCH_HIT_CAP}) AS side_cap"
            )
        })
        .collect();
    if capped_sides.len() == 1 {
        format!(
            "SELECT count(*) AS total FROM ({}) AS capped",
            capped_sides[0]
        )
    } else {
        format!(
            "SELECT count(*) AS total FROM (SELECT account_id, chat_id, id FROM ({}) AS keys \
             LIMIT {GLOBAL_SEARCH_HIT_CAP}) AS capped",
            capped_sides.join(" UNION ")
        )
    }
}

fn message_id_clause(ids: &[i64]) -> String {
    vec!["?"; ids.len()].join(",")
}

async fn attach_page_media(
    state: &AppState,
    chat: &ChatContext,
    messages: &mut [Value],
) -> anyhow::Result<()> {
    let ids: Vec<i64> = messages
        .iter()
        .filter_map(|message| message.get("id").and_then(Value::as_i64))
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let placeholders = message_id_clause(&ids);
    let sql = format!(
        "SELECT account_id, id, message_id, chat_id, type, file_path, file_name, file_size, \
                mime_type, width, height, duration, skip_reason, downloaded \
         FROM media WHERE account_id = ? AND chat_id = ? AND message_id IN ({placeholders}) \
         ORDER BY message_id, downloaded DESC, id"
    );
    let mut binds = vec![Bind::I64(chat.account_id), Bind::I64(chat.chat_id)];
    binds.extend(ids.iter().copied().map(Bind::I64));
    let rows = state.db.fetch_all(&sql, &binds).await?;
    let mut by_message: HashMap<i64, Value> = HashMap::new();
    for row in rows {
        let Some(message_id) = value_i64(&row, "message_id") else {
            continue;
        };
        if by_message.contains_key(&message_id) {
            continue;
        }
        by_message.insert(
            message_id,
            json!({
                "id": row.get("id").cloned().unwrap_or(Value::Null),
                "type": row.get("type").cloned().unwrap_or(Value::Null),
                "file_path": row.get("file_path").cloned().unwrap_or(Value::Null),
                "file_name": row.get("file_name").cloned().unwrap_or(Value::Null),
                "file_size": row.get("file_size").cloned().unwrap_or(Value::Null),
                "mime_type": row.get("mime_type").cloned().unwrap_or(Value::Null),
                "width": row.get("width").cloned().unwrap_or(Value::Null),
                "height": row.get("height").cloned().unwrap_or(Value::Null),
                "duration": row.get("duration").cloned().unwrap_or(Value::Null),
                "skip_reason": row.get("skip_reason").cloned().unwrap_or(Value::Null),
                "downloaded": value_bool(&row, "downloaded"),
            }),
        );
    }
    for message in messages {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        let message_id = object.get("id").and_then(Value::as_i64);
        let media = message_id
            .and_then(|id| by_message.remove(&id))
            .unwrap_or(Value::Null);
        object.insert("media".to_string(), media);
    }
    Ok(())
}

async fn attach_version_counts(
    state: &AppState,
    chat: &ChatContext,
    messages: &mut [Value],
) -> anyhow::Result<()> {
    let ids: Vec<i64> = messages
        .iter()
        .filter_map(|message| message.get("id").and_then(Value::as_i64))
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let placeholders = message_id_clause(&ids);
    let sql = format!(
        "SELECT message_id, count(*) AS version_count FROM message_versions \
         WHERE account_id = ? AND chat_id = ? AND message_id IN ({placeholders}) \
         GROUP BY message_id"
    );
    let mut binds = vec![Bind::I64(chat.account_id), Bind::I64(chat.chat_id)];
    binds.extend(ids.iter().copied().map(Bind::I64));
    let rows = state.db.fetch_all(&sql, &binds).await?;
    let counts: HashMap<i64, i64> = rows
        .iter()
        .filter_map(|row| {
            Some((
                value_i64(row, "message_id")?,
                value_i64(row, "version_count").unwrap_or(0),
            ))
        })
        .collect();
    for message in messages {
        if let Some(object) = message.as_object_mut() {
            let count = object
                .get("id")
                .and_then(Value::as_i64)
                .and_then(|id| counts.get(&id).copied())
                .unwrap_or(0);
            object.insert("version_count".to_string(), json!(count));
        }
    }
    Ok(())
}

async fn attach_page_snapshots(
    state: &AppState,
    chat: &ChatContext,
    messages: &mut [Value],
) -> anyhow::Result<()> {
    let ids: Vec<i64> = messages
        .iter()
        .filter_map(|message| message.get("id").and_then(Value::as_i64))
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let placeholders = message_id_clause(&ids);
    let sql = format!(
        "SELECT s.message_id, s.kind, s.payload, s.observed_at, s.source, \
                (SELECT count(*) FROM message_snapshots s2 \
                  WHERE s2.account_id = s.account_id AND s2.message_id = s.message_id \
                    AND s2.kind = s.kind) AS row_count \
         FROM message_snapshots s \
         WHERE s.account_id = ? AND s.chat_id = ? AND s.message_id IN ({placeholders}) \
           AND s.id = (SELECT MAX(s3.id) FROM message_snapshots s3 \
                        WHERE s3.account_id = s.account_id AND s3.message_id = s.message_id \
                          AND s3.kind = s.kind)"
    );
    let mut binds = vec![Bind::I64(chat.account_id), Bind::I64(chat.chat_id)];
    binds.extend(ids.iter().copied().map(Bind::I64));
    let rows = state.db.fetch_all(&sql, &binds).await?;
    let mut by_message: HashMap<i64, Map<String, Value>> = HashMap::new();
    for row in rows {
        let (Some(message_id), Some(kind)) =
            (value_i64(&row, "message_id"), value_str(&row, "kind"))
        else {
            continue;
        };
        let payload = parse_json_value(value_str(&row, "payload"));
        if !payload.is_object() {
            continue;
        }
        let snapshot = json!({
            "payload": payload,
            "observed_at": row.get("observed_at").cloned().unwrap_or(Value::Null),
            "source": row.get("source").cloned().unwrap_or(Value::Null),
            "count": value_i64(&row, "row_count").unwrap_or(0),
        });
        by_message
            .entry(message_id)
            .or_default()
            .insert(kind.to_string(), snapshot);
    }
    for message in messages {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        let message_id = object.get("id").and_then(Value::as_i64);
        let raw_data = object.get("raw_data").cloned().unwrap_or_else(|| json!({}));
        let Some(observed) = message_id.and_then(|id| by_message.remove(&id)) else {
            continue;
        };
        let mut shaped = Map::new();
        for (kind, snapshot) in observed {
            let first = SNAPSHOT_RAW_KEYS
                .iter()
                .find(|(name, _)| name == &kind)
                .and_then(|(_, raw_key)| raw_data.get(raw_key));
            let differs = first
                .map(|first| {
                    canonical_json(first)
                        != canonical_json(snapshot.get("payload").unwrap_or(&Value::Null))
                })
                .unwrap_or(true);
            let mut snapshot = snapshot;
            if let Some(object) = snapshot.as_object_mut() {
                object.insert("differs_from_first".to_string(), Value::Bool(differs));
            }
            shaped.insert(kind, snapshot);
        }
        object.insert("snapshots".to_string(), Value::Object(shaped));
    }
    Ok(())
}

fn reaction_live_entries(rows: &[Value]) -> HashMap<i64, Vec<Value>> {
    let mut grouped: HashMap<i64, Vec<(String, i64, Vec<i64>)>> = HashMap::new();
    for row in rows {
        let Some(message_id) = value_i64(row, "message_id") else {
            continue;
        };
        let Some(emoji) = value_str(row, "emoji") else {
            continue;
        };
        let count = value_i64(row, "count").unwrap_or(1);
        let user_id = value_i64(row, "user_id");
        let entries = grouped.entry(message_id).or_default();
        if let Some(entry) = entries.iter_mut().find(|(name, _, _)| name == emoji) {
            entry.1 += count;
            if let Some(user_id) = user_id {
                entry.2.push(user_id);
            }
        } else {
            entries.push((emoji.to_string(), count, user_id.into_iter().collect()));
        }
    }
    grouped
        .into_iter()
        .map(|(message_id, entries)| {
            let value = entries
                .into_iter()
                .map(|(emoji, count, user_ids)| {
                    json!({"emoji": emoji, "count": count, "user_ids": user_ids})
                })
                .collect();
            (message_id, value)
        })
        .collect()
}

fn removed_reaction_entries(
    history: &[Value],
    tombstones: &HashMap<String, Value>,
    live: &HashSet<String>,
) -> Vec<Value> {
    let mut by_emoji: HashMap<String, Vec<&Value>> = HashMap::new();
    for state in history {
        if let Some(emoji) = value_str(state, "emoji") {
            by_emoji.entry(emoji.to_string()).or_default().push(state);
        }
    }
    let mut entries: Vec<(String, Value)> = Vec::new();
    for (emoji, states) in &by_emoji {
        let mut drop_index = None;
        for (index, state) in states.iter().enumerate() {
            let previous = value_i64(state, "previous_count");
            let count = value_i64(state, "count").unwrap_or(0);
            if let Some(previous) = previous {
                if count < previous {
                    drop_index = Some(index);
                }
            }
        }
        let Some(drop_index) = drop_index else {
            continue;
        };
        let drop = states[drop_index];
        let count = value_i64(drop, "count").unwrap_or(0);
        let back_at = if count == 0 {
            states
                .iter()
                .skip(drop_index + 1)
                .find(|state| value_i64(state, "count").unwrap_or(0) > 0)
                .and_then(|state| state.get("observed_at").cloned())
        } else {
            None
        };
        let previous = value_i64(drop, "previous_count").unwrap_or(0);
        entries.push((
            value_str(drop, "observed_at").unwrap_or("").to_string(),
            json!({
                "emoji": emoji,
                "count": previous - count,
                "count_before": previous,
                "removed_at": drop.get("observed_at").cloned().unwrap_or(Value::Null),
                "back_at": back_at.unwrap_or(Value::Null),
            }),
        ));
    }
    for (emoji, removed) in tombstones {
        if by_emoji.contains_key(emoji) || live.contains(emoji) {
            continue;
        }
        entries.push((
            value_str(removed, "removed_at").unwrap_or("").to_string(),
            json!({
                "emoji": emoji,
                "count": value_i64(removed, "count").unwrap_or(1),
                "count_before": value_i64(removed, "count").unwrap_or(1),
                "removed_at": removed.get("removed_at").cloned().unwrap_or(Value::Null),
                "back_at": Value::Null,
            }),
        ));
    }
    entries.sort_by(|a, b| b.0.cmp(&a.0));
    entries.into_iter().map(|(_, value)| value).collect()
}

async fn attach_page_reactions(
    state: &AppState,
    chat: &ChatContext,
    messages: &mut [Value],
) -> anyhow::Result<()> {
    let ids: Vec<i64> = messages
        .iter()
        .filter_map(|message| message.get("id").and_then(Value::as_i64))
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let placeholders = message_id_clause(&ids);
    let mut live_binds = vec![Bind::I64(chat.account_id), Bind::I64(chat.chat_id)];
    live_binds.extend(ids.iter().copied().map(Bind::I64));
    let live_sql = format!(
        "SELECT message_id, emoji, user_id, count FROM reactions \
         WHERE account_id = ? AND chat_id = ? AND message_id IN ({placeholders}) \
           AND removed_at IS NULL ORDER BY message_id, emoji, id"
    );
    let live_rows = state.db.fetch_all(&live_sql, &live_binds).await?;
    let live_by_message = reaction_live_entries(&live_rows);

    let mut tombstone_binds = vec![Bind::I64(chat.account_id), Bind::I64(chat.chat_id)];
    tombstone_binds.extend(ids.iter().copied().map(Bind::I64));
    let tombstone_sql = format!(
        "SELECT message_id, emoji, count, removed_at FROM reactions \
         WHERE account_id = ? AND chat_id = ? AND message_id IN ({placeholders}) \
           AND removed_at IS NOT NULL ORDER BY id"
    );
    let tombstone_rows = state.db.fetch_all(&tombstone_sql, &tombstone_binds).await?;
    let mut tombstones_by_message: HashMap<i64, HashMap<String, Value>> = HashMap::new();
    for row in tombstone_rows {
        let (Some(message_id), Some(emoji)) =
            (value_i64(&row, "message_id"), value_str(&row, "emoji"))
        else {
            continue;
        };
        let entry = tombstones_by_message
            .entry(message_id)
            .or_default()
            .entry(emoji.to_string())
            .or_insert_with(|| {
                json!({
                    "emoji": emoji,
                    "count": 0,
                    "removed_at": Value::Null,
                })
            });
        let count = value_i64(&row, "count").unwrap_or(1);
        let old_count = entry.get("count").and_then(Value::as_i64).unwrap_or(0);
        if let Some(object) = entry.as_object_mut() {
            object.insert("count".to_string(), json!(old_count + count));
            let new_removed = row.get("removed_at").cloned().unwrap_or(Value::Null);
            let old_removed = object.get("removed_at").cloned().unwrap_or(Value::Null);
            if value_str(&new_removed, "").is_none() {
                if let (Some(new_text), Some(old_text)) =
                    (new_removed.as_str(), old_removed.as_str())
                {
                    if new_text > old_text {
                        object.insert("removed_at".to_string(), new_removed);
                    }
                } else if old_removed.is_null() {
                    object.insert("removed_at".to_string(), new_removed);
                }
            }
        }
    }

    let mut history_binds = vec![Bind::I64(chat.account_id), Bind::I64(chat.chat_id)];
    history_binds.extend(ids.iter().copied().map(Bind::I64));
    let history_sql = format!(
        "SELECT message_id, emoji, count, previous_count, observed_at, source \
         FROM reaction_history WHERE account_id = ? AND chat_id = ? AND message_id IN ({placeholders}) \
         ORDER BY message_id, observed_at, id"
    );
    let history_rows = state.db.fetch_all(&history_sql, &history_binds).await?;
    let mut history_by_message: HashMap<i64, Vec<Value>> = HashMap::new();
    for row in history_rows {
        let Some(message_id) = value_i64(&row, "message_id") else {
            continue;
        };
        history_by_message
            .entry(message_id)
            .or_default()
            .push(json!({
                "emoji": row.get("emoji").cloned().unwrap_or(Value::Null),
                "count": row.get("count").cloned().unwrap_or(Value::Null),
                "previous_count": row.get("previous_count").cloned().unwrap_or(Value::Null),
                "observed_at": row.get("observed_at").cloned().unwrap_or(Value::Null),
                "source": row.get("source").cloned().unwrap_or(Value::Null),
            }));
    }

    for message in messages {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        let Some(message_id) = object.get("id").and_then(Value::as_i64) else {
            continue;
        };
        let live = live_by_message
            .get(&message_id)
            .cloned()
            .unwrap_or_default();
        let live_emojis: HashSet<String> = live
            .iter()
            .filter_map(|entry| value_str(entry, "emoji").map(ToString::to_string))
            .collect();
        let full_history = history_by_message.remove(&message_id).unwrap_or_default();
        let total = full_history.len();
        let history: Vec<Value> = if total > 20 {
            full_history[total - 20..].to_vec()
        } else {
            full_history
        };
        let tombstones = tombstones_by_message
            .remove(&message_id)
            .unwrap_or_default();
        let removed = removed_reaction_entries(&history, &tombstones, &live_emojis);
        object.insert("reactions".to_string(), Value::Array(live));
        object.insert(
            "reaction_history_omitted".to_string(),
            json!(total.saturating_sub(history.len())),
        );
        object.insert("reaction_history".to_string(), Value::Array(history));
        object.insert("removed_reactions".to_string(), Value::Array(removed));
    }
    Ok(())
}

async fn attach_reply_metadata(
    state: &AppState,
    chat: &ChatContext,
    messages: &mut [Value],
) -> anyhow::Result<()> {
    let reply_ids: Vec<i64> = messages
        .iter()
        .filter_map(|message| {
            message
                .get("reply_to_msg_id")
                .and_then(Value::as_i64)
                .filter(|id| *id != 0)
        })
        .collect();
    if reply_ids.is_empty() {
        return Ok(());
    }
    let placeholders = message_id_clause(&reply_ids);
    let sql = format!(
        "SELECT m.id, m.text, m.sender_name, m.raw_data, u.first_name, u.last_name, u.username, \
                (SELECT md.type FROM media md WHERE md.account_id = m.account_id \
                  AND md.chat_id = m.chat_id AND md.message_id = m.id ORDER BY md.id LIMIT 1) AS media_type \
         FROM messages m LEFT JOIN users u ON u.id = m.sender_id \
         WHERE m.account_id = ? AND m.chat_id = ? AND m.id IN ({placeholders})"
    );
    let mut binds = vec![Bind::I64(chat.account_id), Bind::I64(chat.chat_id)];
    binds.extend(reply_ids.iter().copied().map(Bind::I64));
    let rows = state.db.fetch_all(&sql, &binds).await?;
    let mut replies: HashMap<
        i64,
        (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ),
    > = HashMap::new();
    for row in rows {
        let Some(id) = value_i64(&row, "id") else {
            continue;
        };
        let raw = parse_json_object(value_str(&row, "raw_data"));
        let mut payload_kind = None;
        let mut venue_title = None;
        for kind in ["geo_live", "venue", "geo", "contact"] {
            if let Some(payload) = raw.get(kind).and_then(Value::as_object) {
                payload_kind = Some(kind.to_string());
                if kind == "venue" {
                    venue_title = payload
                        .get("title")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                }
                break;
            }
        }
        let sender_name = resolve_sender_display_name(
            value_str(&row, "sender_name"),
            value_str(&row, "first_name"),
            value_str(&row, "last_name"),
            value_str(&row, "username"),
        );
        replies.insert(
            id,
            (
                sender_name,
                Some(value_str(&row, "media_type").unwrap_or("").to_string())
                    .filter(|value| !value.is_empty())
                    .or(payload_kind),
                venue_title,
                value_str(&row, "text").map(ToString::to_string),
            ),
        );
    }
    for message in messages {
        let Some(object) = message.as_object_mut() else {
            continue;
        };
        let Some(reply_id) = object.get("reply_to_msg_id").and_then(Value::as_i64) else {
            continue;
        };
        let reply = replies.get(&reply_id);
        object.insert(
            "reply_to_sender_name".to_string(),
            reply
                .and_then(|(name, _, _, _)| name.clone())
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        object.insert(
            "reply_to_media_type".to_string(),
            reply
                .and_then(|(_, media_type, _, _)| media_type.clone())
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        if let Some(title) = reply.and_then(|(_, _, title, _)| title.clone()) {
            object.insert("reply_to_media_title".to_string(), Value::String(title));
        }
        let needs_backfill = object
            .get("reply_to_text")
            .map(Value::is_null)
            .unwrap_or(true);
        if needs_backfill {
            if let Some(text) = reply.and_then(|(_, _, _, text)| text.clone()) {
                if !text.is_empty() {
                    object.insert(
                        "reply_to_text".to_string(),
                        Value::String(crate::util::truncate_chars(&text, 100)),
                    );
                }
            }
        }
    }
    Ok(())
}

fn resolve_sender_display_name(
    sender_name: Option<&str>,
    first_name: Option<&str>,
    last_name: Option<&str>,
    username: Option<&str>,
) -> Option<String> {
    if let Some(value) = sender_name {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let full_name = format!("{} {}", first_name.unwrap_or(""), last_name.unwrap_or(""));
    let trimmed = full_name.trim();
    if !trimmed.is_empty() {
        return Some(trimmed.to_string());
    }
    if let Some(value) = username {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    None
}

/// The SQL half of `telegram::media::media_row_blocks_cursor`, with `md` as
/// the media alias: an actionable pending download blocks its message. A
/// terminal row (downloaded, `skip_reason` set, metadata-only kind, or the
/// lifetime attempt cap reached) does not. Every dynamic value is a `?` bind.
fn actionable_pending_media_predicate(max_attempts: i64) -> (String, Vec<Bind>) {
    let mut sql = String::from(
        "md.downloaded = 0 AND md.skip_reason IS NULL AND COALESCE(md.download_attempts, 0) < ? \
         AND COALESCE(md.type, '') NOT IN (",
    );
    let mut binds = vec![Bind::I64(max_attempts)];
    for (index, kind) in METADATA_ONLY_MEDIA_TYPES.iter().enumerate() {
        if index > 0 {
            sql.push_str(", ");
        }
        sql.push('?');
        binds.push(Bind::text(*kind));
    }
    sql.push(')');
    (sql, binds)
}

/// Hide a message when any of its media rows is still an actionable pending
/// download. A message with no media, only completed media, only terminal
/// skips, or only metadata-only rows stays visible.
fn pending_media_message_filter(max_attempts: i64) -> (String, Vec<Bind>) {
    let (predicate, binds) = actionable_pending_media_predicate(max_attempts);
    (
        format!(
            "NOT EXISTS (SELECT 1 FROM media md \
             WHERE md.account_id = m.account_id AND md.chat_id = m.chat_id \
               AND md.message_id = m.id AND {predicate})"
        ),
        binds,
    )
}

fn append_pending_media_filter(
    clauses: &mut Vec<String>,
    binds: &mut Vec<Bind>,
    hide_pending_media: bool,
    max_attempts: i64,
) {
    if !hide_pending_media {
        return;
    }
    let (clause, mut extra) = pending_media_message_filter(max_attempts);
    clauses.push(clause);
    binds.append(&mut extra);
}

/// A service message is one whose `raw_data` carries a non-null `action_type`
/// (`chat_joined_by_request`, `chat_add_user`, ...). The viewer's existing
/// `serviceActionType` reads the same field. A missing `raw_data`, an object
/// without the key, and `{}` all stay visible.
///
/// `raw_data` is TEXT in both backends; the expression is per-row JSON but the
/// page cursor still starts from the chat/date index, so only the rows the
/// LIMIT reaches are evaluated. No user input is part of this SQL.
fn service_message_filter_clause(backend: Backend) -> String {
    match backend {
        Backend::Sqlite => "json_extract(m.raw_data, '$.action_type') IS NULL".to_string(),
        Backend::Postgres => "(m.raw_data::jsonb ->> 'action_type') IS NULL".to_string(),
    }
}

fn append_service_message_filter(clauses: &mut Vec<String>, hide_service: bool, backend: Backend) {
    if hide_service {
        clauses.push(service_message_filter_clause(backend));
    }
}

fn message_page_filters(
    chat: &ChatContext,
    topic_id: Option<i64>,
    deleted_only: bool,
    edited_only: bool,
    hide_pending_media: bool,
    hide_service: bool,
    max_attempts: i64,
    backend: Backend,
) -> (Vec<String>, Vec<Bind>) {
    let mut clauses = vec!["m.chat_id = ?".to_string(), "m.account_id = ?".to_string()];
    let mut binds = vec![Bind::I64(chat.chat_id), Bind::I64(chat.account_id)];
    if let Some(topic_id) = topic_id {
        clauses.push("COALESCE(m.reply_to_top_id, 1) = ?".to_string());
        binds.push(Bind::I64(topic_id));
    }
    if deleted_only {
        clauses.push("m.is_deleted = 1".to_string());
    }
    if edited_only {
        clauses.push(
            "((m.edit_date IS NOT NULL AND COALESCE(m.edit_hide, 0) = 0) OR EXISTS (\
               SELECT 1 FROM message_versions v WHERE v.account_id = m.account_id \
                 AND v.chat_id = m.chat_id AND v.message_id = m.id))"
                .to_string(),
        );
    }
    append_pending_media_filter(&mut clauses, &mut binds, hide_pending_media, max_attempts);
    append_service_message_filter(&mut clauses, hide_service, backend);
    (clauses, binds)
}

/// Cursor clauses, order and tail shared by the two search stages and the
/// ordinary message page. `reverse` is true only for `after_id`, where the
/// query runs ascending and the page is reversed before it is shaped.
struct PageCursor {
    clauses: Vec<String>,
    binds: Vec<Bind>,
    order: &'static str,
    key_order: &'static str,
    tail: String,
    reverse: bool,
}

fn message_page_cursor(
    limit: i64,
    offset: i64,
    before_date: Option<NaiveDateTime>,
    before_id: Option<i64>,
    after_id: Option<i64>,
) -> PageCursor {
    let mut cursor = PageCursor {
        clauses: Vec::new(),
        binds: Vec::new(),
        order: "m.date DESC, m.id DESC",
        key_order: "date DESC, account_id DESC, chat_id DESC, id DESC",
        tail: format!(" LIMIT {limit} OFFSET {offset}"),
        reverse: false,
    };
    if let Some(after_id) = after_id {
        cursor.clauses.push("m.id > ?".to_string());
        cursor.binds.push(Bind::I64(after_id));
        cursor.order = "m.id ASC";
        cursor.key_order = "id ASC";
        cursor.tail = format!(" LIMIT {limit}");
        cursor.reverse = true;
    } else if let Some(before_date) = before_date {
        if let Some(before_id) = before_id {
            cursor
                .clauses
                .push("(m.date < ? OR (m.date = ? AND m.id < ?))".to_string());
            cursor.binds.push(Bind::Date(before_date));
            cursor.binds.push(Bind::Date(before_date));
            cursor.binds.push(Bind::I64(before_id));
        } else {
            cursor.clauses.push("m.date < ?".to_string());
            cursor.binds.push(Bind::Date(before_date));
        }
        cursor.key_order = "date DESC, id DESC";
        cursor.tail = format!(" LIMIT {limit}");
    } else if let Some(before_id) = before_id {
        cursor.clauses.push("m.id < ?".to_string());
        cursor.binds.push(Bind::I64(before_id));
        cursor.order = "m.id DESC";
        cursor.key_order = "id DESC";
        cursor.tail = format!(" LIMIT {limit}");
    }
    cursor
}

/// The two key-only search sides used inside one chat. The message-text side
/// and the transcript side are separate SELECTs unioned by the caller, so an
/// empty FTS hit set never forces SQLite to scan every message in the chat
/// just to evaluate a correlated `EXISTS`.
fn chat_search_side_sqls(
    search: &str,
    filter_sql: &str,
    filter_binds: &[Bind],
    with_transcripts: bool,
    backend: Backend,
) -> Vec<(String, Vec<Bind>)> {
    let (message_predicate, message_bind) = global_message_side_predicate(search, backend);
    let mut sides = Vec::with_capacity(if with_transcripts { 2 } else { 1 });
    match backend {
        Backend::Sqlite => {
            // `CROSS JOIN` is SQLite's documented way to pin the virtual-table
            // FTS probe as the outer loop. Without it the planner starts from
            // `idx_messages_topic` and tests every message in the chat: 22 ms
            // for a 0-hit query on the 115k production copy, 0.1 ms pinned.
            sides.push((
                format!(
                    "SELECT m.account_id AS account_id, m.chat_id AS chat_id, m.id AS id, \
                            m.date AS date, 0 AS via_transcript \
                     FROM (SELECT rowid FROM messages_fts WHERE messages_fts MATCH ?) AS f \
                     CROSS JOIN messages m \
                     WHERE m.rowid = f.rowid AND {filter_sql}"
                ),
                {
                    let mut binds = message_bind;
                    binds.extend(filter_binds.iter().cloned());
                    binds
                },
            ));
        }
        Backend::Postgres => {
            sides.push((
                format!(
                    "SELECT m.account_id AS account_id, m.chat_id AS chat_id, m.id AS id, \
                            m.date AS date, 0 AS via_transcript \
                     FROM messages m WHERE {filter_sql} AND {message_predicate}"
                ),
                {
                    let mut binds = filter_binds.to_vec();
                    binds.extend(message_bind);
                    binds
                },
            ));
        }
    }
    if with_transcripts {
        let (transcript_predicate, transcript_bind) =
            global_transcript_side_predicate(search, backend);
        match backend {
            Backend::Sqlite => {
                sides.push((
                    format!(
                        "SELECT m.account_id, m.chat_id, m.id, m.date, 1 AS via_transcript \
                         FROM (SELECT rowid FROM media_transcripts_fts \
                               WHERE media_transcripts_fts MATCH ?) AS f \
                         CROSS JOIN media_transcripts mt \
                         JOIN (SELECT account_id, id AS media_id, chat_id, message_id FROM media \
                               UNION ALL \
                               SELECT account_id, media_id, chat_id, message_id FROM media_versions) mo \
                           ON mo.account_id = mt.account_id AND mo.media_id = mt.media_id \
                         JOIN messages m ON m.account_id = mo.account_id AND m.chat_id = mo.chat_id \
                           AND m.id = mo.message_id \
                         WHERE mt.id = f.rowid AND {filter_sql}"
                    ),
                    {
                        let mut binds = transcript_bind;
                        binds.extend(filter_binds.iter().cloned());
                        binds
                    },
                ));
            }
            Backend::Postgres => {
                sides.push((
                    format!(
                        "SELECT m.account_id, m.chat_id, m.id, m.date, 1 AS via_transcript \
                         FROM media_transcripts mt \
                         JOIN (SELECT account_id, id AS media_id, chat_id, message_id FROM media \
                               UNION ALL \
                               SELECT account_id, media_id, chat_id, message_id FROM media_versions) mo \
                           ON mo.account_id = mt.account_id AND mo.media_id = mt.media_id \
                         JOIN messages m ON m.account_id = mo.account_id AND m.chat_id = mo.chat_id \
                           AND m.id = mo.message_id \
                         WHERE {filter_sql} AND {transcript_predicate}"
                    ),
                    {
                        let mut binds = filter_binds.to_vec();
                        binds.extend(transcript_bind);
                        binds
                    },
                ));
            }
        }
    }
    sides
}

fn chat_search_count_sql(
    search: &str,
    filter_sql: &str,
    filter_binds: &[Bind],
    with_transcripts: bool,
    backend: Backend,
) -> (String, Vec<Bind>) {
    let sides = chat_search_side_sqls(search, filter_sql, filter_binds, with_transcripts, backend);
    let mut selects = Vec::with_capacity(sides.len());
    let mut binds = Vec::new();
    for (side_sql, side_bind) in sides {
        selects.push(format!(
            "SELECT account_id, chat_id, id FROM ({side_sql}) AS side"
        ));
        binds.extend(side_bind);
    }
    let union = if selects.len() == 1 {
        selects.remove(0)
    } else {
        selects.join(" UNION ")
    };
    (
        format!("SELECT count(*) AS total FROM ({union}) AS hits"),
        binds,
    )
}

async fn fetch_message_page(
    state: &AppState,
    chat: &ChatContext,
    limit: i64,
    offset: i64,
    search: Option<&str>,
    before_date: Option<NaiveDateTime>,
    before_id: Option<i64>,
    after_id: Option<i64>,
    topic_id: Option<i64>,
    deleted_only: bool,
    edited_only: bool,
    hide_pending_media: bool,
    hide_service: bool,
    with_transcripts: bool,
) -> anyhow::Result<Vec<Value>> {
    let trimmed_search = search.map(str::trim).filter(|value| !value.is_empty());
    let mut indexed_search = trimmed_search.filter(|value| fts_match_query(value).is_some());
    if let Some(search) = indexed_search {
        if search_prefers_chat_scan(state, chat, search).await {
            indexed_search = None;
        }
    }
    let (base_clauses, base_binds) = message_page_filters(
        chat,
        topic_id,
        deleted_only,
        edited_only,
        hide_pending_media,
        hide_service,
        state.cfg.max_media_download_attempts,
        state.db.backend,
    );
    let cursor = message_page_cursor(limit, offset, before_date, before_id, after_id);

    if let Some(search) = indexed_search {
        // Stage A: only hit keys. An empty hit set is a cheap FTS probe, not a
        // scan of every message in the chat.
        let mut filter_clauses = base_clauses.clone();
        filter_clauses.extend(cursor.clauses.clone());
        let filter_sql = filter_clauses.join(" AND ");
        let mut filter_binds = base_binds.clone();
        filter_binds.extend(cursor.binds.clone());
        let sides = chat_search_side_sqls(
            search,
            &filter_sql,
            &filter_binds,
            with_transcripts,
            state.db.backend,
        );
        let mut side_sqls = Vec::with_capacity(sides.len());
        let mut side_binds = Vec::new();
        for (side_sql, side_bind) in sides {
            side_sqls.push(side_sql);
            side_binds.extend(side_bind);
        }
        let key_sql = format!(
            "SELECT account_id, chat_id, id, date, MIN(via_transcript) AS via_transcript \
             FROM ({}) AS hits \
             GROUP BY account_id, chat_id, id, date \
             ORDER BY {}{}",
            side_sqls.join(" UNION ALL "),
            cursor.key_order,
            cursor.tail
        );
        let keys = state.db.fetch_all(&key_sql, &side_binds).await?;
        if keys.is_empty() {
            return Ok(Vec::new());
        }
        let mut ids = Vec::with_capacity(keys.len());
        for key in &keys {
            ids.push(value_i64(key, "id").ok_or_else(|| anyhow::anyhow!("search key without id"))?);
        }
        let placeholders = message_id_clause(&ids);
        let mut page_binds = vec![Bind::I64(chat.chat_id), Bind::I64(chat.account_id)];
        page_binds.extend(ids.iter().copied().map(Bind::I64));
        // No ORDER BY here: the key query already ordered the page, and an
        // ORDER BY on `m.date` makes SQLite walk `idx_messages_chat_date_desc`
        // across the whole chat (55 ms for 10 keys on the 115k production
        // copy) instead of using the `(account_id, chat_id, id)` primary key.
        // The rows are reordered from the key vector below.
        let sql = format!(
            "SELECT m.*, u.first_name, u.last_name, u.username, \
                    u.account_deleted_at AS sender_account_deleted_at \
             FROM messages m LEFT JOIN users u ON u.id = m.sender_id \
             WHERE m.chat_id = ? AND m.account_id = ? AND m.id IN ({placeholders})"
        );
        let rows = state.db.fetch_all(&sql, &page_binds).await?;
        let mut by_id: std::collections::HashMap<i64, Value> = rows
            .into_iter()
            .filter_map(|row| {
                let id = value_i64(&row, "id")?;
                Some((id, Value::Object(row_to_message_base(&row))))
            })
            .collect();
        let mut messages: Vec<Value> = ids.iter().filter_map(|id| by_id.remove(id)).collect();
        if cursor.reverse {
            messages.reverse();
        }
        shape_message_page(state, chat, &mut messages, trimmed_search).await?;
        return Ok(messages);
    }

    let mut clauses = base_clauses;
    let mut binds = base_binds;
    if let Some(search) = trimmed_search {
        let (clause, mut extra) = message_search_clause(search, with_transcripts, state.db.backend);
        clauses.push(clause);
        binds.append(&mut extra);
    }
    clauses.extend(cursor.clauses);
    binds.extend(cursor.binds);
    let sql = format!(
        "SELECT m.*, u.first_name, u.last_name, u.username, \
                u.account_deleted_at AS sender_account_deleted_at \
         FROM messages m LEFT JOIN users u ON u.id = m.sender_id \
         WHERE {} ORDER BY {}{}",
        clauses.join(" AND "),
        cursor.order,
        cursor.tail
    );
    let rows = state.db.fetch_all(&sql, &binds).await?;
    let mut messages: Vec<Value> = rows
        .iter()
        .map(|row| Value::Object(row_to_message_base(row)))
        .collect();
    if cursor.reverse {
        messages.reverse();
    }
    shape_message_page(state, chat, &mut messages, trimmed_search).await?;
    Ok(messages)
}

/// Whether a chat-scoped FTS search is dense enough that SQLite's ordinary
/// chat-index scan beats probing the FTS index as the outer loop.
///
/// The FTS-outer shape costs one `messages` primary-key lookup per global hit
/// (21k hits over 20 chats was 32 ms on the 210k fixture, while scanning the
/// 10.5k messages of one chat was 12 ms). Sparse production-style searches
/// (0–3k hits in a 115k-message chat) are the opposite: 0.1–6 ms vs 120 ms.
/// The FTS count itself is an index-only operation (0.1–2 ms), so this probe
/// only adds a chat count when the hit set is already large.
async fn search_prefers_chat_scan(state: &AppState, chat: &ChatContext, search: &str) -> bool {
    if state.db.backend != Backend::Sqlite {
        return false;
    }
    let Some(word_query) = fts_match_query(search) else {
        return true;
    };
    let hits = state
        .db
        .scalar_i64(
            "SELECT count(*) FROM messages_fts WHERE messages_fts MATCH ?",
            &[Bind::text(&word_query)],
        )
        .await
        .unwrap_or(0);
    if hits <= 4096 {
        return false;
    }
    let chat_messages = state
        .db
        .scalar_i64(
            "SELECT count(*) FROM messages WHERE chat_id = ? AND account_id = ?",
            &[Bind::I64(chat.chat_id), Bind::I64(chat.account_id)],
        )
        .await
        .unwrap_or(0);
    hits > chat_messages
}

async fn shape_message_page(
    state: &AppState,
    chat: &ChatContext,
    messages: &mut [Value],
    search: Option<&str>,
) -> anyhow::Result<()> {
    attach_page_media(state, chat, messages).await?;
    attach_version_counts(state, chat, messages).await?;
    attach_page_snapshots(state, chat, messages).await?;
    attach_reply_metadata(state, chat, messages).await?;
    attach_page_reactions(state, chat, messages).await?;
    let owners = account_owner_ids(state).await.unwrap_or_default();
    for message in messages.iter_mut() {
        let sender_id = message.get("sender_id").and_then(Value::as_i64);
        let sender_account_id = sender_id
            .and_then(|id| owners.get(&id).copied())
            .map(Value::from)
            .unwrap_or(Value::Null);
        if let Some(object) = message.as_object_mut() {
            object.insert("sender_account_id".to_string(), sender_account_id);
        }
        if let Some(search) = search {
            let message_matches = value_str(message, "text")
                .map(|text| text.to_lowercase().contains(&search.to_lowercase()))
                .unwrap_or(false);
            if let Some(object) = message.as_object_mut() {
                object.insert(
                    "matched_in".to_string(),
                    Value::String(
                        if message_matches {
                            "message"
                        } else {
                            "transcript"
                        }
                        .to_string(),
                    ),
                );
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Chat list / chat detail
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct ChatsQuery {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub search: Option<String>,
    pub archived: Option<String>,
    pub folder_id: Option<i64>,
}

fn chat_row_from_value(row: &Value, with_sync_columns: bool) -> Value {
    let mut map = Map::new();
    map.insert("id".into(), row.get("id").cloned().unwrap_or(Value::Null));
    map.insert(
        "account_id".into(),
        row.get("account_id").cloned().unwrap_or(Value::Null),
    );
    map.insert("ref".into(), row.get("ref").cloned().unwrap_or(Value::Null));
    map.insert(
        "type".into(),
        row.get("type").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "title".into(),
        row.get("title").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "username".into(),
        row.get("username").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "first_name".into(),
        row.get("first_name").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "last_name".into(),
        row.get("last_name").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "phone".into(),
        row.get("phone").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "description".into(),
        row.get("description").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "participants_count".into(),
        row.get("participants_count")
            .cloned()
            .unwrap_or(Value::Null),
    );
    map.insert(
        "is_forum".into(),
        row.get("is_forum").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "is_archived".into(),
        row.get("is_archived").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "avatar_photo_id".into(),
        row.get("avatar_photo_id").cloned().unwrap_or(Value::Null),
    );
    map.insert(
        "account_deleted_at".into(),
        row.get("account_deleted_at")
            .cloned()
            .unwrap_or(Value::Null),
    );
    if with_sync_columns {
        map.insert(
            "last_synced_message_id".into(),
            row.get("last_synced_message_id")
                .cloned()
                .unwrap_or(Value::Null),
        );
        map.insert(
            "created_at".into(),
            row.get("created_at").cloned().unwrap_or(Value::Null),
        );
        map.insert(
            "updated_at".into(),
            row.get("updated_at").cloned().unwrap_or(Value::Null),
        );
        map.insert(
            "last_message_date".into(),
            row.get("last_message_date").cloned().unwrap_or(Value::Null),
        );
    }
    Value::Object(map)
}

fn preview_text(text: Option<&str>) -> Option<String> {
    let text = text?;
    let folded = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if folded.is_empty() {
        return None;
    }
    if folded.chars().count() > PREVIEW_TEXT_LENGTH {
        let mut out = String::new();
        for ch in folded.chars().take(PREVIEW_TEXT_LENGTH) {
            out.push(ch);
        }
        let out = out.trim_end();
        Some(format!("{out}\u{2026}"))
    } else {
        Some(folded)
    }
}

fn reply_card_kind(raw_data: &Value) -> Option<(String, Option<String>)> {
    for kind in ["geo_live", "venue", "geo", "contact"] {
        if raw_data.get(kind).map(Value::is_object).unwrap_or(false) {
            let title = if kind == "venue" {
                raw_data
                    .get(kind)
                    .and_then(|payload| payload.get("title"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            } else {
                None
            };
            return Some((kind.to_string(), title));
        }
    }
    None
}

fn chat_preview(row: &Value, chat_type: &str) -> Value {
    let raw_data = parse_json_object(value_str(row, "raw_data"));
    let mut text = preview_text(value_str(row, "text"));
    let outgoing = value_bool(row, "is_outgoing");
    let mut action = Value::Null;
    let mut action_title = Value::Null;
    let kind = if raw_data.get("service_type").and_then(Value::as_str) == Some("service") {
        if text.is_none() {
            if let Some(value) = raw_data.get("action_type").and_then(Value::as_str) {
                action = Value::String(value.to_string());
            }
            if let Some(value) = raw_data.get("new_title").and_then(Value::as_str) {
                action_title = Value::String(value.to_string());
            }
        }
        "service".to_string()
    } else if raw_data.get("poll").map(Value::is_object).unwrap_or(false) {
        if text.is_none() {
            if let Some(question) = raw_data.get("poll").and_then(|poll| poll.get("question")) {
                // The preview is cut from the question text.
                if let Some(question) = question.as_str() {
                    // Reuse preview_text through a temporary row is unnecessary.
                    text = preview_text(Some(question));
                }
            }
        }
        "poll".to_string()
    } else if let Some(media_type) = value_str(row, "media_type").filter(|value| !value.is_empty())
    {
        media_type.to_string()
    } else if let Some((kind, _)) = reply_card_kind(&raw_data) {
        kind
    } else if text.is_some() {
        "text".to_string()
    } else {
        "message".to_string()
    };
    let mut sender = Value::Null;
    if kind != "service" && chat_type != "channel" {
        if outgoing {
            sender = Value::String("You".to_string());
        } else if chat_type != PRIVATE_CHAT_TYPE {
            if let Some(first_name) = value_str(row, "sender_first_name")
                .map(str::trim)
                .filter(|v| !v.is_empty())
            {
                sender = Value::String(first_name.to_string());
            } else {
                sender = resolve_sender_display_name(
                    value_str(row, "sender_name"),
                    None,
                    value_str(row, "sender_last_name"),
                    value_str(row, "sender_username"),
                )
                .map(Value::String)
                .unwrap_or(Value::Null);
            }
        }
    }
    json!({
        "message_id": row.get("message_id").cloned().unwrap_or(Value::Null),
        "date": row.get("date").cloned().unwrap_or(Value::Null),
        "text": text.map(Value::String).unwrap_or(Value::Null),
        "sender": sender,
        "kind": kind,
        "outgoing": outgoing,
        "action": action,
        "action_title": action_title,
    })
}

async fn attach_chat_previews(state: &AppState, chats: &mut [Value]) -> anyhow::Result<()> {
    for chat in chats.iter_mut() {
        if let Some(object) = chat.as_object_mut() {
            object.insert("preview".to_string(), Value::Null);
        }
    }
    let refs: Vec<String> = chats
        .iter()
        .filter_map(|chat| value_str(chat, "ref").map(ToString::to_string))
        .collect();
    let types: HashMap<String, String> = chats
        .iter()
        .filter_map(|chat| {
            Some((
                value_str(chat, "ref")?.to_string(),
                value_str(chat, "type")
                    .unwrap_or(PRIVATE_CHAT_TYPE)
                    .to_string(),
            ))
        })
        .collect();
    if refs.is_empty() {
        return Ok(());
    }
    let placeholders = vec!["?"; refs.len()].join(",");
    let sql = format!(
        "SELECT c.ref AS chat_ref, m.id AS message_id, m.date, m.text, m.sender_name, \
                m.is_outgoing, m.raw_data, \
                (SELECT u.first_name FROM users u WHERE u.id = m.sender_id) AS sender_first_name, \
                (SELECT u.last_name FROM users u WHERE u.id = m.sender_id) AS sender_last_name, \
                (SELECT u.username FROM users u WHERE u.id = m.sender_id) AS sender_username, \
                (SELECT md.type FROM media md WHERE md.account_id = m.account_id \
                  AND md.chat_id = m.chat_id AND md.message_id = m.id LIMIT 1) AS media_type \
         FROM chats c JOIN messages m \
           ON m.account_id = c.account_id AND m.chat_id = c.id \
          AND m.id = (SELECT m2.id FROM messages m2 \
                       WHERE m2.account_id = c.account_id AND m2.chat_id = c.id \
                         AND (m2.is_deleted = 0 OR m2.is_deleted IS NULL) \
                       ORDER BY m2.date DESC, m2.id DESC LIMIT 1) \
         WHERE c.ref IN ({placeholders})"
    );
    let binds: Vec<Bind> = refs.iter().map(|r| Bind::text(r.as_str())).collect();
    let rows = state.db.fetch_all(&sql, &binds).await?;
    let mut previews: HashMap<String, Value> = HashMap::new();
    for row in rows {
        let Some(chat_ref) = value_str(&row, "chat_ref") else {
            continue;
        };
        let chat_type = types
            .get(chat_ref)
            .map(String::as_str)
            .unwrap_or(PRIVATE_CHAT_TYPE);
        previews.insert(chat_ref.to_string(), chat_preview(&row, chat_type));
    }
    for chat in chats {
        if let Some(object) = chat.as_object_mut() {
            let reference = object
                .get("ref")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            if let Some(reference) = reference {
                if let Some(preview) = previews.get(&reference) {
                    object.insert("preview".to_string(), preview.clone());
                }
            }
        }
    }
    Ok(())
}

async fn attach_chat_accounts(
    state: &AppState,
    user: &UserContext,
    chats: &mut [Value],
) -> anyhow::Result<()> {
    let ids: Vec<i64> = chats
        .iter()
        .filter_map(|chat| chat.get("id").and_then(Value::as_i64))
        .collect();
    let mut holders: HashMap<i64, Vec<i64>> = HashMap::new();
    if !ids.is_empty() {
        let placeholders = message_id_clause(&ids);
        let scope = user.scope(&state.cfg);
        let (predicates, mut binds) = scope.sql_predicates("c");
        let sql = format!(
            "SELECT c.id, c.account_id FROM chats c WHERE c.id IN ({placeholders}) \
             AND c.type <> 'private'{predicates}"
        );
        let mut all_binds: Vec<Bind> = Vec::new();
        for id in &ids {
            all_binds.push(Bind::I64(*id));
        }
        all_binds.append(&mut binds);
        let rows = state.db.fetch_all(&sql, &all_binds).await?;
        for row in rows {
            if let (Some(chat_id), Some(account_id)) = (
                row.get("id").and_then(Value::as_i64),
                row.get("account_id").and_then(Value::as_i64),
            ) {
                holders.entry(chat_id).or_default().push(account_id);
            }
        }
    }
    for chat in chats {
        let Some(object) = chat.as_object_mut() else {
            continue;
        };
        let chat_id = object.get("id").and_then(Value::as_i64).unwrap_or(0);
        let account_id = object
            .get("account_id")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let chat_type = object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(PRIVATE_CHAT_TYPE);
        let accounts = if chat_type == PRIVATE_CHAT_TYPE {
            vec![account_id]
        } else {
            holders
                .get(&chat_id)
                .cloned()
                .unwrap_or_else(|| vec![account_id])
        };
        object.insert("accounts".to_string(), json!(accounts));
    }
    Ok(())
}

async fn attach_chat_avatars(state: &AppState, chats: &mut [Value]) {
    for chat in chats {
        let Some(object) = chat.as_object_mut() else {
            continue;
        };
        let chat_id = object.get("id").and_then(Value::as_i64);
        let account_id = object
            .get("account_id")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        let chat_type = object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(PRIVATE_CHAT_TYPE);
        let reference = object
            .get("ref")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let photo_id = object.get("avatar_photo_id").and_then(Value::as_i64);
        let mut seen_removed = false;
        if photo_id.is_none() {
            if let Some(id) = chat_id {
                seen_removed = avatar_seen_removed(state, id, account_id).await;
            }
        }
        let url = chat_avatar_url(
            state,
            chat_id,
            Some(chat_type),
            reference.as_deref(),
            photo_id,
            seen_removed,
        );
        object.insert(
            "avatar_url".to_string(),
            url.map(Value::String).unwrap_or(Value::Null),
        );
    }
}

async fn fetch_chats_page(
    state: &AppState,
    user: &UserContext,
    limit: i64,
    offset: i64,
    search: Option<&str>,
    archived: Option<bool>,
    folder_id: Option<i64>,
) -> anyhow::Result<(Vec<Value>, i64)> {
    let scope = user.scope(&state.cfg);
    let mut clauses: Vec<String> = Vec::new();
    let mut binds: Vec<Bind> = Vec::new();
    let (predicates, mut scope_binds) = scope.sql_predicates("c");
    if !predicates.is_empty() {
        clauses.push(format!("1=1{predicates}"));
    }
    binds.append(&mut scope_binds);
    let (fold, mut fold_binds) = fold_predicate(&scope, "c");
    clauses.push(fold);
    binds.append(&mut fold_binds);
    if let Some(archived) = archived {
        if archived {
            clauses.push("c.is_archived = 1".to_string());
        } else {
            clauses.push("(c.is_archived = 0 OR c.is_archived IS NULL)".to_string());
        }
    }
    if let Some(folder_id) = folder_id {
        clauses.push(
            "EXISTS (SELECT 1 FROM chat_folder_members fm WHERE fm.account_id = c.account_id \
             AND fm.chat_id = c.id AND fm.folder_id = ?)"
                .to_string(),
        );
        binds.push(Bind::I64(folder_id));
    }
    if let Some(search) = search.map(str::trim).filter(|value| !value.is_empty()) {
        let handle = search.strip_prefix('@').unwrap_or(search);
        let title_pattern = like_pattern(search);
        let full_pattern = like_pattern(search);
        let username_pattern = like_pattern(handle);
        clauses.push(
            "(LOWER(COALESCE(c.title, '')) LIKE LOWER(?) ESCAPE '\\' \
             OR LOWER(TRIM(COALESCE(c.first_name, '') || ' ' || COALESCE(c.last_name, ''))) LIKE LOWER(?) ESCAPE '\\' \
             OR LOWER(COALESCE(c.username, '')) LIKE LOWER(?) ESCAPE '\\')"
                .to_string(),
        );
        binds.push(Bind::text(&title_pattern));
        binds.push(Bind::text(&full_pattern));
        binds.push(Bind::text(&username_pattern));
    }
    let where_sql = format!(" WHERE {}", clauses.join(" AND "));
    let count_sql = format!("SELECT count(*) AS total FROM chats c{where_sql}");
    let total = state
        .db
        .fetch_one(&count_sql, &binds)
        .await?
        .and_then(|row| value_i64(&row, "total"))
        .unwrap_or(0);

    let mut page_binds = binds.clone();
    let rows_sql = format!(
        "SELECT c.*, (SELECT MAX(m.date) FROM messages m \
                        WHERE m.account_id = c.account_id AND m.chat_id = c.id) AS last_message_date \
         FROM chats c{where_sql} \
         ORDER BY CASE WHEN (SELECT MAX(m.date) FROM messages m \
                             WHERE m.account_id = c.account_id AND m.chat_id = c.id) IS NULL \
                  THEN 1 ELSE 0 END, \
                  (SELECT MAX(m.date) FROM messages m \
                   WHERE m.account_id = c.account_id AND m.chat_id = c.id) DESC, \
                  c.id DESC, c.account_id DESC \
         LIMIT ? OFFSET ?"
    );
    page_binds.push(Bind::I64(limit));
    page_binds.push(Bind::I64(offset));
    let rows = state.db.fetch_all(&rows_sql, &page_binds).await?;
    let mut chats: Vec<Value> = rows
        .iter()
        .map(|row| chat_row_from_value(row, true))
        .collect();
    attach_chat_previews(state, &mut chats).await?;
    attach_chat_accounts(state, user, &mut chats).await?;
    attach_chat_avatars(state, &mut chats).await;
    Ok((chats, total))
}

/// Render the index page once from the template and startup configuration.
///
/// The theme, chat background and media-open capability are fixed for the
/// process; only the template file could change, and production images are
/// immutable. A missing template returns `None`, so the route keeps its old
/// 500 behavior and retries the read on every request.
pub(crate) fn render_index_html(cfg: &Config) -> Option<bytes::Bytes> {
    let template_path = crate::util::templates_dir().join("index.html");
    let mut html = std::fs::read_to_string(template_path).ok()?;
    let theme = sanitize_theme(&cfg.viewer_default_theme);
    let background = sanitize_chat_background(&cfg.viewer_chat_background);
    let background_css = chat_background_css(&background);
    let media_open = format!(
        "{{\"file\": {}, \"path\": {}}}",
        if cfg.media_open_cmd.is_empty() {
            "false"
        } else {
            "true"
        },
        if cfg.media_open_path_cmd.is_empty() {
            "false"
        } else {
            "true"
        },
    );
    html = html.replace("__VIEWER_DEFAULT_THEME__", &theme);
    html = html.replace("__VIEWER_CHAT_BACKGROUND__", &background_css);
    html = html.replace("__VIEWER_MEDIA_OPEN__", &media_open);
    Some(bytes::Bytes::from(html.into_bytes()))
}

pub(crate) fn gzip_index_html(html: &[u8]) -> Option<bytes::Bytes> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(html).ok()?;
    let compressed = encoder.finish().ok()?;
    Some(bytes::Bytes::from(compressed))
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value.split(',').any(|part| {
                let mut pieces = part.split(';');
                let name = pieces.next().unwrap_or("").trim();
                if !(name.eq_ignore_ascii_case("gzip") || name == "*") {
                    return false;
                }
                !pieces.any(|piece| {
                    let piece = piece.trim();
                    piece
                        .strip_prefix("q=")
                        .is_some_and(|q| q.trim().parse::<f64>().map(|q| q <= 0.0).unwrap_or(false))
                })
            })
        })
        .unwrap_or(false)
}

pub async fn index(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let html = state
        .index_html
        .clone()
        .or_else(|| render_index_html(&state.cfg));
    let Some(html) = html else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "Template not found");
    };
    let gzip = accepts_gzip(&headers)
        .then(|| {
            state
                .index_html_gzip
                .clone()
                .or_else(|| gzip_index_html(&html))
        })
        .flatten();
    let (body, compressed) = match gzip {
        Some(gzip) => (axum::body::Body::from(gzip), true),
        None => (axum::body::Body::from(html), false),
    };
    let mut response = ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response();
    if compressed {
        response
            .headers_mut()
            .insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate"),
    );
    response
}

fn sanitize_theme(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase();
    if (3..=16).contains(&value.len()) && value.chars().all(|ch| ch.is_ascii_lowercase()) {
        value
    } else {
        String::new()
    }
}

fn sanitize_chat_background(value: &str) -> String {
    let value = value.trim();
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    if !first.is_ascii_alphanumeric() {
        return String::new();
    }
    if value.len() > 128
        || !value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
    {
        return String::new();
    }
    value.to_string()
}

fn chat_background_css(name: &str) -> String {
    if name.is_empty() {
        return String::new();
    }
    format!(
        "--viewer-chat-background: url('/static/{name}'); \
         --viewer-chat-tint: linear-gradient(rgb(var(--tg-n950) / 0.55), rgb(var(--tg-n950) / 0.55)); \
         --tg-wall-pattern: none; --tg-wall-gradient: none; \
         --tg-service-bg: rgb(var(--tg-sidebar)); --tg-service-fg: rgb(var(--tg-text)); \
         --tg-float-pill-bg: rgb(var(--tg-sidebar));"
    )
}

pub async fn static_file(AxumPath(path): AxumPath<String>) -> Response {
    let root = crate::util::static_dir();
    let candidate = root.join(&path);
    let Ok(canonical_root) = std::fs::canonicalize(&root) else {
        return missing("Not found");
    };
    let Ok(canonical) = std::fs::canonicalize(&candidate) else {
        return missing("Not found");
    };
    if !canonical.starts_with(&canonical_root) || !canonical.is_file() {
        return missing("Not found");
    }
    let Ok(bytes) = tokio::fs::read(&canonical).await else {
        return missing("Not found");
    };
    let metadata = std::fs::metadata(&canonical).ok();
    let length = bytes.len();
    let content_type = static_content_type(&canonical);
    let etag = metadata
        .as_ref()
        .and_then(|meta| {
            meta.modified().ok().map(|modified| {
                let seconds = modified
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                format!("\"{}-{}\"", length, seconds)
            })
        })
        .unwrap_or_else(|| format!("\"{length}\""));
    let last_modified = metadata
        .and_then(|meta| meta.modified().ok())
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|duration| {
            chrono::DateTime::<chrono::Utc>::from_timestamp(duration.as_secs() as i64, 0)
        })
        .map(|date| date.format("%a, %d %b %Y %H:%M:%S GMT").to_string());
    let mut response = ([(header::CONTENT_TYPE, content_type)], Body::from(bytes)).into_response();
    let headers = response.headers_mut();
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length as u64));
    if let Ok(value) = HeaderValue::from_str(&etag) {
        headers.insert(header::ETAG, value);
    }
    if let Some(last) = last_modified.and_then(|value| HeaderValue::from_str(&value).ok()) {
        headers.insert(header::LAST_MODIFIED, last);
    }
    response
}

fn static_content_type(path: &Path) -> String {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    match extension.to_ascii_lowercase().as_str() {
        "js" | "mjs" => "text/javascript; charset=utf-8".to_string(),
        "css" => "text/css; charset=utf-8".to_string(),
        "html" | "htm" => "text/html; charset=utf-8".to_string(),
        "json" => "application/json".to_string(),
        "svg" => "image/svg+xml".to_string(),
        "txt" | "md" => "text/plain; charset=utf-8".to_string(),
        _ => mime_guess::from_path(path)
            .first_or_octet_stream()
            .to_string(),
    }
}

pub async fn service_worker() -> Response {
    let path = crate::util::static_dir().join("sw.js");
    let Ok(bytes) = tokio::fs::read(&path).await else {
        return json_error(StatusCode::NOT_FOUND, "Service worker not found");
    };
    let mut response = (
        [(header::CONTENT_TYPE, "application/javascript")],
        axum::body::Body::from(bytes),
    )
        .into_response();
    if let Ok(value) = HeaderValue::from_str("/") {
        response.headers_mut().insert(
            axum::http::HeaderName::from_static("service-worker-allowed"),
            value,
        );
    }
    response
}

pub async fn health(State(state): State<AppState>) -> Response {
    if state.db.health().await {
        Json(json!({"status": "ok", "database": "connected"})).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status": "degraded", "database": "unreachable"})),
        )
            .into_response()
    }
}

pub async fn not_found() -> Response {
    json_error(StatusCode::NOT_FOUND, "Not Found")
}

pub async fn accounts(State(state): State<AppState>, AuthUser(user): AuthUser) -> ApiResult {
    let rows = state
        .db
        .fetch_all("SELECT id, label FROM accounts ORDER BY id", &[])
        .await
        .map_err(internal_error)?;
    let visible = match &user.allowed_chat_refs {
        Some(refs) => Some(
            visible_account_ids_by_refs(&state, refs)
                .await
                .map_err(internal_error)?,
        ),
        None => None,
    };
    let mut accounts = Vec::new();
    for row in rows {
        let Some(id) = row.get("id").and_then(Value::as_i64) else {
            continue;
        };
        if user
            .allowed_accounts
            .as_ref()
            .map(|allowed| !allowed.contains(&id))
            .unwrap_or(false)
        {
            continue;
        }
        if visible
            .as_ref()
            .map(|allowed| !allowed.contains(&id))
            .unwrap_or(false)
        {
            continue;
        }
        let label = row
            .get("label")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("account {id}"));
        accounts.push(json!({"id": id, "label": label}));
    }
    Ok(Json(json!({"accounts": accounts})).into_response())
}

pub async fn chats(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(query): Query<ChatsQuery>,
) -> ApiResult {
    let limit = query.limit.unwrap_or(50).clamp(1, 1000);
    let offset = query.offset.unwrap_or(0).max(0);
    let archived = query.archived.as_deref().and_then(|value| {
        match value.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        }
    });
    let (chats, total) = fetch_chats_page(
        &state,
        &user,
        limit,
        offset,
        query.search.as_deref(),
        archived,
        query.folder_id,
    )
    .await
    .map_err(internal_error)?;
    let shown = chats.len() as i64;
    Ok(Json(json!({
        "chats": chats,
        "total": total,
        "limit": limit,
        "offset": offset,
        "has_more": offset + shown < total,
    }))
    .into_response())
}

pub async fn chat(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath(chat_ref): AxumPath<String>,
) -> ApiResult {
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let row = state
        .db
        .fetch_one(
            "SELECT id, account_id, ref, type, title, username, first_name, last_name, phone, \
                    description, participants_count, is_forum, is_archived, avatar_photo_id, \
                    account_deleted_at \
             FROM chats WHERE ref = ? AND account_id = ? LIMIT 1",
            &[Bind::text(&chat_ref), Bind::I64(chat.account_id)],
        )
        .await
        .map_err(internal_error)?;
    let Some(row) = row else {
        return Err(missing("Chat not found"));
    };
    let mut value = chat_row_from_value(&row, false);
    let accounts = if value_str(&value, "type").unwrap_or(PRIVATE_CHAT_TYPE) == PRIVATE_CHAT_TYPE {
        vec![chat.account_id]
    } else {
        let scope = user.scope(&state.cfg);
        let (predicates, binds) = scope.sql_predicates("c");
        let mut all_binds: Vec<Bind> = vec![Bind::I64(chat.chat_id)];
        all_binds.extend(binds);
        let rows = state
            .db
            .fetch_all(
                &format!(
                    "SELECT c.id, c.account_id FROM chats c WHERE c.id = ? AND c.type <> 'private'{predicates}"
                ),
                &all_binds,
            )
            .await
            .map_err(internal_error)?;
        rows.iter()
            .filter_map(|row| row.get("account_id").and_then(Value::as_i64))
            .collect::<Vec<_>>()
    };
    let accounts = if accounts.is_empty() {
        vec![chat.account_id]
    } else {
        accounts
    };
    attach_chat_avatars(&state, std::slice::from_mut(&mut value)).await;
    if let Some(object) = value.as_object_mut() {
        object.insert("accounts".to_string(), json!(accounts));
    }
    Ok(Json(value).into_response())
}

// ---------------------------------------------------------------------------
// Messages, search count and global search
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct MessagesQuery {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub search: Option<String>,
    pub before_date: Option<String>,
    pub before_id: Option<i64>,
    pub after_id: Option<i64>,
    pub topic_id: Option<i64>,
    pub deleted_only: Option<String>,
    pub edited_only: Option<String>,
    /// `1`/`true`: hide messages that still have an actionable pending media
    /// download. Absent or false keeps every message (the API default).
    pub hide_pending_media: Option<String>,
    /// `1`/`true`: hide service messages (a non-null `raw_data.action_type`).
    pub hide_service: Option<String>,
}

pub async fn messages(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath(chat_ref): AxumPath<String>,
    Query(query): Query<MessagesQuery>,
) -> ApiResult {
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let limit = query.limit.unwrap_or(50).clamp(1, 500);
    let offset = query.offset.unwrap_or(0).max(0);
    let before_date = match query.before_date.as_deref() {
        Some(value) if !value.is_empty() => match crate::util::parse_naive(value) {
            Some(date) => Some(date),
            None => {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "Invalid before_date format. Use ISO 8601.",
                ));
            }
        },
        _ => None,
    };
    let search = query
        .search
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let hide_pending_media = bool_query(query.hide_pending_media.as_ref());
    let hide_service = bool_query(query.hide_service.as_ref());
    let mut messages = fetch_message_page(
        &state,
        &chat,
        limit,
        offset,
        search,
        before_date,
        query.before_id,
        query.after_id,
        query.topic_id,
        bool_query(query.deleted_only.as_ref()),
        bool_query(query.edited_only.as_ref()),
        hide_pending_media,
        hide_service,
        !user.no_download,
    )
    .await
    .map_err(internal_error)?;
    if !user.no_download {
        attach_message_transcripts(&state, &chat, &mut messages).await;
    }
    attach_message_payload_urls(&state, &chat, &mut messages).await;
    mask_unentitled_sender_accounts(&state, &user, &mut messages).await;
    if user.no_download {
        strip_original_media_paths(&mut messages);
    }
    let mut response = Json(messages).into_response();
    if hide_pending_media {
        // A header, not a count: the viewer only needs to say that this chat
        // still holds hidden rows. An exact page-local N would cost a second
        // scan for a sentence that never prints a number.
        if chat_has_actionable_pending_media(&state, &chat).await {
            response
                .headers_mut()
                .insert(HIDDEN_PENDING_MEDIA_HEADER, HeaderValue::from_static("1"));
        }
    }
    Ok(response)
}

/// Whether this chat holds at least one actionable pending media row. Uses the
/// same predicate as the page filter, starting from
/// `idx_media_downloaded (chat_id, downloaded)`, so it stops at the first row.
async fn chat_has_actionable_pending_media(state: &AppState, chat: &ChatContext) -> bool {
    let (predicate, pending_binds) =
        actionable_pending_media_predicate(state.cfg.max_media_download_attempts);
    let sql = format!(
        "SELECT 1 AS found FROM media md \
         WHERE md.account_id = ? AND md.chat_id = ? AND md.message_id IS NOT NULL \
           AND {predicate} LIMIT 1"
    );
    let mut binds = vec![Bind::I64(chat.account_id), Bind::I64(chat.chat_id)];
    binds.extend(pending_binds);
    state
        .db
        .fetch_one(&sql, &binds)
        .await
        .ok()
        .flatten()
        .is_some()
}

pub async fn pinned(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath(chat_ref): AxumPath<String>,
) -> ApiResult {
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let rows = state
        .db
        .fetch_all(
            "SELECT m.*, u.first_name, u.last_name, u.username, \
                    u.account_deleted_at AS sender_account_deleted_at \
             FROM messages m LEFT JOIN users u ON u.id = m.sender_id \
             WHERE m.chat_id = ? AND m.account_id = ? AND m.is_pinned = 1 \
             ORDER BY m.date DESC",
            &[Bind::I64(chat.chat_id), Bind::I64(chat.account_id)],
        )
        .await
        .map_err(internal_error)?;
    let mut messages: Vec<Value> = rows
        .iter()
        .map(|row| Value::Object(row_to_message_base(row)))
        .collect();
    attach_page_media(&state, &chat, &mut messages)
        .await
        .map_err(internal_error)?;
    attach_page_snapshots(&state, &chat, &mut messages)
        .await
        .map_err(internal_error)?;
    attach_reply_metadata(&state, &chat, &mut messages)
        .await
        .map_err(internal_error)?;
    attach_page_reactions(&state, &chat, &mut messages)
        .await
        .map_err(internal_error)?;
    let owners = account_owner_ids(&state).await.unwrap_or_default();
    for message in &mut messages {
        let sender_id = message.get("sender_id").and_then(Value::as_i64);
        if let Some(object) = message.as_object_mut() {
            object.insert(
                "sender_account_id".to_string(),
                sender_id
                    .and_then(|id| owners.get(&id).copied())
                    .map(Value::from)
                    .unwrap_or(Value::Null),
            );
        }
    }
    for message in &mut messages {
        if let Some(object) = message.as_object_mut() {
            object.remove("version_count");
        }
    }
    if !user.no_download {
        attach_message_transcripts(&state, &chat, &mut messages).await;
    }
    attach_message_payload_urls(&state, &chat, &mut messages).await;
    mask_unentitled_sender_accounts(&state, &user, &mut messages).await;
    if user.no_download {
        strip_original_media_paths(&mut messages);
    }
    Ok(Json(messages).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub struct SearchCountQuery {
    pub q: Option<String>,
    pub topic_id: Option<i64>,
    pub deleted_only: Option<String>,
    pub edited_only: Option<String>,
    /// Same meaning as on [`MessagesQuery`]: the total must count only rows a
    /// filtered page can return, or the result navigator points past the end.
    pub hide_pending_media: Option<String>,
    /// Same meaning as on [`MessagesQuery`]: hide `raw_data.action_type` rows.
    pub hide_service: Option<String>,
}

fn chat_count_filters(
    chat: &ChatContext,
    q: Option<&str>,
    topic_id: Option<i64>,
    deleted_only: bool,
    edited_only: bool,
    hide_pending_media: bool,
    hide_service: bool,
    max_attempts: i64,
    with_transcripts: bool,
    backend: Backend,
) -> (String, Vec<Bind>) {
    let mut clauses = vec!["m.chat_id = ?".to_string(), "m.account_id = ?".to_string()];
    let mut binds = vec![Bind::I64(chat.chat_id), Bind::I64(chat.account_id)];
    if let Some(topic_id) = topic_id {
        clauses.push("COALESCE(m.reply_to_top_id, 1) = ?".to_string());
        binds.push(Bind::I64(topic_id));
    }
    if deleted_only {
        clauses.push("m.is_deleted = 1".to_string());
    }
    if edited_only {
        clauses.push(
            "((m.edit_date IS NOT NULL AND COALESCE(m.edit_hide, 0) = 0) OR EXISTS (\
               SELECT 1 FROM message_versions v WHERE v.account_id = m.account_id \
                 AND v.chat_id = m.chat_id AND v.message_id = m.id))"
                .to_string(),
        );
    }
    if let Some(q) = q.filter(|value| !value.is_empty()) {
        let (clause, mut extra) = message_search_clause(q, with_transcripts, backend);
        clauses.push(clause);
        binds.append(&mut extra);
    }
    append_pending_media_filter(&mut clauses, &mut binds, hide_pending_media, max_attempts);
    append_service_message_filter(&mut clauses, hide_service, backend);
    (clauses.join(" AND "), binds)
}

pub async fn search_count(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath(chat_ref): AxumPath<String>,
    Query(query): Query<SearchCountQuery>,
) -> ApiResult {
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let q = query
        .q
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let with_transcripts = !user.no_download;
    let hide_pending_media = bool_query(query.hide_pending_media.as_ref());
    let hide_service = bool_query(query.hide_service.as_ref());
    let max_attempts = state.cfg.max_media_download_attempts;
    let mut indexed_search = q.filter(|value| fts_match_query(value).is_some());
    if let Some(search) = indexed_search {
        if search_prefers_chat_scan(&state, &chat, search).await {
            indexed_search = None;
        }
    }
    let (count_sql, count_binds) = if let Some(search) = indexed_search {
        // Count distinct message keys from the same two key-only sides the
        // page query uses. The old one-predicate OR forced a scan of every
        // message in the chat even when the FTS hit set was empty.
        let (base_filters, base_binds) = chat_count_filters(
            &chat,
            None,
            query.topic_id,
            bool_query(query.deleted_only.as_ref()),
            bool_query(query.edited_only.as_ref()),
            hide_pending_media,
            hide_service,
            max_attempts,
            with_transcripts,
            state.db.backend,
        );
        let (sql, binds) = chat_search_count_sql(
            search,
            &base_filters,
            &base_binds,
            with_transcripts,
            state.db.backend,
        );
        (sql, binds)
    } else {
        let (filters, binds) = chat_count_filters(
            &chat,
            q,
            query.topic_id,
            bool_query(query.deleted_only.as_ref()),
            bool_query(query.edited_only.as_ref()),
            hide_pending_media,
            hide_service,
            max_attempts,
            with_transcripts,
            state.db.backend,
        );
        (
            format!("SELECT count(*) AS total FROM messages m WHERE {filters}"),
            binds,
        )
    };
    let count = state
        .db
        .fetch_one(&count_sql, &count_binds)
        .await
        .map_err(internal_error)?
        .and_then(|row| value_i64(&row, "total"))
        .unwrap_or(0);
    Ok(Json(json!({"count": count})).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub struct GlobalSearchQuery {
    pub q: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// The route's FastAPI-equivalent validation: missing/empty q, q over 500
/// characters or paging outside its declared bounds is a 422, never a clamp.
/// Python's `search_has_words` gate (pure punctuation) still passes through and
/// answers an empty page.
fn validate_global_search(
    q: Option<&str>,
    limit: Option<i64>,
    offset: Option<i64>,
) -> std::result::Result<(String, i64, i64), &'static str> {
    let q = q.ok_or("Search query required")?;
    if q.is_empty() {
        return Err("Search query required");
    }
    if q.chars().count() > 500 {
        return Err("Search query must be at most 500 characters");
    }
    let limit = limit.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err("limit must be between 1 and 100");
    }
    let offset = offset.unwrap_or(0);
    if !(0..=5000).contains(&offset) {
        return Err("offset must be between 0 and 5000");
    }
    Ok((q.to_string(), limit, offset))
}

fn tag_is_valid(tag: &str) -> bool {
    if let Some(rest) = tag.strip_prefix('#') {
        if rest.is_empty() || rest.chars().count() > 64 {
            return false;
        }
        let all_word = rest.chars().all(|ch| ch.is_alphanumeric() || ch == '_');
        let any_non_digit = rest.chars().any(|ch| !ch.is_ascii_digit());
        return all_word && any_non_digit;
    }
    if let Some(rest) = tag.strip_prefix('$') {
        return !rest.is_empty()
            && rest.len() <= 8
            && rest.chars().all(|ch| ch.is_ascii_uppercase());
    }
    false
}

fn tag_boundary_matches(text: &str, tag: &str, case_insensitive: bool) -> bool {
    let haystack = if case_insensitive {
        text.to_lowercase()
    } else {
        text.to_string()
    };
    let needle = if case_insensitive {
        tag.to_lowercase()
    } else {
        tag.to_string()
    };
    let mut start = 0;
    while let Some(index) = haystack[start..].find(&needle) {
        let absolute = start + index;
        let before_ok = if absolute == 0 {
            true
        } else {
            let before = haystack[..absolute].chars().next_back().unwrap_or(' ');
            !(before.is_alphanumeric() || before == '_' || before == '#' || before == '$')
        };
        let end = absolute + needle.len();
        let after_ok = haystack[end..]
            .chars()
            .next()
            .map(|after| !(after.is_alphanumeric() || after == '_'))
            .unwrap_or(true);
        if before_ok && after_ok {
            return true;
        }
        start = end;
        if start >= haystack.len() {
            break;
        }
    }
    false
}

pub async fn search_messages(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(query): Query<GlobalSearchQuery>,
) -> ApiResult {
    let (q, limit, offset) = validate_global_search(query.q.as_deref(), query.limit, query.offset)
        .map_err(|message| json_error(StatusCode::UNPROCESSABLE_ENTITY, message))?;
    // Python's `search_has_words` gate: a query with no `[^\W_]+` token
    // (punctuation, emoji) answers an empty page. It must not fall back to a
    // whole-archive LIKE scan, which is both wrong and unbounded.
    if fts_match_query(&q).is_none() {
        return Ok(Json(json!({
            "query": q,
            "limit": limit,
            "offset": offset,
            "has_more": false,
            "indexed": true,
            "total": if offset == 0 { json!(0) } else { Value::Null },
            "total_capped": if offset == 0 { json!(false) } else { Value::Null },
            "results": [],
        }))
        .into_response());
    }
    let scope = user.scope(&state.cfg);
    let counting = offset == 0;
    // Stage A: only hit keys. The message-text side and the transcript side are
    // UNIONed key sets (never an OR into one predicate), scoped and folded
    // inside the hit set exactly like Python's `_global_search_side_keys`.
    let (side_sqls, side_binds) = flatten_side_sqls(global_search_side_sqls(
        &q,
        &scope,
        !user.no_download,
        state.db.backend,
    ));
    // Python `GLOBAL_SEARCH_DENSE_HITS = 10_000`: each side stops at the cap,
    // distinct keys are unioned, and the union stops at the cap again.
    let count_sql = global_search_count_sql(&side_sqls);
    // Later pages answer no total (Python skips the count too). One extra key
    // answers `has_more`, which is equivalent to the capped-total comparison
    // while `offset + limit + 1 <= 10_000` (the route caps offset at 5_000 and
    // limit at 100, so that bound always holds).
    let page_limit = if counting { limit } else { limit + 1 };
    let page_sql = global_search_page_sql(&side_sqls);
    let mut page_binds = side_binds.clone();
    page_binds.push(Bind::I64(page_limit));
    page_binds.push(Bind::I64(offset));
    let (total, page_rows) = if counting {
        // The count and the page read the same immutable fixture/key set; run
        // them concurrently on two pool connections. Each statement's snapshot
        // guarantee is the same as the old ordered pair.
        let (count_row, page_rows) = tokio::join!(
            state.db.fetch_one(&count_sql, &side_binds),
            state.db.fetch_all(&page_sql, &page_binds)
        );
        let total = count_row
            .map_err(internal_error)?
            .and_then(|row| value_i64(&row, "total"))
            .unwrap_or(0);
        (total, page_rows.map_err(internal_error)?)
    } else {
        let page_rows = state
            .db
            .fetch_all(&page_sql, &page_binds)
            .await
            .map_err(internal_error)?;
        (0, page_rows)
    };
    // `page_limit` may include the sentinel row that answers `has_more`; it
    // never enters Stage B or the JSON response.
    let saw_extra = page_rows.len() > limit as usize;
    let keys: Vec<Value> = page_rows.into_iter().take(limit as usize).collect();
    // Stage B: only the page's keys are joined to the display rows. Nothing
    // else from the hit set is ever joined; only this page's rows are ordered
    // again, by the same key the old one-step query ordered by.
    let (rows, owners) = if keys.is_empty() {
        (Vec::new(), HashMap::new())
    } else {
        let values = vec!["(?, ?, ?, ?)"; keys.len()].join(", ");
        let sql = format!(
            "WITH page(account_id, chat_id, id, via_transcript) AS (VALUES {values}) \
             SELECT m.id, m.date, m.text, m.sender_name, m.sender_id, m.is_deleted, \
                    m.account_id, m.chat_id, page.via_transcript AS via_transcript, \
                    c.ref AS chat_ref, c.title AS chat_title, \
                    c.first_name AS chat_first_name, c.last_name AS chat_last_name, \
                    c.username AS chat_username, c.type AS chat_type, c.is_forum AS chat_is_forum, \
                    c.avatar_photo_id AS chat_avatar_photo_id, \
                    c.account_deleted_at AS chat_account_deleted_at, ft.title AS topic_title \
             FROM page \
             JOIN messages m ON m.account_id = page.account_id AND m.chat_id = page.chat_id \
               AND m.id = page.id \
             JOIN chats c ON c.account_id = m.account_id AND c.id = m.chat_id \
             LEFT JOIN forum_topics ft ON ft.account_id = m.account_id AND ft.chat_id = m.chat_id \
               AND ft.id = COALESCE(m.reply_to_top_id, 1) \
             ORDER BY m.date DESC, m.account_id DESC, m.chat_id DESC, m.id DESC"
        );
        let mut binds = Vec::with_capacity(keys.len() * 4);
        for key in &keys {
            binds.push(Bind::I64(value_i64(key, "account_id").unwrap_or(1)));
            binds.push(Bind::I64(value_i64(key, "chat_id").unwrap_or(0)));
            binds.push(Bind::I64(value_i64(key, "id").unwrap_or(0)));
            binds.push(Bind::I64(value_i64(key, "via_transcript").unwrap_or(1)));
        }
        // The owner map does not depend on the page rows, so it shares a
        // round trip with Stage B instead of following it.
        let (rows, owners) =
            tokio::join!(state.db.fetch_all(&sql, &binds), account_owner_ids(&state));
        (rows.map_err(internal_error)?, owners.unwrap_or_default())
    };
    // One avatar-history query for the whole page instead of one per result.
    let mut seen_pairs: HashSet<(i64, i64)> = HashSet::new();
    for row in &rows {
        if value_i64(row, "chat_avatar_photo_id").is_none() {
            seen_pairs.insert((
                value_i64(row, "account_id").unwrap_or(1),
                value_i64(row, "chat_id").unwrap_or(0),
            ));
        }
    }
    let seen_removed =
        avatar_seen_removed_pairs(&state, &seen_pairs.into_iter().collect::<Vec<_>>()).await;
    let mut avatar_cache = AvatarPathCache::default();
    let mut results = Vec::new();
    for row in &rows {
        let matched_in = if value_i64(row, "via_transcript").unwrap_or(1) == 0 {
            "message"
        } else {
            "transcript"
        };
        let chat_photo_id = value_i64(row, "chat_avatar_photo_id");
        let account_id = value_i64(row, "account_id").unwrap_or(1);
        let chat_id = value_i64(row, "chat_id").unwrap_or(0);
        let seen_removed_here = chat_photo_id.is_none()
            && seen_removed
                .get(&(account_id, chat_id))
                .copied()
                .unwrap_or(false);
        let avatar_url = chat_avatar_url_cached(
            &state,
            &mut avatar_cache,
            Some(chat_id),
            value_str(row, "chat_type"),
            value_str(row, "chat_ref"),
            chat_photo_id,
            seen_removed_here,
        );
        let sender_account_id = value_i64(row, "sender_id").and_then(|id| owners.get(&id).copied());
        results.push(json!({
            "id": row.get("id").cloned().unwrap_or(Value::Null),
            "date": row.get("date").cloned().unwrap_or(Value::Null),
            "text": row.get("text").cloned().unwrap_or(Value::Null),
            "sender_name": row.get("sender_name").cloned().unwrap_or(Value::Null),
            "sender_account_id": sender_account_id.map(Value::from).unwrap_or(Value::Null),
            "is_deleted": value_bool(row, "is_deleted"),
            "topic_title": row.get("topic_title").cloned().unwrap_or(Value::Null),
            "matched_in": matched_in,
            "chat": {
                "ref": row.get("chat_ref").cloned().unwrap_or(Value::Null),
                "title": row.get("chat_title").cloned().unwrap_or(Value::Null),
                "first_name": row.get("chat_first_name").cloned().unwrap_or(Value::Null),
                "last_name": row.get("chat_last_name").cloned().unwrap_or(Value::Null),
                "username": row.get("chat_username").cloned().unwrap_or(Value::Null),
                "type": row.get("chat_type").cloned().unwrap_or(Value::Null),
                "is_forum": value_bool(row, "chat_is_forum"),
                "account_deleted_at": row.get("chat_account_deleted_at").cloned().unwrap_or(Value::Null),
                "avatar_url": avatar_url.map(Value::String).unwrap_or(Value::Null),
            },
        }));
    }
    mask_unentitled_sender_accounts(&state, &user, &mut results).await;
    let shown = results.len() as i64;
    let has_more = if counting {
        offset + shown < total
    } else {
        saw_extra
    };
    Ok(Json(json!({
        "query": q,
        "limit": limit,
        "offset": offset,
        "has_more": has_more,
        "indexed": true,
        "total": if counting { json!(total) } else { Value::Null },
        "total_capped": if counting { json!(total >= 10000) } else { Value::Null },
        "results": results,
    }))
    .into_response())
}

// ---------------------------------------------------------------------------
// Tags
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct TagQuery {
    pub scope: Option<String>,
    pub chat_ref: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

pub async fn tag(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath(tag_value): AxumPath<String>,
    Query(query): Query<TagQuery>,
) -> ApiResult {
    if !tag_is_valid(&tag_value) {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Not a recognizable #hashtag or $cashtag",
        ));
    }
    let scope_name = parse_scope_bool(query.scope.as_deref().unwrap_or("all"))
        .ok_or_else(|| json_error(StatusCode::BAD_REQUEST, "Invalid scope"))?;
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let offset = query.offset.unwrap_or(0).max(0);
    let chat = if scope_name == "chat" {
        let Some(chat_ref) = query.chat_ref.as_deref().filter(|value| !value.is_empty()) else {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "scope=chat requires chat_ref",
            ));
        };
        Some(
            state
                .resolve_chat(chat_ref, &user)
                .await
                .ok_or_else(|| missing("Chat not found"))?,
        )
    } else {
        None
    };
    let case_insensitive = tag_value.starts_with('#');
    let pattern = like_pattern(&tag_value);
    let mut clauses = vec!["m.text IS NOT NULL".to_string()];
    let mut binds: Vec<Bind> = Vec::new();
    if case_insensitive {
        clauses.push("LOWER(m.text) LIKE LOWER(?) ESCAPE '\\'".to_string());
    } else {
        clauses.push("m.text LIKE ? ESCAPE '\\'".to_string());
    }
    binds.push(Bind::text(&pattern));
    if let Some(chat) = &chat {
        clauses.push("m.chat_id = ?".to_string());
        binds.push(Bind::I64(chat.chat_id));
        clauses.push("m.account_id = ?".to_string());
        binds.push(Bind::I64(chat.account_id));
    }
    if scope_name == "mine" {
        clauses.push("m.is_outgoing = 1".to_string());
    }
    let scope = user.scope(&state.cfg);
    let (predicates, mut scope_binds) = scope.sql_predicates("c");
    if !predicates.is_empty() {
        clauses.push(format!("1=1{predicates}"));
    }
    binds.append(&mut scope_binds);
    if chat.is_none() {
        let (fold, mut fold_binds) = fold_predicate(&scope, "c");
        clauses.push(fold);
        binds.append(&mut fold_binds);
    }
    let sql = format!(
        "SELECT m.id, m.date, m.text, m.reply_to_top_id, m.is_outgoing, m.sender_name, \
                m.sender_id, m.account_id, m.chat_id, c.ref AS chat_ref, c.title AS chat_title, \
                c.first_name AS chat_first_name, c.last_name AS chat_last_name, c.type AS chat_type \
         FROM messages m JOIN chats c ON c.account_id = m.account_id AND c.id = m.chat_id \
         WHERE {} ORDER BY m.date DESC, m.account_id DESC, m.chat_id DESC, m.id DESC LIMIT 3000",
        clauses.join(" AND ")
    );
    let rows = state
        .db
        .fetch_all(&sql, &binds)
        .await
        .map_err(internal_error)?;
    let scanned = rows.len();
    let exhausted = scanned < 3000;
    let owners = account_owner_ids(&state).await.unwrap_or_default();
    let mut matched: Vec<Value> = Vec::new();
    for row in rows {
        let text = value_str(&row, "text").unwrap_or("");
        if !tag_boundary_matches(text, &tag_value, case_insensitive) {
            continue;
        }
        let title = value_str(&row, "chat_title")
            .filter(|value| !value.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                let joined = format!(
                    "{} {}",
                    value_str(&row, "chat_first_name").unwrap_or(""),
                    value_str(&row, "chat_last_name").unwrap_or("")
                );
                let trimmed = joined.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            })
            .unwrap_or_else(|| "Unknown".to_string());
        let sender_account_id =
            value_i64(&row, "sender_id").and_then(|id| owners.get(&id).copied());
        matched.push(json!({
            "id": row.get("id").cloned().unwrap_or(Value::Null),
            "date": row.get("date").cloned().unwrap_or(Value::Null),
            "text": row.get("text").cloned().unwrap_or(Value::Null),
            "reply_to_top_id": row.get("reply_to_top_id").cloned().unwrap_or(Value::Null),
            "is_outgoing": value_i64(&row, "is_outgoing").unwrap_or(0),
            "sender_name": row.get("sender_name").cloned().unwrap_or(Value::Null),
            "sender_account_id": sender_account_id.map(Value::from).unwrap_or(Value::Null),
            "chat_ref": row.get("chat_ref").cloned().unwrap_or(Value::Null),
            "chat_title": title,
            "chat_type": row.get("chat_type").cloned().unwrap_or(Value::Null),
        }));
    }
    let counting = offset == 0;
    let total = if counting {
        Some(matched.len() as i64)
    } else {
        None
    };
    let total_capped = if counting { Some(!exhausted) } else { None };
    let page: Vec<Value> = matched
        .iter()
        .skip(offset as usize)
        .take(limit as usize)
        .cloned()
        .collect();
    let has_more = matched.len() as i64 > offset + limit;
    let truncated = !exhausted && scanned >= 3000 && (matched.len() as i64) <= offset + limit;
    let mut page = page;
    mask_unentitled_sender_accounts(&state, &user, &mut page).await;
    Ok(Json(json!({
        "results": page,
        "has_more": has_more,
        "truncated": truncated,
        "total": total,
        "total_capped": total_capped,
        "tag": tag_value,
    }))
    .into_response())
}

// ---------------------------------------------------------------------------
// Changes feed
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct ChangesQuery {
    pub since: Option<String>,
    pub before: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<i64>,
    pub chat_ref: Option<String>,
    pub reactions: Option<String>,
}

#[derive(Debug, Clone)]
struct ChangesCursor {
    date: NaiveDateTime,
    kind: String,
    keys: Vec<i64>,
}

const CHANGES_CURSOR_AAD: &[u8] = b"telegram-archive/changes-cursor/v1";

fn encode_changes_cursor(key: &[u8; 32], date: &str, kind: &str, keys: &[i64]) -> String {
    use aes_gcm::aead::{Aead, KeyInit, Payload};
    use base64::Engine;
    use rand::Rng;
    let payload = json!([date, kind, keys]);
    let plain = serde_json::to_vec(&payload).unwrap_or_default();
    let cipher = aes_gcm::Aes256Gcm::new_from_slice(key).expect("32-byte key");
    let nonce_bytes: [u8; 12] = rand::rng().random();
    let nonce = aes_gcm::Nonce::from_slice(&nonce_bytes);
    let sealed = cipher.encrypt(
        nonce,
        Payload {
            msg: &plain,
            aad: CHANGES_CURSOR_AAD,
        },
    );
    match sealed {
        Ok(ciphertext) => {
            let mut bytes = Vec::with_capacity(12 + ciphertext.len());
            bytes.extend_from_slice(&nonce_bytes);
            bytes.extend_from_slice(&ciphertext);
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
        }
        Err(_) => String::new(),
    }
}

fn decode_changes_cursor(key: &[u8; 32], cursor: &str) -> Option<ChangesCursor> {
    use aes_gcm::aead::{Aead, KeyInit, Payload};
    use base64::Engine;
    let sealed = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor.as_bytes())
        .ok()?;
    if sealed.len() < 12 + 16 {
        return None;
    }
    let (nonce_bytes, ciphertext) = sealed.split_at(12);
    let cipher = aes_gcm::Aes256Gcm::new_from_slice(key).ok()?;
    let nonce = aes_gcm::Nonce::from_slice(nonce_bytes);
    let plain = cipher
        .decrypt(
            nonce,
            Payload {
                msg: ciphertext,
                aad: CHANGES_CURSOR_AAD,
            },
        )
        .ok()?;
    let value: Value = serde_json::from_slice(&plain).ok()?;
    let items = value.as_array()?;
    if items.len() != 3 {
        return None;
    }
    let date = crate::util::parse_naive(items[0].as_str()?)?;
    let kind = items[1].as_str()?.to_string();
    if !CHANGE_KIND_ORDER.contains(&kind.as_str()) {
        return None;
    }
    let keys: Vec<i64> = items[2]
        .as_array()?
        .iter()
        .map(Value::as_i64)
        .collect::<Option<Vec<_>>>()?;
    let expected = match kind.as_str() {
        "deleted" | "transcript" => 3,
        _ => 1,
    };
    if keys.len() != expected {
        return None;
    }
    Some(ChangesCursor { date, kind, keys })
}

fn changes_after_clause(
    kind: &str,
    date_col: &str,
    key_cols: &[&str],
    cursor: &ChangesCursor,
) -> (String, Vec<Bind>) {
    let rank = CHANGE_KIND_ORDER
        .iter()
        .position(|value| *value == kind)
        .unwrap_or(0) as i64;
    let cursor_rank = CHANGE_KIND_ORDER
        .iter()
        .position(|value| *value == cursor.kind)
        .unwrap_or(0) as i64;
    if rank < cursor_rank {
        return (format!("{date_col} < ?"), vec![Bind::Date(cursor.date)]);
    }
    if rank > cursor_rank {
        return (format!("{date_col} <= ?"), vec![Bind::Date(cursor.date)]);
    }
    let mut alternatives: Vec<String> = Vec::new();
    let mut key_binds: Vec<Bind> = Vec::new();
    for (index, (column, cursor_key)) in key_cols.iter().zip(cursor.keys.iter()).enumerate() {
        let mut parts: Vec<String> = Vec::new();
        for (earlier_column, earlier_key) in key_cols.iter().zip(cursor.keys.iter()).take(index) {
            parts.push(format!("{earlier_column} = ?"));
            key_binds.push(Bind::I64(*earlier_key));
        }
        parts.push(format!("{column} < ?"));
        key_binds.push(Bind::I64(*cursor_key));
        alternatives.push(format!("({})", parts.join(" AND ")));
    }
    let sql = format!(
        "({date_col} <= ? AND ({date_col} < ? OR ({date_col} = ? AND ({}))))",
        alternatives.join(" OR ")
    );
    let mut binds = vec![
        Bind::Date(cursor.date),
        Bind::Date(cursor.date),
        Bind::Date(cursor.date),
    ];
    binds.extend(key_binds);
    (sql, binds)
}

/// Null-safe equality between two SQL expressions, on either engine.
fn changes_same_value(left: &str, right: &str, backend: Backend) -> String {
    match backend {
        Backend::Sqlite => format!("{left} IS {right}"),
        Backend::Postgres => format!("{left} IS NOT DISTINCT FROM {right}"),
    }
}

/// Absolute seconds between two timestamp expressions, on either engine.
fn changes_seconds_apart(first: &str, second: &str, backend: Backend) -> String {
    match backend {
        Backend::Sqlite => format!("abs(julianday({first}) - julianday({second})) * 86400"),
        Backend::Postgres => format!("abs(extract(epoch from {first} - {second}))"),
    }
}

/// A WHERE fragment that hides an event a lower entitled account already holds.
///
/// The changes feed's twin of the chat list's fold: for a non-private chat the
/// same real event lives in every account's copy, so it is listed once, under
/// the LOWEST entitled account that carries that exact event. A private chat is
/// exempt because its `chats.id` is the other party's user id, so equal
/// (chat id, message id) pairs name different conversations. Grants are
/// re-applied to the lower chat, so nothing is hidden behind a copy the
/// principal cannot see.
fn changes_event_not_already_listed(
    scope: &ChatScope,
    outer_chat: &str,
    lower_chat: &str,
    from_sql: &str,
    event_match: &[String],
    match_binds: Vec<Bind>,
) -> (String, Vec<Bind>) {
    let (scope_predicates, scope_binds) = scope.sql_predicates(lower_chat);
    let mut conditions: Vec<String> = vec![format!("{lower_chat}.type <> 'private'")];
    conditions.extend(event_match.iter().cloned());
    let mut sql = format!(
        "({outer_chat}.type = 'private' OR NOT EXISTS (SELECT 1 FROM {from_sql} WHERE {}",
        conditions.join(" AND ")
    );
    sql.push_str(&scope_predicates);
    sql.push_str("))");
    // The match predicate binds are textually before the scope predicates, so
    // they ride first in the fragment's bind list.
    let mut binds = match_binds;
    binds.extend(scope_binds);
    (sql, binds)
}

pub async fn changes(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(query): Query<ChangesQuery>,
) -> ApiResult {
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let cursor_key = state.changes_cursor_key().await.map_err(internal_error)?;
    let since = match query.since.as_deref().filter(|value| !value.is_empty()) {
        Some(value) => match crate::util::parse_naive(value) {
            Some(date) => Some(date),
            None => {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "Invalid since date. Use ISO 8601.",
                ));
            }
        },
        None => None,
    };
    let before = match query.before.as_deref().filter(|value| !value.is_empty()) {
        Some(value) => match crate::util::parse_naive(value) {
            Some(date) => Some(date),
            None => {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "Invalid before date. Use ISO 8601.",
                ));
            }
        },
        None => None,
    };
    let cursor = match query.cursor.as_deref().filter(|value| !value.is_empty()) {
        Some(value) => Some(decode_changes_cursor(&cursor_key, value).ok_or_else(|| {
            json_error(
                StatusCode::BAD_REQUEST,
                "Invalid cursor. Pass next_cursor back as it came.",
            )
        })?),
        None => None,
    };
    let chat = match query.chat_ref.as_deref().filter(|value| !value.is_empty()) {
        Some(chat_ref) => Some(
            state
                .resolve_chat(chat_ref, &user)
                .await
                .ok_or_else(|| missing("Chat not found"))?,
        ),
        None => None,
    };
    let scope = user.scope(&state.cfg);
    let with_transcripts = !user.no_download;
    let with_reactions = bool_query(query.reactions.as_ref());

    let mut collected: Vec<(String, i64, Vec<i64>, Value)> = Vec::new();
    let mut streams: Vec<(String, String, Vec<&'static str>)> = vec![
        (
            "deleted".to_string(),
            "m.deleted_at".to_string(),
            vec!["m.account_id", "m.chat_id", "m.id"],
        ),
        (
            "edited".to_string(),
            "v.captured_at".to_string(),
            vec!["v.id"],
        ),
        (
            "transcript".to_string(),
            "mt.completed_at".to_string(),
            vec!["mt.id", "m.chat_id", "m.id"],
        ),
        (
            "reaction".to_string(),
            "rh.observed_at".to_string(),
            vec!["rh.id"],
        ),
    ];
    if !with_transcripts {
        streams.retain(|(kind, _, _)| kind.as_str() != "transcript");
    }
    if !with_reactions {
        streams.retain(|(kind, _, _)| kind.as_str() != "reaction");
    }

    for (kind, date_col, key_cols) in &streams {
        let mut clauses: Vec<String> = Vec::new();
        let mut binds: Vec<Bind> = Vec::new();
        let (from_sql, base_clauses) = match kind.as_str() {
            "deleted" => (
                "messages m JOIN chats c ON c.account_id = m.account_id AND c.id = m.chat_id".to_string(),
                vec!["m.is_deleted = 1", "m.deleted_at IS NOT NULL"],
            ),
            "edited" => (
                "message_versions v JOIN messages m ON m.account_id = v.account_id \
                 AND m.chat_id = v.chat_id AND m.id = v.message_id \
                 JOIN chats c ON c.account_id = v.account_id AND c.id = v.chat_id".to_string(),
                Vec::new(),
            ),
            "transcript" => (
                "media_transcripts mt JOIN (\
                   SELECT account_id, id AS media_id, chat_id, message_id FROM media \
                   UNION ALL SELECT account_id, media_id, chat_id, message_id FROM media_versions) mo \
                   ON mo.account_id = mt.account_id AND mo.media_id = mt.media_id \
                 JOIN messages m ON m.account_id = mo.account_id AND m.chat_id = mo.chat_id AND m.id = mo.message_id \
                 JOIN chats c ON c.account_id = m.account_id AND c.id = m.chat_id".to_string(),
                vec!["mt.status = 'done'", "mt.completed_at IS NOT NULL"],
            ),
            _ => (
                "reaction_history rh JOIN messages m ON m.account_id = rh.account_id \
                 AND m.chat_id = rh.chat_id AND m.id = rh.message_id \
                 JOIN chats c ON c.account_id = rh.account_id AND c.id = rh.chat_id".to_string(),
                vec!["rh.count < rh.previous_count"],
            ),
        };
        for clause in base_clauses {
            clauses.push(clause.to_string());
        }
        if let Some(since) = since {
            clauses.push(format!("{date_col} >= ?"));
            binds.push(Bind::Date(since));
        }
        if let Some(before) = before {
            clauses.push(format!("{date_col} < ?"));
            binds.push(Bind::Date(before));
        }
        if let Some(cursor) = &cursor {
            let (clause, after_binds) = changes_after_clause(kind, date_col, key_cols, cursor);
            clauses.push(clause);
            binds.extend(after_binds);
        }
        let (predicates, mut scope_binds) = scope.sql_predicates("c");
        if !predicates.is_empty() {
            clauses.push(format!("1=1{predicates}"));
        }
        binds.append(&mut scope_binds);
        if let Some(chat) = &chat {
            clauses.push("m.chat_id = ?".to_string());
            binds.push(Bind::I64(chat.chat_id));
            if chat.kind.as_deref() == Some(PRIVATE_CHAT_TYPE) {
                clauses.push("m.account_id = ?".to_string());
                binds.push(Bind::I64(chat.account_id));
            }
        }
        // One row per EVENT, not per chat copy. Both accounts' listeners see the
        // same deletion in a channel they both hold, so both archive it and the
        // feed would list it twice. The duplicate subquery names the lower copy
        // of the SAME event; the cursor is deliberately absent, so a lower copy
        // already listed on an earlier page never brings the event back, while
        // `since`/`before` ride in so an event whose other copy fell outside
        // this page's window is not dropped from the page.
        let backend = state.db.backend;
        let (duplicate_sql, duplicate_binds) = match kind.as_str() {
            "deleted" => {
                let mut event_match = vec![
                    "m2.chat_id = m.chat_id".to_string(),
                    "m2.id = m.id".to_string(),
                    "m2.account_id < m.account_id".to_string(),
                    "m2.is_deleted = 1".to_string(),
                    "m2.deleted_at IS NOT NULL".to_string(),
                ];
                let mut match_binds = Vec::new();
                if let Some(since) = since {
                    event_match.push("m2.deleted_at >= ?".to_string());
                    match_binds.push(Bind::Date(since));
                }
                if let Some(before) = before {
                    event_match.push("m2.deleted_at < ?".to_string());
                    match_binds.push(Bind::Date(before));
                }
                changes_event_not_already_listed(
                    &scope,
                    "c",
                    "c2",
                    "messages m2 JOIN chats c2 ON c2.account_id = m2.account_id AND c2.id = m2.chat_id",
                    &event_match,
                    match_binds,
                )
            }
            "edited" => {
                let mut event_match = vec![
                    "v2.chat_id = v.chat_id".to_string(),
                    "v2.message_id = v.message_id".to_string(),
                    "v2.account_id < v.account_id".to_string(),
                    // The superseded text IS the revision's identity.
                    changes_same_value("v2.text", "v.text", backend),
                ];
                let mut match_binds = Vec::new();
                if let Some(since) = since {
                    event_match.push("v2.captured_at >= ?".to_string());
                    match_binds.push(Bind::Date(since));
                }
                if let Some(before) = before {
                    event_match.push("v2.captured_at < ?".to_string());
                    match_binds.push(Bind::Date(before));
                }
                changes_event_not_already_listed(
                    &scope,
                    "c",
                    "c2",
                    "message_versions v2 JOIN chats c2 ON c2.account_id = v2.account_id AND c2.id = v2.chat_id",
                    &event_match,
                    match_binds,
                )
            }
            "transcript" => {
                let mut transcript_match = vec![
                    "mt2.account_id = m2.account_id".to_string(),
                    "mt2.media_id = m2.id".to_string(),
                    "mt2.status = 'done'".to_string(),
                    "mt2.completed_at IS NOT NULL".to_string(),
                    // The text names the result the way old text names an edit.
                    changes_same_value("mt2.text", "mt.text", backend),
                ];
                let mut match_binds = Vec::new();
                if let Some(since) = since {
                    transcript_match.push("mt2.completed_at >= ?".to_string());
                    match_binds.push(Bind::Date(since));
                }
                if let Some(before) = before {
                    transcript_match.push("mt2.completed_at < ?".to_string());
                    match_binds.push(Bind::Date(before));
                }
                // Correlated by name: the EXISTS sits below the media row whose
                // text it compares, so it must reach both `mt` and `m2`.
                let event_match = vec![
                    "m2.chat_id = m.chat_id".to_string(),
                    "m2.message_id = m.id".to_string(),
                    "m2.account_id < m.account_id".to_string(),
                    format!(
                        "EXISTS (SELECT 1 FROM media_transcripts mt2 WHERE {})",
                        transcript_match.join(" AND ")
                    ),
                ];
                changes_event_not_already_listed(
                    &scope,
                    "c",
                    "c2",
                    "media m2 JOIN chats c2 ON c2.account_id = m2.account_id AND c2.id = m2.chat_id",
                    &event_match,
                    match_binds,
                )
            }
            _ => {
                let mut event_match = vec![
                    "rh2.chat_id = rh.chat_id".to_string(),
                    "rh2.message_id = rh.message_id".to_string(),
                    "rh2.account_id < rh.account_id".to_string(),
                    "rh2.emoji = rh.emoji".to_string(),
                    "rh2.count = rh.count".to_string(),
                    "rh2.previous_count = rh.previous_count".to_string(),
                    // Each listener notices the drop on its own clock, so the
                    // same counts a little apart are one event; far apart they
                    // are two.
                    format!(
                        "{} <= 900",
                        changes_seconds_apart("rh2.observed_at", "rh.observed_at", backend)
                    ),
                ];
                let mut match_binds = Vec::new();
                if let Some(since) = since {
                    event_match.push("rh2.observed_at >= ?".to_string());
                    match_binds.push(Bind::Date(since));
                }
                if let Some(before) = before {
                    event_match.push("rh2.observed_at < ?".to_string());
                    match_binds.push(Bind::Date(before));
                }
                changes_event_not_already_listed(
                    &scope,
                    "c",
                    "c2",
                    "reaction_history rh2 JOIN chats c2 ON c2.account_id = rh2.account_id AND c2.id = rh2.chat_id",
                    &event_match,
                    match_binds,
                )
            }
        };
        clauses.push(duplicate_sql);
        binds.extend(duplicate_binds);
        let order = format!(
            "{date_col} DESC, {}",
            key_cols
                .iter()
                .map(|col| format!("{col} DESC"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let select = match kind.as_str() {
            "deleted" => format!(
                "SELECT m.id AS message_id, m.deleted_at AS date, m.account_id AS k0, m.chat_id AS k1, m.id AS k2, \
                        m.text, m.sender_name, c.ref, c.title, c.first_name, c.last_name, c.username, c.type AS chat_type \
                 FROM {from_sql}"
            ),
            "edited" => format!(
                "SELECT v.message_id, v.captured_at AS date, v.id AS k0, v.text AS old_text, m.text AS new_text, \
                        m.sender_name, c.ref, c.title, c.first_name, c.last_name, c.username, c.type AS chat_type \
                 FROM {from_sql}"
            ),
            "transcript" => format!(
                "SELECT m.id AS message_id, mt.completed_at AS date, mt.id AS k0, m.chat_id AS k1, m.id AS k2, \
                        mt.text, mt.language, m.sender_name, c.ref, c.title, c.first_name, c.last_name, c.username, \
                        c.type AS chat_type \
                 FROM {from_sql}"
            ),
            _ => format!(
                "SELECT rh.message_id, rh.observed_at AS date, rh.id AS k0, rh.emoji, rh.count, rh.previous_count, \
                        m.text, m.sender_name, c.ref, c.title, c.first_name, c.last_name, c.username, c.type AS chat_type \
                 FROM {from_sql}"
            ),
        };
        let where_sql = if clauses.is_empty() {
            "1=1".to_string()
        } else {
            clauses.join(" AND ")
        };
        let sql = format!("{select} WHERE {where_sql} ORDER BY {order} LIMIT ?");
        let mut stream_binds = binds;
        stream_binds.push(Bind::I64(limit));
        let rows = state
            .db
            .fetch_all(&sql, &stream_binds)
            .await
            .map_err(internal_error)?;
        for row in rows {
            let date = value_str(&row, "date").unwrap_or("").to_string();
            let keys: Vec<i64> = key_cols
                .iter()
                .enumerate()
                .map(|(index, _)| value_i64(&row, &format!("k{index}")).unwrap_or(0))
                .collect();
            let chat_title = match row
                .get("title")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                Some(title) => Value::String(title.to_string()),
                None => {
                    let name = format!(
                        "{} {}",
                        value_str(&row, "first_name").unwrap_or(""),
                        value_str(&row, "last_name").unwrap_or("")
                    );
                    let trimmed = name.trim();
                    if trimmed.is_empty() {
                        row.get("username").cloned().unwrap_or(Value::Null)
                    } else {
                        Value::String(trimmed.to_string())
                    }
                }
            };
            let chat_value = json!({
                "ref": row.get("ref").cloned().unwrap_or(Value::Null),
                "title": chat_title,
                "type": row.get("chat_type").cloned().unwrap_or(Value::Null),
            });
            let mut value = Map::new();
            value.insert("kind".into(), Value::String(kind.clone()));
            value.insert("date".into(), Value::String(date.clone()));
            value.insert(
                "cursor".into(),
                Value::String(encode_changes_cursor(&cursor_key, &date, kind, &keys)),
            );
            value.insert("chat".into(), chat_value);
            value.insert(
                "message_id".into(),
                row.get("message_id").cloned().unwrap_or(Value::Null),
            );
            value.insert(
                "sender_name".into(),
                row.get("sender_name").cloned().unwrap_or(Value::Null),
            );
            match kind.as_str() {
                "deleted" => {
                    value.insert(
                        "text".into(),
                        row.get("text").cloned().unwrap_or(Value::Null),
                    );
                }
                "edited" => {
                    value.insert(
                        "old_text".into(),
                        row.get("old_text").cloned().unwrap_or(Value::Null),
                    );
                    value.insert(
                        "new_text".into(),
                        row.get("new_text").cloned().unwrap_or(Value::Null),
                    );
                }
                "transcript" => {
                    value.insert(
                        "text".into(),
                        row.get("text").cloned().unwrap_or(Value::Null),
                    );
                    value.insert(
                        "language".into(),
                        row.get("language").cloned().unwrap_or(Value::Null),
                    );
                }
                _ => {
                    value.insert(
                        "text".into(),
                        row.get("text").cloned().unwrap_or(Value::Null),
                    );
                    value.insert(
                        "emoji".into(),
                        row.get("emoji").cloned().unwrap_or(Value::Null),
                    );
                    let count = value_i64(&row, "count").unwrap_or(0);
                    let previous = value_i64(&row, "previous_count").unwrap_or(0);
                    value.insert("count".into(), json!(previous - count));
                    value.insert("count_before".into(), json!(previous));
                    value.insert("count_after".into(), json!(count));
                }
            }
            let rank = CHANGE_KIND_ORDER
                .iter()
                .position(|v| *v == kind.as_str())
                .unwrap_or(0) as i64;
            collected.push((date, -rank, keys, Value::Object(value)));
        }
    }
    collected.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let full_page = collected.len() >= limit as usize;
    let changes_values: Vec<Value> = collected
        .into_iter()
        .take(limit as usize)
        .map(|(_, _, _, value)| value)
        .collect();
    let next_cursor = if full_page {
        changes_values
            .last()
            .and_then(|value| value.get("cursor"))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let next_before = if full_page {
        changes_values
            .last()
            .and_then(|value| value.get("date"))
            .cloned()
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let mut response = Json(json!({
        "changes": changes_values,
        "next_cursor": next_cursor,
        "next_before": next_before,
    }))
    .into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok(response)
}

// ---------------------------------------------------------------------------
// Message versions / avatars / topics
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct VersionsQuery {
    pub limit: Option<i64>,
}

pub async fn message_versions(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath((chat_ref, message_id)): AxumPath<(String, i64)>,
    Query(query): Query<VersionsQuery>,
) -> ApiResult {
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let rows = state
        .db
        .fetch_all(
            "SELECT chat_id, message_id, text, date, captured_at, source, entities, rich_message \
             FROM message_versions WHERE chat_id = ? AND message_id = ? AND account_id = ? \
             ORDER BY date DESC, id DESC LIMIT ?",
            &[
                Bind::I64(chat.chat_id),
                Bind::I64(message_id),
                Bind::I64(chat.account_id),
                Bind::I64(limit),
            ],
        )
        .await
        .map_err(internal_error)?;
    let mut versions: Vec<Value> = rows
        .iter()
        .map(|row| {
            let entities = match parse_json_value(value_str(row, "entities")) {
                Value::Array(items) if !items.is_empty() => Value::Array(items),
                _ => Value::Null,
            };
            let rich_message = match parse_json_value(value_str(row, "rich_message")) {
                Value::Object(map) if !map.is_empty() => Value::Object(map),
                _ => Value::Null,
            };
            json!({
                "chat_id": row.get("chat_id").cloned().unwrap_or(Value::Null),
                "message_id": row.get("message_id").cloned().unwrap_or(Value::Null),
                "text": Value::String(value_str(row, "text").unwrap_or("").to_string()),
                "date": row.get("date").cloned().unwrap_or(Value::Null),
                "captured_at": row.get("captured_at").cloned().unwrap_or(Value::Null),
                "source": row.get("source").cloned().unwrap_or(Value::Null),
                "entities": entities,
                "rich_message": rich_message,
            })
        })
        .collect();
    let media_rows = state
        .db
        .fetch_all(
            "SELECT id, type, file_name, file_path, file_size, mime_type, width, height, duration, \
                    downloaded, skip_reason, first_seen, date, captured_at, source \
             FROM media_versions WHERE chat_id = ? AND message_id = ? AND account_id = ? ORDER BY id ASC",
            &[Bind::I64(chat.chat_id), Bind::I64(message_id), Bind::I64(chat.account_id)],
        )
        .await
        .map_err(internal_error)?;
    if !media_rows.is_empty() {
        let mut numbers: Vec<i64> = (1..=media_rows.len() as i64).collect();
        let mut ordered = media_rows.clone();
        ordered.sort_by(|a, b| {
            let a_date = value_str(a, "date").unwrap_or("");
            let b_date = value_str(b, "date").unwrap_or("");
            a_date.cmp(b_date).then_with(|| {
                value_i64(a, "id")
                    .unwrap_or(0)
                    .cmp(&value_i64(b, "id").unwrap_or(0))
            })
        });
        ordered.sort_by(|a, b| {
            let a_date = value_str(a, "date").unwrap_or("");
            let b_date = value_str(b, "date").unwrap_or("");
            b_date.cmp(a_date).then_with(|| {
                value_i64(b, "id")
                    .unwrap_or(0)
                    .cmp(&value_i64(a, "id").unwrap_or(0))
            })
        });
        if ordered.len() > limit as usize {
            ordered.truncate(limit as usize);
        }
        let mut by_date: HashMap<String, usize> = HashMap::new();
        for (index, version) in versions.iter().enumerate() {
            if let Some(date) = value_str(version, "date") {
                by_date.insert(date.to_string(), index);
            }
        }
        for (position, media_row) in ordered.iter().enumerate() {
            let number = numbers
                .get(position)
                .copied()
                .unwrap_or((position + 1) as i64);
            let date = value_str(media_row, "date").unwrap_or("").to_string();
            let media_value = json!({
                "id": media_row.get("id").cloned().unwrap_or(Value::Null),
                "type": media_row.get("type").cloned().unwrap_or(Value::Null),
                "file_name": media_row.get("file_name").cloned().unwrap_or(Value::Null),
                "file_path": media_row.get("file_path").cloned().unwrap_or(Value::Null),
                "file_size": media_row.get("file_size").cloned().unwrap_or(Value::Null),
                "mime_type": media_row.get("mime_type").cloned().unwrap_or(Value::Null),
                "width": media_row.get("width").cloned().unwrap_or(Value::Null),
                "height": media_row.get("height").cloned().unwrap_or(Value::Null),
                "duration": media_row.get("duration").cloned().unwrap_or(Value::Null),
                "downloaded": value_bool(media_row, "downloaded"),
                "skip_reason": media_row.get("skip_reason").cloned().unwrap_or(Value::Null),
                "first_seen": media_row.get("first_seen").cloned().unwrap_or(Value::Null),
                "date": media_row.get("date").cloned().unwrap_or(Value::Null),
                "captured_at": media_row.get("captured_at").cloned().unwrap_or(Value::Null),
                "source": media_row.get("source").cloned().unwrap_or(Value::Null),
                "number": number,
            });
            if let Some(index) = by_date.get(&date).copied() {
                if let Some(object) = versions[index].as_object_mut() {
                    let media = object
                        .entry("media".to_string())
                        .or_insert_with(|| json!([]));
                    if let Some(items) = media.as_array_mut() {
                        items.push(media_value);
                    }
                }
            } else {
                let version = json!({
                    "chat_id": chat.chat_id,
                    "message_id": message_id,
                    "text": Value::Null,
                    "date": media_row.get("date").cloned().unwrap_or(Value::Null),
                    "captured_at": media_row.get("captured_at").cloned().unwrap_or(Value::Null),
                    "source": media_row.get("source").cloned().unwrap_or(Value::Null),
                    "entities": Value::Null,
                    "rich_message": Value::Null,
                    "media_only": true,
                    "media": [media_value],
                });
                by_date.insert(date, versions.len());
                versions.push(version);
            }
        }
        versions.sort_by(|a, b| {
            value_str(b, "date")
                .unwrap_or("")
                .cmp(value_str(a, "date").unwrap_or(""))
        });
        versions.truncate(limit as usize);
        let _ = numbers.drain(..);
    }
    for version in &mut versions {
        if let Some(entities) = version.get_mut("entities") {
            string_document_ids(entities);
        }
        if let Some(media_items) = version.get_mut("media").and_then(Value::as_array_mut) {
            for media in media_items {
                let Some(object) = media.as_object_mut() else {
                    continue;
                };
                let has_file = object
                    .remove("file_path")
                    .map(|value| value.as_str().map(|v| !v.is_empty()).unwrap_or(false))
                    .unwrap_or(false)
                    && object
                        .get("downloaded")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                object.remove("id");
                let number = object.remove("number").and_then(|value| value.as_i64());
                let media_key = number.map(|number| format!("{message_id}_v{number}"));
                if user.no_download {
                    object.insert("url".to_string(), Value::Null);
                    object.insert("downloaded".to_string(), Value::Bool(false));
                    object.insert("no_download".to_string(), Value::Bool(true));
                } else if has_file {
                    if let Some(key) = media_key {
                        object.insert(
                            "url".to_string(),
                            Value::String(format!(
                                "/media/{}/{}",
                                chat.reference,
                                encode_media_key(&key)
                            )),
                        );
                    } else {
                        object.insert("url".to_string(), Value::Null);
                    }
                } else {
                    object.insert("url".to_string(), Value::Null);
                }
            }
        }
    }
    Ok(Json(versions).into_response())
}

pub async fn avatars(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath(chat_ref): AxumPath<String>,
) -> ApiResult {
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let rows = state
        .db
        .fetch_all(
            "SELECT photo_id, seen_at FROM avatar_history WHERE account_id = ? AND chat_id = ? \
             ORDER BY seen_at DESC, id DESC",
            &[Bind::I64(chat.account_id), Bind::I64(chat.chat_id)],
        )
        .await
        .map_err(internal_error)?;
    let mut entries = Vec::new();
    for row in rows {
        let photo_id = row.get("photo_id").and_then(Value::as_i64);
        let available = photo_id
            .and_then(|photo_id| {
                exact_avatar_path(
                    &state,
                    chat.chat_id,
                    chat.kind.as_deref().unwrap_or(PRIVATE_CHAT_TYPE),
                    photo_id,
                )
            })
            .is_some();
        entries.push(json!({
            "photo_id": photo_id,
            "seen_at": row.get("seen_at").cloned().unwrap_or(Value::Null),
            "url": photo_id.map(|photo_id| format!("/media/avatar/{}?photo_id={photo_id}", chat.reference)),
            "available": available,
        }));
    }
    Ok(Json(entries).into_response())
}

pub async fn topics(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath(chat_ref): AxumPath<String>,
) -> ApiResult {
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let message_rows = state
        .db
        .fetch_all(
            "SELECT reply_to_top_id, count(*) AS message_count, max(date) AS last_message_date \
             FROM messages WHERE chat_id = ? AND account_id = ? GROUP BY reply_to_top_id",
            &[Bind::I64(chat.chat_id), Bind::I64(chat.account_id)],
        )
        .await
        .map_err(internal_error)?;
    let mut message_counts: HashMap<i64, i64> = HashMap::new();
    let mut last_dates: HashMap<i64, String> = HashMap::new();
    for row in message_rows {
        let key = value_i64(&row, "reply_to_top_id").unwrap_or(1);
        let count = value_i64(&row, "message_count").unwrap_or(0);
        *message_counts.entry(key).or_insert(0) += count;
        if let Some(date) = value_str(&row, "last_message_date") {
            match last_dates.get(&key) {
                Some(old) if old.as_str() >= date => {}
                _ => {
                    last_dates.insert(key, date.to_string());
                }
            }
        }
    }
    let rows = state
        .db
        .fetch_all(
            "SELECT id, chat_id, title, icon_color, icon_emoji_id, icon_emoji, is_closed, \
                    is_pinned, is_hidden, date FROM forum_topics \
             WHERE chat_id = ? AND account_id = ?",
            &[Bind::I64(chat.chat_id), Bind::I64(chat.account_id)],
        )
        .await
        .map_err(internal_error)?;
    let mut topics: Vec<Value> = rows
        .iter()
        .map(|row| {
            let id = value_i64(row, "id").unwrap_or(0);
            json!({
                "id": id,
                "chat_id": row.get("chat_id").cloned().unwrap_or(Value::Null),
                "title": row.get("title").cloned().unwrap_or(Value::Null),
                "icon_color": row.get("icon_color").cloned().unwrap_or(Value::Null),
                "icon_emoji_id": row.get("icon_emoji_id").cloned().unwrap_or(Value::Null),
                "icon_emoji": row.get("icon_emoji").cloned().unwrap_or(Value::Null),
                "is_closed": row.get("is_closed").cloned().unwrap_or(Value::Null),
                "is_pinned": row.get("is_pinned").cloned().unwrap_or(Value::Null),
                "is_hidden": row.get("is_hidden").cloned().unwrap_or(Value::Null),
                "date": row.get("date").cloned().unwrap_or(Value::Null),
                "message_count": message_counts.get(&id).copied().unwrap_or(0),
                "last_message_date": last_dates.get(&id).cloned().map(Value::String).unwrap_or(Value::Null),
            })
        })
        .collect();
    topics.sort_by(|a, b| {
        let pinned_a = value_i64(a, "is_pinned").unwrap_or(0) != 0;
        let pinned_b = value_i64(b, "is_pinned").unwrap_or(0) != 0;
        let date_a = value_str(a, "last_message_date");
        let date_b = value_str(b, "last_message_date");
        pinned_b
            .cmp(&pinned_a)
            .then_with(|| date_b.is_some().cmp(&date_a.is_some()))
            .then_with(|| date_b.unwrap_or("").cmp(date_a.unwrap_or("")))
    });
    Ok(Json(json!({"topics": topics})).into_response())
}

// ---------------------------------------------------------------------------
// Media gallery / counts
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct MediaQuery {
    pub types: Option<String>,
    pub limit: Option<i64>,
    pub before_id: Option<String>,
    pub after_id: Option<String>,
}

pub async fn media(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath(chat_ref): AxumPath<String>,
    Query(query): Query<MediaQuery>,
) -> ApiResult {
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let before_id = query.before_id.as_deref().unwrap_or("").trim().to_string();
    let after_id = query.after_id.as_deref().unwrap_or("").trim().to_string();
    if !before_id.is_empty() && !after_id.is_empty() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "before_id and after_id are mutually exclusive",
        ));
    }
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let types: Vec<String> = query
        .types
        .as_deref()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
        .collect();
    let forward = !after_id.is_empty();
    let cursor_value = if forward { &after_id } else { &before_id };
    let mut clauses = vec![
        "md.chat_id = ?".to_string(),
        "md.account_id = ?".to_string(),
        "md.downloaded = 1".to_string(),
    ];
    let mut binds: Vec<Bind> = vec![Bind::I64(chat.chat_id), Bind::I64(chat.account_id)];
    if !types.is_empty() {
        let placeholders = vec!["?"; types.len()].join(",");
        clauses.push(format!("md.type IN ({placeholders})"));
        for value in &types {
            binds.push(Bind::text(value.as_str()));
        }
    }
    if !cursor_value.is_empty() {
        let Some((cursor_message_id, cursor_type)) = parse_media_key(cursor_value) else {
            return Ok(Json(json!({"items": [], "has_more": false})).into_response());
        };
        let cursor_row = state
            .db
            .fetch_one(
                "SELECT id, message_id FROM media WHERE chat_id = ? AND account_id = ? \
                 AND message_id = ? AND type = ? ORDER BY id DESC LIMIT 1",
                &[
                    Bind::I64(chat.chat_id),
                    Bind::I64(chat.account_id),
                    Bind::I64(cursor_message_id),
                    Bind::text(cursor_type.as_str()),
                ],
            )
            .await
            .map_err(internal_error)?;
        let Some(cursor_row) = cursor_row else {
            return Ok(Json(json!({"items": [], "has_more": false})).into_response());
        };
        let cursor_media_id = value_str(&cursor_row, "id").unwrap_or("").to_string();
        if forward {
            clauses.push("(md.message_id > ? OR (md.message_id = ? AND md.id > ?))".to_string());
        } else {
            clauses.push("(md.message_id < ? OR (md.message_id = ? AND md.id < ?))".to_string());
        }
        binds.push(Bind::I64(cursor_message_id));
        binds.push(Bind::I64(cursor_message_id));
        binds.push(Bind::text(cursor_media_id.as_str()));
    }
    let order = if forward {
        "md.message_id ASC, md.id ASC"
    } else {
        "md.message_id DESC, md.id DESC"
    };
    let mut page_binds = binds.clone();
    page_binds.push(Bind::I64(limit + 1));
    let sql = format!(
        "SELECT md.id, md.message_id, md.chat_id, md.type, md.file_path, md.file_name, \
                md.file_size, md.mime_type, md.width, md.height, md.duration, \
                m.date AS message_date, m.sender_name, m.text, m.is_deleted, m.deleted_at, \
                u.first_name, u.last_name, u.username \
         FROM media md \
         JOIN messages m ON m.account_id = md.account_id AND m.chat_id = md.chat_id AND m.id = md.message_id \
         LEFT JOIN users u ON u.id = m.sender_id \
         WHERE {} ORDER BY {order} LIMIT ?",
        clauses.join(" AND ")
    );
    let rows = state
        .db
        .fetch_all(&sql, &page_binds)
        .await
        .map_err(internal_error)?;
    let has_more = rows.len() as i64 > limit;
    let mut items: Vec<Value> = rows
        .iter()
        .take(limit as usize)
        .map(|row| {
            json!({
                "id": row.get("id").cloned().unwrap_or(Value::Null),
                "message_id": row.get("message_id").cloned().unwrap_or(Value::Null),
                "chat_id": row.get("chat_id").cloned().unwrap_or(Value::Null),
                "type": row.get("type").cloned().unwrap_or(Value::Null),
                "file_path": row.get("file_path").cloned().unwrap_or(Value::Null),
                "file_name": row.get("file_name").cloned().unwrap_or(Value::Null),
                "file_size": row.get("file_size").cloned().unwrap_or(Value::Null),
                "mime_type": row.get("mime_type").cloned().unwrap_or(Value::Null),
                "width": row.get("width").cloned().unwrap_or(Value::Null),
                "height": row.get("height").cloned().unwrap_or(Value::Null),
                "duration": row.get("duration").cloned().unwrap_or(Value::Null),
                "message_date": row.get("message_date").cloned().unwrap_or(Value::Null),
                "sender_name": resolve_sender_display_name(
                    value_str(row, "sender_name"),
                    value_str(row, "first_name"),
                    value_str(row, "last_name"),
                    value_str(row, "username"),
                ).map(Value::String).unwrap_or(Value::Null),
                "text": value_str(row, "text").unwrap_or(""),
                "is_deleted": value_bool(row, "is_deleted"),
                "deleted_at": row.get("deleted_at").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    if !user.no_download {
        let ids: Vec<String> = items
            .iter()
            .filter_map(|item| value_str(item, "id").map(ToString::to_string))
            .collect();
        let by_media =
            media_routes::list_transcripts_for_media_ids(&state, &ids, chat.account_id, true)
                .await
                .unwrap_or(Value::Object(Map::new()));
        for item in &mut items {
            let Some(object) = item.as_object_mut() else {
                continue;
            };
            let Some(storage_id) = object
                .get("id")
                .and_then(Value::as_str)
                .map(ToString::to_string)
            else {
                continue;
            };
            let rows = by_media
                .get(&storage_id)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let media_type = object.get("type").and_then(Value::as_str).unwrap_or("");
            let mime_type = object.get("mime_type").and_then(Value::as_str);
            if !rows.is_empty() || is_transcribable(Some(media_type), mime_type) {
                let views: Vec<Value> = rows
                    .iter()
                    .map(media_routes::transcript_view_value)
                    .collect();
                let done = views
                    .iter()
                    .find(|view| view.get("status").and_then(Value::as_str) == Some("done"))
                    .cloned()
                    .unwrap_or(Value::Null);
                object.insert("transcripts".to_string(), Value::Array(views));
                object.insert("transcript".to_string(), done);
            }
        }
    }
    for item in &mut items {
        let Some(object) = item.as_object_mut() else {
            continue;
        };
        let message_id = object.get("message_id").and_then(Value::as_i64);
        let media_type = object.get("type").and_then(Value::as_str);
        let media_key = url_media_key(message_id, media_type);
        let storage_id = object
            .get("id")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        object.insert(
            "id".to_string(),
            media_key.clone().map(Value::String).unwrap_or(Value::Null),
        );
        let file_path = object
            .get("file_path")
            .and_then(Value::as_str)
            .unwrap_or("");
        let relative = media_relative_path(file_path, &state.cfg.media_path);
        let Some((relative, media_key)) = relative.zip(media_key) else {
            object.insert("thumb_url".to_string(), Value::Null);
            object.remove("file_path");
            continue;
        };
        let filename = relative.rsplit('/').next().unwrap_or("").to_string();
        let ext = filename
            .rsplit_once('.')
            .map(|(_, ext)| ext.to_ascii_lowercase())
            .unwrap_or_default();
        if is_thumbnail_extension(&ext) {
            object.insert(
                "thumb_url".to_string(),
                Value::String(current_media_url(
                    &chat.reference,
                    &media_key,
                    storage_id.as_deref(),
                    "/media/thumb/320/",
                )),
            );
        } else {
            object.insert("thumb_url".to_string(), Value::Null);
        }
        if user.no_download {
            object.remove("file_path");
            object.insert("thumb_url".to_string(), Value::Null);
        } else {
            object.insert(
                "media_url".to_string(),
                Value::String(current_media_url(
                    &chat.reference,
                    &media_key,
                    storage_id.as_deref(),
                    "/media/",
                )),
            );
        }
    }
    Ok(Json(json!({"items": items, "has_more": has_more})).into_response())
}

pub async fn media_counts(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath(chat_ref): AxumPath<String>,
) -> ApiResult {
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let rows = state
        .db
        .fetch_all(
            "SELECT type, count(*) AS media_count FROM media \
             WHERE chat_id = ? AND account_id = ? AND downloaded = 1 GROUP BY type",
            &[Bind::I64(chat.chat_id), Bind::I64(chat.account_id)],
        )
        .await
        .map_err(internal_error)?;
    let mut counts = Map::new();
    for row in rows {
        if let Some(kind) = value_str(&row, "type") {
            counts.insert(
                kind.to_string(),
                json!(value_i64(&row, "media_count").unwrap_or(0)),
            );
        }
    }
    Ok(Json(Value::Object(counts)).into_response())
}

// ---------------------------------------------------------------------------
// Folders / archived count
// ---------------------------------------------------------------------------

pub async fn folders(State(state): State<AppState>, AuthUser(user): AuthUser) -> ApiResult {
    let pairs = visible_chat_pairs(&state, &user)
        .await
        .map_err(internal_error)?;
    let rows = state
        .db
        .fetch_all(
            "SELECT id, account_id, title, emoticon, sort_order FROM chat_folders \
             ORDER BY sort_order, title",
            &[],
        )
        .await
        .map_err(internal_error)?;
    let mut folders = Vec::new();
    for row in rows {
        let folder_id = value_i64(&row, "id").unwrap_or(0);
        let account_id = value_i64(&row, "account_id").unwrap_or(1);
        let member_rows = state
            .db
            .fetch_all(
                "SELECT account_id, chat_id FROM chat_folder_members \
                 WHERE account_id = ? AND folder_id = ?",
                &[Bind::I64(account_id), Bind::I64(folder_id)],
            )
            .await
            .map_err(internal_error)?;
        let count = match &pairs {
            Some(allowed) => member_rows
                .iter()
                .filter(|member| {
                    let member_account = value_i64(member, "account_id").unwrap_or(1);
                    let member_chat = value_i64(member, "chat_id").unwrap_or(0);
                    allowed.contains(&(member_account, member_chat))
                })
                .count() as i64,
            None => member_rows.len() as i64,
        };
        if count == 0 {
            continue;
        }
        folders.push(json!({
            "id": folder_id,
            "title": row.get("title").cloned().unwrap_or(Value::Null),
            "emoticon": row.get("emoticon").cloned().unwrap_or(Value::Null),
            "sort_order": row.get("sort_order").cloned().unwrap_or(Value::Null),
            "chat_count": count,
        }));
    }
    Ok(Json(json!({"folders": folders})).into_response())
}

pub async fn archived_count(State(state): State<AppState>, AuthUser(user): AuthUser) -> ApiResult {
    let (_chats, total) = fetch_chats_page(&state, &user, 1, 0, None, Some(true), None)
        .await
        .map_err(internal_error)?;
    Ok(Json(json!({"count": total})).into_response())
}

// ---------------------------------------------------------------------------
// Statistics and operator status
// ---------------------------------------------------------------------------

async fn get_metadata(state: &AppState, key: &str) -> Option<String> {
    state
        .db
        .fetch_one(
            "SELECT value FROM metadata WHERE \"key\" = ?",
            &[Bind::text(key)],
        )
        .await
        .ok()
        .flatten()
        .and_then(|row| {
            row.get("value")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
}

/// One statement for the whole tiny `metadata` table and the account ids.
///
/// `/api/stats` used to spend eight to ten separate pool round trips reading a
/// handful of point keys (plus one per listener key per account). On the
/// production archive those were individual SQLite page reads; batching them
/// removes the fixed round-trip cost without caching anything: every request
/// still reads the current rows.
async fn metadata_snapshot(state: &AppState) -> (HashMap<String, String>, Vec<i64>) {
    let sql = "SELECT 'metadata' AS kind, m.\"key\" AS key, m.value AS value FROM metadata m \
               UNION ALL \
               SELECT 'account' AS kind, CAST(a.id AS TEXT) AS key, NULL AS value FROM accounts a";
    let rows = match state.db.fetch_all(sql, &[]).await {
        Ok(rows) => rows,
        // Match the old failure behavior: per-key lookups answered None and
        // listener_states fell back to account 1.
        Err(_) => return (HashMap::new(), vec![1]),
    };
    let mut metadata = HashMap::new();
    let mut accounts = Vec::new();
    for row in rows {
        match value_str(&row, "kind") {
            Some("metadata") => {
                if let (Some(key), Some(value)) = (value_str(&row, "key"), value_str(&row, "value"))
                {
                    metadata.insert(key.to_string(), value.to_string());
                }
            }
            Some("account") => {
                if let Some(id) = value_str(&row, "key").and_then(|value| value.parse::<i64>().ok())
                {
                    accounts.push(id);
                }
            }
            _ => {}
        }
    }
    accounts.sort_unstable();
    accounts.dedup();
    (metadata, accounts)
}

async fn get_app_setting(state: &AppState, key: &str) -> Option<String> {
    state
        .db
        .fetch_one(
            "SELECT value FROM app_settings WHERE \"key\" = ?",
            &[Bind::text(key)],
        )
        .await
        .ok()
        .flatten()
        .and_then(|row| {
            row.get("value")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
}

async fn set_metadata(state: &AppState, key: &str, value: &str) {
    let _ = state
        .db
        .execute(
            "INSERT INTO metadata (\"key\", value) VALUES (?, ?) \
             ON CONFLICT (\"key\") DO UPDATE SET value = excluded.value",
            &[Bind::text(key), Bind::text(value)],
        )
        .await;
}

fn parse_metadata_time(value: &str) -> Option<NaiveDateTime> {
    crate::util::parse_naive(value)
}

async fn listener_states(state: &AppState) -> Vec<Value> {
    let account_ids = state.db.account_ids().await.unwrap_or_else(|_| vec![1]);
    let now = crate::util::now_naive();
    let mut states = Vec::new();
    for account_id in account_ids {
        let since = get_metadata(
            state,
            &account_metadata_key("listener_active_since", account_id),
        )
        .await;
        let heartbeat = get_metadata(
            state,
            &account_metadata_key("listener_heartbeat", account_id),
        )
        .await;
        let last_update = get_metadata(
            state,
            &account_metadata_key("listener_last_update", account_id),
        )
        .await;
        let blocked = get_metadata(
            state,
            &account_metadata_key("listener_deletions_blocked", account_id),
        )
        .await;
        let last_rate_limit = get_metadata(
            state,
            &account_metadata_key("listener_last_rate_limit", account_id),
        )
        .await;
        let active = since
            .as_deref()
            .filter(|value| !value.is_empty())
            .and(heartbeat.as_deref())
            .and_then(parse_metadata_time)
            .map(|beat| beat >= now - chrono::Duration::seconds(LISTENER_HEARTBEAT_MAX_AGE_SECONDS))
            .unwrap_or(false);
        states.push(json!({
            "account_id": account_id,
            "active": active,
            "active_since": since.filter(|value| !value.is_empty()),
            "last_update_at": last_update.filter(|value| !value.is_empty()),
            "deletions_blocked": blocked
                .filter(|value| !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit()))
                .and_then(|value| value.parse::<i64>().ok()),
            "last_rate_limit_at": last_rate_limit.filter(|value| !value.is_empty()),
        }));
    }
    states
}

/// Same listener projection, answered from the [`metadata_snapshot`] map.
fn listener_states_from(metadata: &HashMap<String, String>, account_ids: &[i64]) -> Vec<Value> {
    let now = crate::util::now_naive();
    let mut states = Vec::new();
    for account_id in account_ids {
        let since = metadata
            .get(&account_metadata_key("listener_active_since", *account_id))
            .cloned();
        let heartbeat = metadata
            .get(&account_metadata_key("listener_heartbeat", *account_id))
            .cloned();
        let last_update = metadata
            .get(&account_metadata_key("listener_last_update", *account_id))
            .cloned();
        let blocked = metadata
            .get(&account_metadata_key(
                "listener_deletions_blocked",
                *account_id,
            ))
            .cloned();
        let last_rate_limit = metadata
            .get(&account_metadata_key(
                "listener_last_rate_limit",
                *account_id,
            ))
            .cloned();
        let active = since
            .as_deref()
            .filter(|value| !value.is_empty())
            .and(heartbeat.as_deref())
            .and_then(parse_metadata_time)
            .map(|beat| beat >= now - chrono::Duration::seconds(LISTENER_HEARTBEAT_MAX_AGE_SECONDS))
            .unwrap_or(false);
        states.push(json!({
            "account_id": *account_id,
            "active": active,
            "active_since": since.filter(|value| !value.is_empty()),
            "last_update_at": last_update.filter(|value| !value.is_empty()),
            "deletions_blocked": blocked
                .filter(|value| !value.is_empty() && value.chars().all(|ch| ch.is_ascii_digit()))
                .and_then(|value| value.parse::<i64>().ok()),
            "last_rate_limit_at": last_rate_limit.filter(|value| !value.is_empty()),
        }));
    }
    states
}

async fn visible_media_bytes(state: &AppState, pairs: &HashSet<(i64, i64)>) -> anyhow::Result<i64> {
    visible_media_bytes_for_db(&state.db, pairs).await
}

/// Exact distinct-media bytes for the given `(account, chat)` pairs.
///
/// The calculation is unchanged: one blob per `(content_hash, file_name)`,
/// with unhashed rows counted individually. A restricted `/api/stats`
/// request computes it once per `stats_calculated_at` snapshot and the
/// in-memory memo serves later requests; the first request for a new snapshot
/// or pair set still calls this exact function.
pub(crate) async fn visible_media_bytes_for_db(
    db: &Database,
    pairs: &HashSet<(i64, i64)>,
) -> anyhow::Result<i64> {
    if pairs.is_empty() {
        return Ok(0);
    }
    let chat_ids: HashSet<i64> = pairs.iter().map(|(_, chat)| *chat).collect();
    if chat_ids.is_empty() {
        return Ok(0);
    }
    let placeholders = vec!["?"; chat_ids.len()].join(",");
    let binds: Vec<Bind> = chat_ids.iter().copied().map(Bind::I64).collect();
    let sql = format!(
        "SELECT account_id, chat_id, content_hash, file_name, COALESCE(file_size, 0) AS file_size \
         FROM media WHERE downloaded = 1 AND chat_id IN ({placeholders})"
    );
    let rows = db.fetch_all(&sql, &binds).await?;
    let mut blobs: HashMap<(String, Option<String>), i64> = HashMap::new();
    let mut unhashed = 0i64;
    for row in rows {
        let account_id = value_i64(&row, "account_id").unwrap_or(1);
        let chat_id = value_i64(&row, "chat_id").unwrap_or(0);
        if !pairs.contains(&(account_id, chat_id)) {
            continue;
        }
        let size = value_i64(&row, "file_size").unwrap_or(0);
        if let Some(content_hash) =
            value_str(&row, "content_hash").filter(|value| !value.is_empty())
        {
            let key = (
                content_hash.to_string(),
                value_str(&row, "file_name").map(ToString::to_string),
            );
            let entry = blobs.entry(key).or_insert(0);
            if size > *entry {
                *entry = size;
            }
        } else {
            unhashed += size;
        }
    }
    Ok(unhashed + blobs.values().sum::<i64>())
}

fn scoped_chat_counts(
    raw: Option<&Value>,
    visible: &HashSet<(i64, i64)>,
) -> HashMap<(i64, i64), i64> {
    let mut counts = HashMap::new();
    let Some(Value::Object(map)) = raw else {
        return counts;
    };
    for (key, value) in map {
        let Some(pair) = parse_account_chat_stats_key(key) else {
            continue;
        };
        if !visible.contains(&pair) {
            continue;
        }
        let Some(count) = value.as_i64() else {
            continue;
        };
        counts.insert(pair, count);
    }
    counts
}

/// Exact distinct-media bytes memoised per `stats_calculated_at` snapshot.
///
/// The first restricted request for a pair set pays one exact aggregation;
/// later requests in the same snapshot reuse the value. A scheduler or manual
/// stats refresh changes `stats_calculated_at`, which invalidates the memo on
/// the next lookup. If the memo has no value (or the snapshot has no
/// timestamp), the route falls back to one live exact aggregation; it never
/// serves a value from an older snapshot.
async fn visible_media_bytes_cached(
    state: &AppState,
    snapshot: Option<&str>,
    pairs: &HashSet<(i64, i64)>,
) -> anyhow::Result<i64> {
    let sorted = snapshot.map(|_| {
        let mut sorted: Vec<(i64, i64)> = pairs.iter().copied().collect();
        sorted.sort_unstable();
        sorted
    });
    if let (Some(snapshot), Some(sorted)) = (snapshot, sorted.as_deref()) {
        if let Some(value) = state.stats_media_cache.lock().await.get(snapshot, sorted) {
            return Ok(value);
        }
    }
    let value = visible_media_bytes(state, pairs).await?;
    if let (Some(snapshot), Some(sorted)) = (snapshot, sorted) {
        state
            .stats_media_cache
            .lock()
            .await
            .put(snapshot, sorted, value);
    }
    Ok(value)
}

async fn warm_stats_media_cache(state: &AppState) {
    if state.cfg.display_chat_ids.is_empty() {
        return;
    }
    let Some(snapshot) = get_metadata(state, "stats_calculated_at").await else {
        return;
    };
    let Ok(Some(pairs)) = visible_chat_pairs(state, &UserContext::master("stats-cache")).await
    else {
        return;
    };
    let _ = visible_media_bytes_cached(state, Some(&snapshot), &pairs).await;
}

/// Background prewarm for the display-restricted stats snapshot.
///
/// The hourly scheduler changes `stats_calculated_at`; checking the metadata
/// once every 30 s lets the next `/api/stats` request hit the memo instead of
/// paying the one live aggregation after a refresh. The memo itself is still
/// keyed by the snapshot timestamp and never answers from an older one.
pub(crate) async fn stats_cache_warmer(state: AppState) {
    if state.cfg.display_chat_ids.is_empty() {
        return;
    }
    let mut shutdown = state.shutdown.subscribe();
    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(30));
    loop {
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = ticker.tick() => warm_stats_media_cache(&state).await,
        }
    }
}

pub async fn stats(State(state): State<AppState>, AuthUser(user): AuthUser) -> ApiResult {
    // The metadata snapshot and the visible-chat set do not depend on each
    // other; share one round trip. For the master the pair query returns
    // without touching the database.
    let (snapshot, pairs) =
        tokio::join!(metadata_snapshot(&state), visible_chat_pairs(&state, &user));
    let (metadata, account_ids) = snapshot;
    let pairs = pairs.map_err(internal_error)?;
    let cached = metadata.get("cached_stats").cloned();
    let calculated_at = metadata.get("stats_calculated_at").cloned();
    let last_backup = metadata.get("last_backup_time").cloned();
    let mut stats = match cached.as_deref() {
        Some(text) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(map)) => Value::Object(map),
            _ => json!({}),
        },
        None => json!({}),
    };
    if let Some(object) = stats.as_object_mut() {
        object.remove("per_account_chat_message_counts");
        object.remove("per_account_chat_media_counts");
        object.remove("per_account_chat_media_bytes");
        object.remove("chat_message_counts");
        object.entry("chats".to_string()).or_insert(json!(0));
        object.entry("messages".to_string()).or_insert(json!(0));
        object.entry("media_files".to_string()).or_insert(json!(0));
        object
            .entry("total_size_mb".to_string())
            .or_insert(json!(0));
        object.insert(
            "stats_calculated_at".to_string(),
            calculated_at
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
    }
    if let Some(last_backup) = last_backup {
        if let Some(object) = stats.as_object_mut() {
            object.insert("last_backup_time".to_string(), Value::String(last_backup));
            object.insert(
                "last_backup_time_source".to_string(),
                Value::String("metadata".to_string()),
            );
        }
    }
    if let Some(pairs) = &pairs {
        let cached_value: Value = cached
            .as_deref()
            .and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_else(|| json!({}));
        let per_chat =
            scoped_chat_counts(cached_value.get("per_account_chat_message_counts"), pairs);
        let per_media_counts =
            scoped_chat_counts(cached_value.get("per_account_chat_media_counts"), pairs);
        let per_media_bytes =
            scoped_chat_counts(cached_value.get("per_account_chat_media_bytes"), pairs);
        if let Some(object) = stats.as_object_mut() {
            object.insert("chats".to_string(), json!(per_chat.len()));
            object.insert(
                "messages".to_string(),
                json!(per_chat.values().sum::<i64>()),
            );
            let has_media_maps = cached_value
                .get("per_account_chat_media_counts")
                .map(Value::is_object)
                .unwrap_or(false)
                && cached_value
                    .get("per_account_chat_media_bytes")
                    .map(Value::is_object)
                    .unwrap_or(false);
            if has_media_maps {
                object.insert(
                    "media_files".to_string(),
                    json!(per_media_counts.values().sum::<i64>()),
                );
                let visible_bytes =
                    visible_media_bytes_cached(&state, calculated_at.as_deref(), pairs)
                        .await
                        .map_err(internal_error)?;
                let mut visible_mb =
                    (visible_bytes as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0;
                if let Some(archive_mb) = object.get("total_size_mb").and_then(Value::as_f64) {
                    visible_mb = visible_mb.min(archive_mb);
                }
                let _ = per_media_bytes;
                object.insert("total_size_mb".to_string(), json!(visible_mb));
            } else {
                object.remove("media_files");
                object.remove("total_size_mb");
            }
        }
    }
    let listeners = listener_states_from(&metadata, &account_ids);
    let active_since = listeners
        .iter()
        .filter(|value| value_bool(value, "active"))
        .filter_map(|value| value_str(value, "active_since").map(ToString::to_string))
        .min();
    let backup_in_progress = metadata
        .get("backup_in_progress")
        .map(|value| value == "1")
        .unwrap_or(false);
    if let Some(object) = stats.as_object_mut() {
        object.insert(
            "timezone".to_string(),
            Value::String(state.cfg.viewer_timezone.clone()),
        );
        object.insert(
            "stats_calculation_hour".to_string(),
            json!(state.cfg.stats_calculation_hour),
        );
        object.insert("show_stats".to_string(), Value::Bool(state.cfg.show_stats));
        object.insert(
            "listener_active".to_string(),
            Value::Bool(active_since.is_some()),
        );
        object.insert(
            "listener_active_since".to_string(),
            active_since.map(Value::String).unwrap_or(Value::Null),
        );
        object.insert(
            "backup_in_progress".to_string(),
            Value::Bool(backup_in_progress),
        );
        object.insert(
            "push_notifications".to_string(),
            Value::String(state.cfg.push_notifications.clone()),
        );
        object.insert("push_enabled".to_string(), Value::Bool(state.push.enabled));
        object.insert(
            "enable_notifications".to_string(),
            Value::Bool(
                state.cfg.enable_notifications
                    || matches!(state.cfg.push_notifications.as_str(), "basic" | "full"),
            ),
        );
    }
    Ok(Json(stats).into_response())
}

pub async fn status(State(state): State<AppState>, MasterUser(_user): MasterUser) -> ApiResult {
    let last_run = get_metadata(&state, "last_backup_time").await;
    let in_progress = get_metadata(&state, "backup_in_progress")
        .await
        .map(|value| value == "1")
        .unwrap_or(false);
    let stats_calculated_at = get_metadata(&state, "stats_calculated_at").await;
    let listeners = listener_states(&state).await;
    let not_metadata = "type NOT IN ('contact','geo','poll','venue','dice','invoice','story',\
                        'giveaway','giveaway_results','geo_live','game','unsupported')";
    let max_attempts = state.cfg.max_media_download_attempts;
    let downloaded = state
        .db
        .scalar_i64("SELECT count(*) FROM media WHERE downloaded = 1", &[])
        .await
        .unwrap_or(0);
    let pending = state
        .db
        .scalar_i64(
            &format!(
                "SELECT count(*) FROM media WHERE downloaded = 0 AND download_attempts < ? \
                 AND {not_metadata} AND skip_reason IS NULL"
            ),
            &[Bind::I64(max_attempts)],
        )
        .await
        .unwrap_or(0);
    let exhausted = state
        .db
        .scalar_i64(
            &format!(
                "SELECT count(*) FROM media WHERE downloaded = 0 AND download_attempts >= ? \
                 AND {not_metadata} AND skip_reason IS NULL"
            ),
            &[Bind::I64(max_attempts)],
        )
        .await
        .unwrap_or(0);
    let skipped = state
        .db
        .scalar_i64(
            &format!(
                "SELECT count(*) FROM media WHERE downloaded = 0 AND skip_reason IS NOT NULL AND {not_metadata}"
            ),
            &[],
        )
        .await
        .unwrap_or(0);
    let backend = if state.db.is_sqlite() {
        "sqlite"
    } else {
        "postgresql"
    };
    let size_bytes: Option<i64> = if state.db.is_sqlite() {
        std::fs::metadata(&state.cfg.database_path)
            .ok()
            .map(|metadata| metadata.len() as i64)
    } else {
        Some(
            state
                .db
                .scalar_i64("SELECT pg_database_size(current_database())", &[])
                .await
                .unwrap_or(0),
        )
    };
    let mut response = Json(json!({
        "backup": {"last_run": last_run, "in_progress": in_progress},
        "stats_calculated_at": stats_calculated_at,
        "listeners": listeners,
        "media": {
            "downloaded": downloaded,
            "pending": pending,
            "exhausted": exhausted,
            "skipped": skipped,
        },
        "database": {"backend": backend, "size_bytes": size_bytes},
    }))
    .into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok(response)
}

pub async fn stats_refresh(
    State(state): State<AppState>,
    MasterUser(_user): MasterUser,
) -> ApiResult {
    let chats = state
        .db
        .scalar_i64("SELECT count(*) FROM chats", &[])
        .await
        .unwrap_or(0);
    let messages = state
        .db
        .scalar_i64("SELECT count(*) FROM messages", &[])
        .await
        .unwrap_or(0);
    let message_rows = state
        .db
        .fetch_all(
            "SELECT account_id, chat_id, count(*) AS message_count FROM messages \
             GROUP BY account_id, chat_id",
            &[],
        )
        .await
        .map_err(internal_error)?;
    let media_rows = state
        .db
        .fetch_all(
            "SELECT account_id, chat_id, count(*) AS media_count, CAST(COALESCE(sum(file_size), 0) AS BIGINT) AS media_bytes \
             FROM media WHERE downloaded = 1 GROUP BY account_id, chat_id",
            &[],
        )
        .await
        .map_err(internal_error)?;
    let mut per_chat = Map::new();
    for row in message_rows {
        if let (Some(account), Some(chat)) =
            (value_i64(&row, "account_id"), value_i64(&row, "chat_id"))
        {
            per_chat.insert(
                account_chat_stats_key(account, chat),
                json!(value_i64(&row, "message_count").unwrap_or(0)),
            );
        }
    }
    let mut per_media_counts = Map::new();
    let mut per_media_bytes = Map::new();
    let mut media_count = 0i64;
    let mut db_total_size = 0i64;
    for row in media_rows {
        let count = value_i64(&row, "media_count").unwrap_or(0);
        let bytes = value_i64(&row, "media_bytes").unwrap_or(0);
        media_count += count;
        db_total_size += bytes;
        if let (Some(account), Some(chat)) =
            (value_i64(&row, "account_id"), value_i64(&row, "chat_id"))
        {
            per_media_counts.insert(account_chat_stats_key(account, chat), json!(count));
            per_media_bytes.insert(account_chat_stats_key(account, chat), json!(bytes));
        }
    }
    let disk_total = crate::util::dir_size(&state.cfg.backup_path) as i64;
    let total_size = if disk_total == 0 && media_count > 0 {
        db_total_size
    } else {
        disk_total
    };
    let total_size_mb = (total_size as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0;
    let stats = json!({
        "chats": chats,
        "messages": messages,
        "media_files": media_count,
        "total_size_mb": total_size_mb,
        "per_account_chat_message_counts": per_chat,
        "per_account_chat_media_counts": per_media_counts,
        "per_account_chat_media_bytes": per_media_bytes,
    });
    let calculated_at = now_iso();
    set_metadata(
        &state,
        "cached_stats",
        &serde_json::to_string(&stats).unwrap_or_default(),
    )
    .await;
    set_metadata(&state, "stats_calculated_at", &calculated_at).await;
    let mut returned = stats;
    if let Some(object) = returned.as_object_mut() {
        object.remove("per_account_chat_message_counts");
        object.remove("per_account_chat_media_counts");
        object.remove("per_account_chat_media_bytes");
        object.insert(
            "timezone".to_string(),
            Value::String(state.cfg.viewer_timezone.clone()),
        );
    }
    Ok(Json(returned).into_response())
}

pub async fn transcription_status(
    State(state): State<AppState>,
    AuthUser(_user): AuthUser,
) -> ApiResult {
    let enabled = state.cfg.transcription_enabled;
    let configured = enabled && !state.cfg.transcription_url.is_empty();
    let server = if configured {
        get_app_setting(&state, "transcription.server")
            .await
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    } else {
        None
    };
    let server_name = server
        .as_ref()
        .and_then(|value| value.get("name"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let server_version = server
        .as_ref()
        .and_then(|value| value.get("version"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    Ok(Json(json!({
        "enabled": enabled,
        "configured": configured,
        "server_name": server_name,
        "server_version": server_version,
    }))
    .into_response())
}

pub async fn notification_settings(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> Response {
    if state.auth_enabled() {
        let session =
            match crate::web::state::cookie_value(&headers, crate::web::state::AUTH_COOKIE) {
                Some(cookie) => state.resolve_session(&cookie).await,
                None => None,
            };
        let expired = session
            .as_ref()
            .map(|session| {
                crate::util::epoch_now() - session.created_at
                    > state.cfg.auth_session_days as f64 * 86400.0
            })
            .unwrap_or(true);
        if session.is_none() || expired {
            return Json(json!({"enabled": false, "reason": "Not authenticated"})).into_response();
        }
    }
    let notifications_active = state.cfg.enable_notifications
        || matches!(state.cfg.push_notifications.as_str(), "basic" | "full");
    Json(json!({
        "enabled": notifications_active,
        "mode": state.cfg.push_notifications,
        "websocket_url": "/ws/updates",
    }))
    .into_response()
}

// ---------------------------------------------------------------------------
// Chat statistics
// ---------------------------------------------------------------------------

pub async fn chat_stats(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath(chat_ref): AxumPath<String>,
) -> ApiResult {
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    // One scan of `messages` also yields the edited count that used to be a
    // second full scan (33 ms of the route's 97 ms on the 115k production copy).
    let message_row = state
        .db
        .fetch_one(
            "SELECT count(*) AS messages, min(date) AS first_message_date, max(date) AS last_message_date, \
                    COALESCE(sum(CASE WHEN is_deleted = 1 THEN 1 ELSE 0 END), 0) AS deleted_messages, \
                    COALESCE(sum(CASE WHEN edit_date IS NOT NULL AND COALESCE(edit_hide, 0) = 0 \
                                      THEN 1 ELSE 0 END), 0) AS marked \
             FROM messages WHERE chat_id = ? AND account_id = ?",
            &[Bind::I64(chat.chat_id), Bind::I64(chat.account_id)],
        )
        .await
        .map_err(internal_error)?;
    let media_row = state
        .db
        .fetch_one(
            "SELECT count(*) AS media_files, CAST(COALESCE(sum(file_size), 0) AS BIGINT) AS total_size_bytes \
             FROM media WHERE chat_id = ? AND account_id = ?",
            &[Bind::I64(chat.chat_id), Bind::I64(chat.account_id)],
        )
        .await
        .map_err(internal_error)?;
    let marked = message_row
        .as_ref()
        .and_then(|row| value_i64(row, "marked"))
        .unwrap_or(0);
    let unmarked = state
        .db
        .scalar_i64(
            "SELECT count(*) FROM (SELECT DISTINCT v.message_id FROM message_versions v \
               WHERE v.account_id = ? AND v.chat_id = ? \
                 AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.account_id = v.account_id \
                   AND m.chat_id = v.chat_id AND m.id = v.message_id \
                   AND m.edit_date IS NOT NULL AND COALESCE(m.edit_hide, 0) = 0)) AS unmarked",
            &[Bind::I64(chat.account_id), Bind::I64(chat.chat_id)],
        )
        .await
        .unwrap_or(0);
    let message_row = message_row.unwrap_or_else(|| json!({}));
    let media_row = media_row.unwrap_or_else(|| json!({}));
    let messages = value_i64(&message_row, "messages").unwrap_or(0);
    let media_files = value_i64(&media_row, "media_files").unwrap_or(0);
    let total_size = value_i64(&media_row, "total_size_bytes").unwrap_or(0);
    let total_size_mb = if total_size > 0 {
        (total_size as f64 / (1024.0 * 1024.0) * 100.0).round() / 100.0
    } else {
        0.0
    };
    Ok(Json(json!({
        "chat_id": chat.chat_id,
        "messages": messages,
        "media_files": media_files,
        "total_size_bytes": total_size,
        "total_size_mb": total_size_mb,
        "first_message_date": message_row.get("first_message_date").cloned().unwrap_or(Value::Null),
        "last_message_date": message_row.get("last_message_date").cloned().unwrap_or(Value::Null),
        "deleted_messages": value_i64(&message_row, "deleted_messages").unwrap_or(0),
        "edited_messages": marked + unmarked,
    }))
    .into_response())
}

// ---------------------------------------------------------------------------
// Date navigation
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct ByDateQuery {
    pub date: Option<String>,
    pub timezone: Option<String>,
    pub topic_id: Option<i64>,
}

fn parse_timezone(
    state: &AppState,
    value: Option<&str>,
    explicit: bool,
) -> Result<chrono_tz::Tz, Response> {
    let name = value.unwrap_or(&state.cfg.viewer_timezone);
    if name.len() > 255 {
        return Err(json_error(StatusCode::BAD_REQUEST, "Invalid timezone"));
    }
    match name.parse::<chrono_tz::Tz>() {
        Ok(tz) => Ok(tz),
        Err(_) if explicit => Err(json_error(StatusCode::BAD_REQUEST, "Invalid timezone")),
        Err(_) => Ok(chrono_tz::UTC),
    }
}

fn day_start_utc(tz: chrono_tz::Tz, date: NaiveDate) -> Option<NaiveDateTime> {
    let local = tz
        .with_ymd_and_hms(date.year(), date.month(), date.day(), 0, 0, 0)
        .earliest()?;
    Some(local.naive_utc())
}

pub async fn message_by_date(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath(chat_ref): AxumPath<String>,
    Query(query): Query<ByDateQuery>,
) -> ApiResult {
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let Some(date_value) = query.date.as_deref() else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid date format. Use YYYY-MM-DD",
        ));
    };
    let Ok(date) = NaiveDate::parse_from_str(date_value, "%Y-%m-%d") else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid date format. Use YYYY-MM-DD",
        ));
    };
    if !(2..=9998).contains(&date.year()) {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid date format. Use YYYY-MM-DD",
        ));
    }
    let tz = parse_timezone(&state, query.timezone.as_deref(), query.timezone.is_some())?;
    let Some(target) = day_start_utc(tz, date) else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid date format. Use YYYY-MM-DD",
        ));
    };
    let topic_clause = if query.topic_id.is_some() {
        " AND COALESCE(m.reply_to_top_id, 1) = ?"
    } else {
        ""
    };
    let base = format!(
        "SELECT m.*, u.first_name, u.last_name, u.username, \
                u.account_deleted_at AS sender_account_deleted_at \
         FROM messages m LEFT JOIN users u ON u.id = m.sender_id \
         WHERE m.chat_id = ? AND m.account_id = ?{topic_clause}"
    );
    let topic_binds: Vec<Bind> = query.topic_id.map(Bind::I64).into_iter().collect();
    let mut attempts: Vec<(String, Vec<Bind>)> = Vec::new();
    let mut after_binds = vec![Bind::I64(chat.chat_id), Bind::I64(chat.account_id)];
    after_binds.extend(topic_binds.clone());
    after_binds.push(Bind::Date(target));
    attempts.push((
        format!("{base} AND m.date >= ? ORDER BY m.date ASC LIMIT 1"),
        after_binds,
    ));
    let mut before_binds = vec![Bind::I64(chat.chat_id), Bind::I64(chat.account_id)];
    before_binds.extend(topic_binds.clone());
    before_binds.push(Bind::Date(target));
    attempts.push((
        format!("{base} AND m.date < ? ORDER BY m.date DESC LIMIT 1"),
        before_binds,
    ));
    let mut first_binds = vec![Bind::I64(chat.chat_id), Bind::I64(chat.account_id)];
    first_binds.extend(topic_binds);
    attempts.push((format!("{base} ORDER BY m.date ASC LIMIT 1"), first_binds));
    let mut found: Option<Value> = None;
    for (sql, binds) in attempts {
        if let Some(row) = state
            .db
            .fetch_one(&sql, &binds)
            .await
            .map_err(internal_error)?
        {
            found = Some(Value::Object(row_to_message_base(&row)));
            break;
        }
    }
    let Some(mut message) = found else {
        return Err(missing("No messages found for this date"));
    };
    let mut messages = vec![message];
    attach_page_media(&state, &chat, &mut messages)
        .await
        .map_err(internal_error)?;
    attach_reply_metadata(&state, &chat, &mut messages)
        .await
        .map_err(internal_error)?;
    attach_page_reactions(&state, &chat, &mut messages)
        .await
        .map_err(internal_error)?;
    let owners = account_owner_ids(&state).await.unwrap_or_default();
    for item in &mut messages {
        if let Some(object) = item.as_object_mut() {
            object.remove("snapshots");
            object.remove("version_count");
            object.remove("reaction_history");
            object.remove("reaction_history_omitted");
            object.remove("removed_reactions");
            let sender_id = object.get("sender_id").and_then(Value::as_i64);
            object.insert(
                "sender_account_id".to_string(),
                sender_id
                    .and_then(|id| owners.get(&id).copied())
                    .map(Value::from)
                    .unwrap_or(Value::Null),
            );
        }
    }
    if !user.no_download {
        attach_message_transcripts(&state, &chat, &mut messages).await;
    }
    attach_message_payload_urls(&state, &chat, &mut messages).await;
    mask_unentitled_sender_accounts(&state, &user, &mut messages).await;
    if user.no_download {
        strip_original_media_paths(&mut messages);
    }
    message = messages.into_iter().next().unwrap_or(Value::Null);
    Ok(Json(message).into_response())
}

#[derive(Debug, Default, Deserialize)]
pub struct DatesQuery {
    pub month: Option<String>,
    pub timezone: Option<String>,
    pub topic_id: Option<i64>,
}

pub async fn message_dates(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath(chat_ref): AxumPath<String>,
    Query(query): Query<DatesQuery>,
) -> ApiResult {
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let Some(month) = query.month.as_deref() else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid month format. Use YYYY-MM",
        ));
    };
    if month.len() != 7 || month.as_bytes().get(4) != Some(&b'-') {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid month format. Use YYYY-MM",
        ));
    }
    let Ok(month_start) = NaiveDate::parse_from_str(&format!("{month}-01"), "%Y-%m-%d") else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid month format. Use YYYY-MM",
        ));
    };
    if !(2..=9998).contains(&month_start.year())
        || format!("{:04}-{:02}", month_start.year(), month_start.month()) != month
    {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid month format. Use YYYY-MM",
        ));
    }
    let Some(timezone_name) = query.timezone.as_deref() else {
        return Err(json_error(StatusCode::BAD_REQUEST, "Invalid timezone"));
    };
    let tz = parse_timezone(&state, Some(timezone_name), true)?;
    let Some(start) = day_start_utc(tz, month_start) else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid month format. Use YYYY-MM",
        ));
    };
    let next_month = if month_start.month() == 12 {
        NaiveDate::from_ymd_opt(month_start.year() + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(month_start.year(), month_start.month() + 1, 1)
    };
    let Some(next_month) = next_month else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid month format. Use YYYY-MM",
        ));
    };
    let Some(end) = day_start_utc(tz, next_month) else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid month format. Use YYYY-MM",
        ));
    };
    let mut clauses = vec![
        "m.chat_id = ?".to_string(),
        "m.account_id = ?".to_string(),
        "m.date >= ?".to_string(),
        "m.date < ?".to_string(),
    ];
    let mut binds = vec![
        Bind::I64(chat.chat_id),
        Bind::I64(chat.account_id),
        Bind::Date(start),
        Bind::Date(end),
    ];
    if let Some(topic_id) = query.topic_id {
        clauses.push("COALESCE(m.reply_to_top_id, 1) = ?".to_string());
        binds.push(Bind::I64(topic_id));
    }
    let sql = format!(
        "SELECT m.date FROM messages m WHERE {} ORDER BY m.date",
        clauses.join(" AND ")
    );
    let rows = state
        .db
        .fetch_all(&sql, &binds)
        .await
        .map_err(internal_error)?;
    let mut dates: Vec<String> = Vec::new();
    for row in rows {
        let Some(text) = value_str(&row, "date") else {
            continue;
        };
        let Some(naive) = crate::util::parse_naive(text) else {
            continue;
        };
        let local = Utc.from_utc_datetime(&naive).with_timezone(&tz);
        let day = local.format("%Y-%m-%d").to_string();
        if day.starts_with(month) && !dates.contains(&day) {
            dates.push(day);
        }
    }
    dates.sort();
    let mut response = Json(json!({
        "month": month,
        "timezone": timezone_name,
        "topic_id": query.topic_id,
        "dates": dates,
    }))
    .into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok(response)
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct ExportQuery {
    #[serde(rename = "from")]
    pub from_date: Option<String>,
    #[serde(rename = "to")]
    pub to_date: Option<String>,
    pub changed_since: Option<String>,
    #[serde(rename = "format")]
    pub export_format: Option<String>,
    pub media: Option<String>,
    pub max_file_mb: Option<String>,
    pub players: Option<String>,
}

/// Python's `datetime.max`: the largest naive timestamp an archive can hold.
/// A bare `to=9999-12-31` adds one day past it; Python clamps to this value,
/// and so must we. Year 10000 is representable in chrono, but SQLite compares
/// datetime columns as text, so `"10000-01-01 ..."` would sort *below*
/// `"9999-12-31 ..."` and exclude every message.
pub(crate) fn python_datetime_max() -> NaiveDateTime {
    NaiveDate::from_ymd_opt(9999, 12, 31)
        .and_then(|date| date.and_hms_micro_opt(23, 59, 59, 999_999))
        .expect("9999-12-31T23:59:59.999999 is representable")
}

/// Advance a bare end date to the exclusive next midnight, clamping to
/// `datetime.max` exactly where Python's `timedelta` addition would overflow.
pub(crate) fn exclusive_end_after_day(parsed: NaiveDateTime) -> NaiveDateTime {
    parsed
        .checked_add_signed(chrono::Duration::days(1))
        .filter(|next| *next <= python_datetime_max())
        .unwrap_or_else(python_datetime_max)
}

fn parse_export_bound(
    value: &str,
    param: &str,
    exclusive_end: bool,
) -> Result<NaiveDateTime, Response> {
    let date_only = value.len() == 10;
    let Some(mut parsed) = crate::util::parse_naive(value) else {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            &format!("Invalid {param} date. Use ISO 8601."),
        ));
    };
    if exclusive_end && date_only {
        parsed = exclusive_end_after_day(parsed);
    }
    Ok(parsed)
}

fn export_media_dict(row: &Value, id_key: &str) -> Value {
    json!({
        "media_id": row.get(id_key).cloned().unwrap_or(Value::Null),
        "type": row.get("type").cloned().unwrap_or(Value::Null),
        "file_name": row.get("file_name").cloned().unwrap_or(Value::Null),
        "file_size": row.get("file_size").cloned().unwrap_or(Value::Null),
        "mime_type": row.get("mime_type").cloned().unwrap_or(Value::Null),
        "width": row.get("width").cloned().unwrap_or(Value::Null),
        "height": row.get("height").cloned().unwrap_or(Value::Null),
        "duration": row.get("duration").cloned().unwrap_or(Value::Null),
    })
}

fn export_versions(text_rows: &[Value], media_rows: &[Value]) -> Vec<Value> {
    let mut versions: Vec<Value> = Vec::new();
    let mut by_date: HashMap<String, usize> = HashMap::new();
    for row in text_rows {
        let entities = match parse_json_value(value_str(row, "entities")) {
            Value::Array(items) if !items.is_empty() => Value::Array(items),
            _ => Value::Null,
        };
        let rich_message = match parse_json_value(value_str(row, "rich_message")) {
            Value::Object(map) if !map.is_empty() => Value::Object(map),
            _ => Value::Null,
        };
        let date = value_str(row, "date").unwrap_or("").to_string();
        by_date.insert(date, versions.len());
        versions.push(json!({
            "text": row.get("text").cloned().unwrap_or(Value::Null),
            "date": row.get("date").cloned().unwrap_or(Value::Null),
            "captured_at": row.get("captured_at").cloned().unwrap_or(Value::Null),
            "source": row.get("source").cloned().unwrap_or(Value::Null),
            "entities": entities,
            "rich_message": rich_message,
            "media": [],
        }));
    }
    for row in media_rows {
        let date = value_str(row, "date").unwrap_or("").to_string();
        let media = export_media_dict(row, "media_id");
        if let Some(index) = by_date.get(&date).copied() {
            if let Some(items) = versions[index]
                .get_mut("media")
                .and_then(Value::as_array_mut)
            {
                items.push(media);
            }
        } else {
            by_date.insert(date.clone(), versions.len());
            versions.push(json!({
                "text": Value::Null,
                "date": row.get("date").cloned().unwrap_or(Value::Null),
                "captured_at": row.get("captured_at").cloned().unwrap_or(Value::Null),
                "source": row.get("source").cloned().unwrap_or(Value::Null),
                "entities": Value::Null,
                "rich_message": Value::Null,
                "media": [media],
                "media_only": true,
            }));
        }
    }
    versions.sort_by(|a, b| {
        value_str(a, "date")
            .unwrap_or("")
            .cmp(value_str(b, "date").unwrap_or(""))
    });
    versions
}

fn export_instance_name<'a>(raw_data: &'a Value, key: &str) -> Option<&'a Value> {
    raw_data.get(key).filter(|value| value.is_object())
}

fn build_html_zip(chat: &Value, messages: &[Value]) -> Result<Vec<u8>, Response> {
    use zip::write::SimpleFileOptions;
    let title = value_str(chat, "title")
        .or_else(|| value_str(chat, "username"))
        .or_else(|| value_str(chat, "ref"))
        .unwrap_or("Chat");
    let mut cursor = std::io::Cursor::new(Vec::new());
    let mut writer = zip::ZipWriter::new(&mut cursor);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let index = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>{title}</title></head>\
         <body><h1>{title}</h1><p><a href=\"messages.html\">Messages</a> ({count})</p></body></html>",
        title = crate::util::html_escape(title),
        count = messages.len()
    );
    writer
        .start_file("index.html", options)
        .map_err(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR, "Export failed"))?;
    writer
        .write_all(index.as_bytes())
        .map_err(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR, "Export failed"))?;
    let mut pages = String::from(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Messages</title>\
         <style>body{font-family:sans-serif;max-width:820px;margin:2em auto}\
         .m{border-bottom:1px solid #ddd;padding:0.6em 0}\
         .meta{color:#666;font-size:0.85em}</style></head><body>",
    );
    pages.push_str(&format!("<h1>{}</h1>", crate::util::html_escape(title)));
    for message in messages {
        let name = message
            .get("sender")
            .and_then(|sender| sender.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("Unknown");
        let date = value_str(message, "date").unwrap_or("");
        let text = value_str(message, "text").unwrap_or("");
        pages.push_str(&format!(
            "<div class=\"m\"><div class=\"meta\">{} · {}</div><div>{}</div></div>",
            crate::util::html_escape(date),
            crate::util::html_escape(name),
            crate::util::html_escape(text).replace('\n', "<br>")
        ));
    }
    pages.push_str("</body></html>");
    writer
        .start_file("messages.html", options)
        .map_err(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR, "Export failed"))?;
    writer
        .write_all(pages.as_bytes())
        .map_err(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR, "Export failed"))?;
    writer
        .finish()
        .map_err(|_| json_error(StatusCode::INTERNAL_SERVER_ERROR, "Export failed"))?;
    Ok(cursor.into_inner())
}

pub async fn export_chat(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    AxumPath(chat_ref): AxumPath<String>,
    Query(query): Query<ExportQuery>,
) -> ApiResult {
    if user.no_download {
        return Err(forbidden("Downloads disabled for this account"));
    }
    let chat = state
        .resolve_chat(&chat_ref, &user)
        .await
        .ok_or_else(|| missing("Chat not found"))?;
    let export_format = query
        .export_format
        .clone()
        .unwrap_or_else(|| "json".to_string());
    if export_format != "json" && export_format != "html" {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid format. Use json or html.",
        ));
    }
    if export_format == "json"
        && (query.media.is_some() || query.max_file_mb.is_some() || query.players.is_some())
    {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "media, max_file_mb and players apply to format=html only",
        ));
    }
    if export_format == "html" {
        if let Some(max_file_mb) = query.max_file_mb.as_deref() {
            let digits_only =
                max_file_mb.len() <= 4 && max_file_mb.chars().all(|ch| ch.is_ascii_digit());
            let value = if digits_only {
                max_file_mb.parse::<i64>().unwrap_or(0)
            } else {
                0
            };
            if !(1..=3900).contains(&value) {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "max_file_mb must be a whole number from 1 to 3900",
                ));
            }
        }
        if let Some(players) = query.players.as_deref() {
            let lower = players.to_ascii_lowercase();
            if lower != "true" && lower != "false" {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "players must be true or false",
                ));
            }
        }
    }
    let parsed_from = match query.from_date.as_deref().filter(|value| !value.is_empty()) {
        Some(value) => Some(parse_export_bound(value, "from", false)?),
        None => None,
    };
    let parsed_to = match query.to_date.as_deref().filter(|value| !value.is_empty()) {
        Some(value) => Some(parse_export_bound(value, "to", true)?),
        None => None,
    };
    if let (Some(from), Some(to)) = (parsed_from, parsed_to) {
        if from >= to {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "'from' must be before 'to'",
            ));
        }
    }
    let changed_since = match query
        .changed_since
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        Some(value) => Some(crate::util::parse_naive(value).ok_or_else(|| {
            json_error(
                StatusCode::BAD_REQUEST,
                "Invalid changed_since timestamp. Use ISO 8601.",
            )
        })?),
        None => None,
    };
    let chat_row = state
        .db
        .fetch_one(
            "SELECT id, ref, type, title, username, account_id FROM chats WHERE id = ? AND account_id = ? LIMIT 1",
            &[Bind::I64(chat.chat_id), Bind::I64(chat.account_id)],
        )
        .await
        .map_err(internal_error)?;
    let Some(chat_row) = chat_row else {
        return Err(missing("Chat not found"));
    };
    let chat_name = value_str(&chat_row, "title")
        .or_else(|| value_str(&chat_row, "username"))
        .or_else(|| value_str(&chat_row, "ref"))
        .unwrap_or("chat");
    let safe_name: String = chat_name
        .chars()
        .filter(|ch| ch.is_alphanumeric() || matches!(ch, ' ' | '-' | '_'))
        .collect::<String>()
        .trim()
        .to_string();
    let safe_name = if safe_name.is_empty() {
        "chat".to_string()
    } else {
        safe_name
    };

    let mut clauses = vec!["m.chat_id = ?".to_string(), "m.account_id = ?".to_string()];
    let mut binds = vec![Bind::I64(chat.chat_id), Bind::I64(chat.account_id)];
    if let Some(from) = parsed_from {
        clauses.push("m.date >= ?".to_string());
        binds.push(Bind::Date(from));
    }
    if let Some(to) = parsed_to {
        clauses.push("m.date < ?".to_string());
        binds.push(Bind::Date(to));
    }
    if let Some(changed) = changed_since {
        clauses.push(
            "(m.created_at >= ? OR m.deleted_at >= ? OR EXISTS (\
               SELECT 1 FROM message_versions v2 WHERE v2.account_id = m.account_id \
                 AND v2.chat_id = m.chat_id AND v2.message_id = m.id AND v2.captured_at >= ?) OR EXISTS (\
               SELECT 1 FROM media_versions mv2 WHERE mv2.account_id = m.account_id \
                 AND mv2.chat_id = m.chat_id AND mv2.message_id = m.id AND mv2.captured_at >= ?) OR EXISTS (\
               SELECT 1 FROM message_snapshots ms2 WHERE ms2.account_id = m.account_id \
                 AND ms2.chat_id = m.chat_id AND ms2.message_id = m.id AND ms2.observed_at >= ?) OR EXISTS (\
               SELECT 1 FROM reaction_history rh2 WHERE rh2.account_id = m.account_id \
                 AND rh2.chat_id = m.chat_id AND rh2.message_id = m.id AND rh2.observed_at >= ?))"
                .to_string(),
        );
        for _ in 0..6 {
            binds.push(Bind::Date(changed));
        }
    }
    let sql = format!(
        "SELECT m.id, m.account_id, m.chat_id, m.date, m.text, m.is_outgoing, m.reply_to_msg_id, \
                m.sender_name, m.edit_date, m.edit_hide, m.is_deleted, m.deleted_at, m.raw_data, \
                u.first_name, u.last_name, u.username \
         FROM messages m LEFT JOIN users u ON u.id = m.sender_id \
         WHERE {} ORDER BY m.date ASC, m.account_id ASC, m.chat_id ASC, m.id ASC",
        clauses.join(" AND ")
    );
    let rows = state
        .db
        .fetch_all(&sql, &binds)
        .await
        .map_err(internal_error)?;

    // Bulk side tables for the messages of this chat/account.
    let media_rows = state
        .db
        .fetch_all(
            "SELECT id, message_id, type, file_name, file_size, mime_type, width, height, duration \
             FROM media WHERE chat_id = ? AND account_id = ? \
             ORDER BY message_id, downloaded DESC, id ASC",
            &[Bind::I64(chat.chat_id), Bind::I64(chat.account_id)],
        )
        .await
        .map_err(internal_error)?;
    let version_rows = state
        .db
        .fetch_all(
            "SELECT message_id, text, date, captured_at, source, entities, rich_message \
             FROM message_versions WHERE chat_id = ? AND account_id = ? \
             ORDER BY message_id, date ASC, id ASC",
            &[Bind::I64(chat.chat_id), Bind::I64(chat.account_id)],
        )
        .await
        .map_err(internal_error)?;
    let media_version_rows = state
        .db
        .fetch_all(
            "SELECT message_id, media_id, type, file_name, file_size, mime_type, width, height, duration, \
                    date, captured_at, source \
             FROM media_versions WHERE chat_id = ? AND account_id = ? \
             ORDER BY message_id, date ASC, id ASC",
            &[Bind::I64(chat.chat_id), Bind::I64(chat.account_id)],
        )
        .await
        .map_err(internal_error)?;
    let snapshot_rows = state
        .db
        .fetch_all(
            "SELECT message_id, kind, payload, observed_at, source FROM message_snapshots \
             WHERE chat_id = ? AND account_id = ? ORDER BY message_id, id ASC",
            &[Bind::I64(chat.chat_id), Bind::I64(chat.account_id)],
        )
        .await
        .map_err(internal_error)?;
    let reaction_rows = state
        .db
        .fetch_all(
            "SELECT message_id, emoji, count, previous_count, observed_at, source FROM reaction_history \
             WHERE chat_id = ? AND account_id = ? ORDER BY message_id, observed_at ASC, id ASC",
            &[Bind::I64(chat.chat_id), Bind::I64(chat.account_id)],
        )
        .await
        .map_err(internal_error)?;
    let mut media_by_message: HashMap<i64, Vec<Value>> = HashMap::new();
    for row in &media_rows {
        if let Some(message_id) = value_i64(row, "message_id") {
            media_by_message
                .entry(message_id)
                .or_default()
                .push(export_media_dict(row, "id"));
        }
    }
    let mut versions_by_message: HashMap<i64, Vec<Value>> = HashMap::new();
    for row in &version_rows {
        if let Some(message_id) = value_i64(row, "message_id") {
            versions_by_message
                .entry(message_id)
                .or_default()
                .push(row.clone());
        }
    }
    let mut media_versions_by_message: HashMap<i64, Vec<Value>> = HashMap::new();
    for row in &media_version_rows {
        if let Some(message_id) = value_i64(row, "message_id") {
            media_versions_by_message
                .entry(message_id)
                .or_default()
                .push(row.clone());
        }
    }
    let mut snapshots_by_message: HashMap<i64, Vec<Value>> = HashMap::new();
    for row in &snapshot_rows {
        if let Some(message_id) = value_i64(row, "message_id") {
            let payload = parse_json_object(value_str(row, "payload"));
            snapshots_by_message
                .entry(message_id)
                .or_default()
                .push(json!({
                    "kind": row.get("kind").cloned().unwrap_or(Value::Null),
                    "payload": payload,
                    "observed_at": row.get("observed_at").cloned().unwrap_or(Value::Null),
                    "source": row.get("source").cloned().unwrap_or(Value::Null),
                }));
        }
    }
    let mut reactions_by_message: HashMap<i64, Vec<Value>> = HashMap::new();
    for row in &reaction_rows {
        if let Some(message_id) = value_i64(row, "message_id") {
            reactions_by_message
                .entry(message_id)
                .or_default()
                .push(json!({
                    "emoji": row.get("emoji").cloned().unwrap_or(Value::Null),
                    "count": row.get("count").cloned().unwrap_or(Value::Null),
                    "previous_count": row.get("previous_count").cloned().unwrap_or(Value::Null),
                    "observed_at": row.get("observed_at").cloned().unwrap_or(Value::Null),
                    "source": row.get("source").cloned().unwrap_or(Value::Null),
                }));
        }
    }
    let transcript_rows = state
        .db
        .fetch_all(
            "SELECT mt.*, mo.message_id AS owner_message_id FROM media_transcripts mt \
             JOIN (SELECT account_id, id AS media_id, chat_id, message_id FROM media \
                   UNION ALL SELECT account_id, media_id, chat_id, message_id FROM media_versions) mo \
               ON mo.account_id = mt.account_id AND mo.media_id = mt.media_id \
             JOIN messages m ON m.account_id = mo.account_id AND m.chat_id = mo.chat_id \
               AND m.id = mo.message_id \
             WHERE m.chat_id = ? AND m.account_id = ? ORDER BY mt.id DESC",
            &[Bind::I64(chat.chat_id), Bind::I64(chat.account_id)],
        )
        .await
        .map_err(internal_error)?;
    let mut transcripts_by_message: HashMap<i64, Vec<Value>> = HashMap::new();
    for row in &transcript_rows {
        if let Some(message_id) = value_i64(row, "owner_message_id") {
            let mut payload = media_routes::transcript_payload_value(row);
            if let Some(object) = payload.as_object_mut() {
                object.remove("owner_message_id");
            }
            transcripts_by_message
                .entry(message_id)
                .or_default()
                .push(payload);
        }
    }

    let mut messages = Vec::new();
    for row in &rows {
        let message_id = value_i64(row, "id").unwrap_or(0);
        let raw_data = parse_json_object(value_str(row, "raw_data"));
        let name = resolve_sender_display_name(
            value_str(row, "sender_name"),
            value_str(row, "first_name"),
            value_str(row, "last_name"),
            value_str(row, "username"),
        )
        .unwrap_or_else(|| "Unknown".to_string());
        let media = media_by_message
            .get(&message_id)
            .cloned()
            .unwrap_or_default();
        let text_rows = versions_by_message
            .get(&message_id)
            .cloned()
            .unwrap_or_default();
        let media_version_rows = media_versions_by_message
            .get(&message_id)
            .cloned()
            .unwrap_or_default();
        let versions = export_versions(&text_rows, &media_version_rows);
        let mut message = Map::new();
        message.insert("id".into(), row.get("id").cloned().unwrap_or(Value::Null));
        message.insert(
            "date".into(),
            row.get("date").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "sender".into(),
            json!({
                "name": name,
                "username": row.get("username").cloned().unwrap_or(Value::Null),
            }),
        );
        message.insert(
            "text".into(),
            row.get("text").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "is_outgoing".into(),
            Value::Bool(value_bool(row, "is_outgoing")),
        );
        message.insert(
            "reply_to".into(),
            row.get("reply_to_msg_id").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "is_deleted".into(),
            Value::Bool(value_bool(row, "is_deleted")),
        );
        message.insert(
            "deleted_at".into(),
            row.get("deleted_at").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "edit_date".into(),
            row.get("edit_date").cloned().unwrap_or(Value::Null),
        );
        message.insert(
            "edit_hide".into(),
            row.get("edit_hide").cloned().unwrap_or(Value::Null),
        );
        message.insert("media".into(), Value::Array(media));
        let mut payload = Map::new();
        for key in METADATA_ONLY_MEDIA_TYPES {
            if let Some(value) = export_instance_name(&raw_data, key) {
                payload.insert(key.to_string(), value.clone());
            }
        }
        if !payload.is_empty() {
            message.insert("media_payload".into(), Value::Object(payload));
        }
        if let Some(transcripts) = transcripts_by_message.get(&message_id) {
            message.insert("transcripts".into(), Value::Array(transcripts.clone()));
        }
        message.insert("versions".into(), Value::Array(versions));
        message.insert(
            "reaction_history".into(),
            Value::Array(
                reactions_by_message
                    .get(&message_id)
                    .cloned()
                    .unwrap_or_default(),
            ),
        );
        message.insert(
            "snapshots".into(),
            Value::Array(
                snapshots_by_message
                    .get(&message_id)
                    .cloned()
                    .unwrap_or_default(),
            ),
        );
        messages.push(Value::Object(message));
    }

    if export_format == "html" {
        let zip_bytes = build_html_zip(&chat_row, &messages)?;
        let filename = format!("{safe_name}_export.zip");
        let encoded = urlencoding::encode(&filename).into_owned();
        let disposition = format!("attachment; filename*=UTF-8''{encoded}");
        let mut response = (
            [(header::CONTENT_TYPE, "application/zip")],
            axum::body::Body::from(zip_bytes),
        )
            .into_response();
        if let Ok(value) = HeaderValue::from_str(&disposition) {
            response
                .headers_mut()
                .insert(header::CONTENT_DISPOSITION, value);
        }
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
        );
        return Ok(response);
    }

    let mut export = Map::new();
    export.insert(
        "chat".into(),
        json!({
            "id": chat_row.get("id").cloned().unwrap_or(Value::Null),
            "ref": chat_row.get("ref").cloned().unwrap_or(Value::Null),
            "type": chat_row.get("type").cloned().unwrap_or(Value::Null),
            "title": chat_row.get("title").cloned().unwrap_or(Value::Null),
            "username": chat_row.get("username").cloned().unwrap_or(Value::Null),
        }),
    );
    if query.from_date.is_some() || query.to_date.is_some() || changed_since.is_some() {
        let mut filters = Map::new();
        filters.insert(
            "from".to_string(),
            query
                .from_date
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        filters.insert(
            "to".to_string(),
            query
                .to_date
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        if let Some(changed) = changed_since {
            filters.insert(
                "changed_since".to_string(),
                Value::String(crate::util::format_naive(&changed)),
            );
        }
        export.insert("filters".into(), Value::Object(filters));
    }
    export.insert("messages".into(), Value::Array(messages));
    let filename = format!("{safe_name}_export.json");
    let encoded = urlencoding::encode(&filename).into_owned();
    let disposition = format!("attachment; filename*=UTF-8''{encoded}");
    let mut response = Json(Value::Object(export)).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    if let Ok(value) = HeaderValue::from_str(&disposition) {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok(response)
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;

    fn naive(
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
    ) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(year, month, day)
            .and_then(|date| date.and_hms_opt(hour, minute, second))
            .expect("valid datetime")
    }

    #[test]
    fn maximum_iso_end_date_means_no_upper_bound() {
        // Python clamps `to=9999-12-31` to `datetime.max`; the exclusive bound
        // must include every message the archive can hold (the SQLite text
        // comparison would otherwise sit below year 2026).
        let bound = parse_export_bound("9999-12-31", "to", true).ok().unwrap();
        assert_eq!(bound, python_datetime_max());
        assert!(naive(9999, 12, 31, 12, 0, 0) < bound);
        assert!(naive(2026, 3, 1, 12, 30, 0) < bound);

        // The CLI helper clamps the same way.
        assert_eq!(
            exclusive_end_after_day(naive(9999, 12, 31, 0, 0, 0)),
            python_datetime_max()
        );
    }

    #[test]
    fn ordinary_bounds_keep_their_semantics() {
        // A bare end date still means "through that whole day".
        assert_eq!(
            parse_export_bound("2026-03-01", "to", true).ok().unwrap(),
            naive(2026, 3, 2, 0, 0, 0)
        );
        // A full-timestamp end stays exclusive and unshifted.
        assert_eq!(
            parse_export_bound("2026-03-01T12:10:00", "to", true)
                .ok()
                .unwrap(),
            naive(2026, 3, 1, 12, 10, 0)
        );
        // `from` never gains a day.
        assert_eq!(
            parse_export_bound("2026-03-01", "from", false)
                .ok()
                .unwrap(),
            naive(2026, 3, 1, 0, 0, 0)
        );
    }

    #[test]
    fn global_search_sides_union_message_and_transcript_keys() {
        // Restricted scope: the planner needs the FTS-outer shape or it scans
        // every message in the visible chats for a 0-hit query.
        let scope = ChatScope {
            ids: Some(HashSet::from([1_i64])),
            ..ChatScope::default()
        };
        let sides = global_search_side_sqls("benchmark", &scope, true, Backend::Sqlite);
        assert_eq!(sides.len(), 2);
        assert!(sides[0].0.contains("messages_fts"));
        assert!(sides[1].0.contains("media_transcripts_fts"));
        // The transcript side is a separate key set, never an OR in the
        // message predicate.
        assert!(!sides[0].0.contains("media_transcripts"));
        // Both sides pin the FTS virtual table as the outer loop, then carry
        // the materialised fold guard and predicate.
        assert!(sides[0].0.contains("CROSS JOIN messages m"));
        assert!(sides[1].0.contains("CROSS JOIN media_transcripts mt"));
        assert!(sides[0].0.contains("foldable.any_fold"));
        assert!(sides[1].0.contains("foldable.any_fold"));
        assert!(sides[0].0.contains("lower_copy"));
        assert!(sides[1].0.contains("lower_copy"));
    }

    #[test]
    fn global_search_sides_keep_the_original_plan_when_unrestricted() {
        let scope = ChatScope::default();
        let sides = global_search_side_sqls("benchmark", &scope, true, Backend::Sqlite);
        assert!(!sides[0].0.contains("CROSS JOIN messages m"));
        assert!(
            sides[0]
                .0
                .contains("m.rowid IN (SELECT rowid FROM messages_fts")
        );
    }

    #[test]
    fn global_search_sides_drop_transcripts_for_no_download() {
        let scope = ChatScope::default();
        let sides = global_search_side_sqls("lighthouse", &scope, false, Backend::Sqlite);
        assert_eq!(sides.len(), 1);
        assert!(sides[0].0.contains("messages_fts"));
        assert!(!sides[0].0.contains("media_transcripts"));
        assert_eq!(sides[0].1.len(), 1);
    }

    #[test]
    fn global_search_sides_guard_the_fold_in_the_same_statement() {
        let scope = ChatScope {
            accounts: Some(HashSet::from([1_i64])),
            ..ChatScope::default()
        };
        let sides = global_search_side_sqls("benchmark", &scope, false, Backend::Sqlite);
        assert!(sides[0].0.contains("foldable.any_fold"));
        assert!(sides[0].0.contains("lower_copy"));
        // One bind for the outer chat scope, one for the lower-copy scope, one
        // for the FTS query. The fold guard itself has no bind.
        assert_eq!(sides[0].1.len(), 3);
    }

    #[test]
    fn global_search_sides_carry_the_python_via_transcript_marker() {
        let scope = ChatScope::default();
        let sides = global_search_side_sqls("benchmark", &scope, true, Backend::Sqlite);
        assert_eq!(sides.len(), 2);
        assert!(sides[0].0.contains("0 AS via_transcript"));
        assert!(sides[1].0.contains("1 AS via_transcript"));
    }

    #[test]
    fn a_wordless_global_search_has_no_fts_query() {
        // Python `search_has_words` answers an empty page for these; the route
        // must not fall back to a whole-archive LIKE scan.
        for query in ["!!!", "🙂", "...", "—"] {
            assert!(fts_match_query(query).is_none(), "{query}");
        }
        for query in ["a", "covid-19", "foo_bar", "中文"] {
            assert!(fts_match_query(query).is_some(), "{query}");
        }
    }

    #[test]
    fn global_search_validation_rejects_out_of_range_values() {
        assert!(validate_global_search(None, None, None).is_err());
        assert!(validate_global_search(Some(""), None, None).is_err());
        assert!(validate_global_search(Some(&"x".repeat(501)), None, None).is_err());
        assert!(validate_global_search(Some("hello"), Some(0), None).is_err());
        assert!(validate_global_search(Some("hello"), Some(101), None).is_err());
        assert!(validate_global_search(Some("hello"), None, Some(-1)).is_err());
        assert!(validate_global_search(Some("hello"), None, Some(5001)).is_err());

        assert_eq!(
            validate_global_search(Some("hello"), None, None),
            Ok(("hello".to_string(), 20, 0))
        );
        assert_eq!(
            validate_global_search(Some(" "), Some(100), Some(5000)),
            Ok((" ".to_string(), 100, 5000))
        );
    }

    #[test]
    fn global_search_count_caps_each_side_then_the_union() {
        let sides = vec![
            "SELECT 1 AS account_id, 2 AS chat_id, 3 AS id".to_string(),
            "SELECT 4 AS account_id, 5 AS chat_id, 6 AS id".to_string(),
        ];
        let sql = global_search_count_sql(&sides);
        assert_eq!(sql.matches("LIMIT 10000").count(), 3);
        assert!(sql.contains("UNION"));
        assert!(sql.starts_with("SELECT count(*) AS total FROM (SELECT account_id"));

        let one = global_search_count_sql(&sides[..1]);
        assert_eq!(one.matches("LIMIT 10000").count(), 1);
        assert!(!one.contains("UNION"));
    }

    #[test]
    fn accepts_gzip_only_when_the_client_does() {
        let mut headers = HeaderMap::new();
        assert!(!accepts_gzip(&headers));
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        assert!(!accepts_gzip(&headers));
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("br, gzip;q=0"),
        );
        assert!(!accepts_gzip(&headers));
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("br;q=1, gzip;q=0.5"),
        );
        assert!(accepts_gzip(&headers));
        headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("*"));
        assert!(accepts_gzip(&headers));
    }

    #[test]
    fn sqlite_chat_search_pins_fts_as_the_outer_loop() {
        let filter_binds = vec![Bind::I64(7), Bind::I64(8)];
        let sides = chat_search_side_sqls(
            "benchmark",
            "m.chat_id = ? AND m.account_id = ?",
            &filter_binds,
            true,
            Backend::Sqlite,
        );
        assert_eq!(sides.len(), 2);
        assert!(sides[0].0.contains("CROSS JOIN messages m"));
        assert!(sides[0].0.contains("messages_fts MATCH"));
        assert!(sides[1].0.contains("CROSS JOIN media_transcripts mt"));
        // One FTS bind plus the two shared filter binds, in SQL text order.
        assert_eq!(sides[0].1.len(), 3);
        assert_eq!(sides[1].1.len(), 3);
    }

    async fn memory_viewer_db() -> Database {
        use sqlx::sqlite::SqlitePoolOptions;
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        for statement in [
            "CREATE TABLE messages (\
             account_id INTEGER NOT NULL, chat_id INTEGER NOT NULL, id INTEGER NOT NULL, \
             reply_to_top_id INTEGER, is_deleted INTEGER DEFAULT 0, edit_date TEXT, \
             edit_hide INTEGER, raw_data TEXT)",
            "CREATE TABLE media (\
             account_id INTEGER NOT NULL, id TEXT NOT NULL, chat_id INTEGER, \
             message_id INTEGER, type TEXT, downloaded INTEGER NOT NULL, \
             download_attempts INTEGER DEFAULT 0, skip_reason TEXT)",
        ] {
            sqlx::query(statement).execute(&pool).await.expect("schema");
        }
        Database {
            sqlite: Some(pool),
            postgres: None,
            backend: Backend::Sqlite,
        }
    }

    fn test_chat() -> ChatContext {
        ChatContext {
            account_id: 1,
            chat_id: 10,
            reference: "c10".to_string(),
            kind: None,
        }
    }

    async fn insert_message(db: &Database, id: i64) {
        insert_message_with_raw(db, id, None).await;
    }

    async fn insert_message_with_raw(db: &Database, id: i64, raw_data: Option<&str>) {
        db.execute(
            "INSERT INTO messages (account_id, chat_id, id, raw_data) VALUES (1, 10, ?, ?)",
            &[Bind::I64(id), Bind::opt_text(raw_data)],
        )
        .await
        .expect("message");
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_media(
        db: &Database,
        id: &str,
        message_id: i64,
        kind: &str,
        downloaded: bool,
        attempts: i64,
        skip: Option<&str>,
    ) {
        db.execute(
            "INSERT INTO media \
             (account_id, id, chat_id, message_id, type, downloaded, download_attempts, skip_reason) \
             VALUES (1, ?, 10, ?, ?, ?, ?, ?)",
            &[
                Bind::text(id),
                Bind::I64(message_id),
                Bind::text(kind),
                Bind::I64(i64::from(downloaded)),
                Bind::I64(attempts),
                Bind::opt_text(skip),
            ],
        )
        .await
        .expect("media");
    }

    async fn visible_message_ids(db: &Database, hide_pending_media: bool) -> Vec<i64> {
        visible_message_ids_with(db, hide_pending_media, false).await
    }

    async fn visible_message_ids_with(
        db: &Database,
        hide_pending_media: bool,
        hide_service: bool,
    ) -> Vec<i64> {
        let (clauses, binds) = message_page_filters(
            &test_chat(),
            None,
            false,
            false,
            hide_pending_media,
            hide_service,
            5,
            Backend::Sqlite,
        );
        let sql = format!(
            "SELECT m.id FROM messages m WHERE {} ORDER BY m.id",
            clauses.join(" AND ")
        );
        db.fetch_all(&sql, &binds)
            .await
            .expect("filtered page")
            .iter()
            .filter_map(|row| value_i64(row, "id"))
            .collect()
    }

    #[tokio::test]
    async fn pending_media_filter_off_returns_every_message() {
        let db = memory_viewer_db().await;
        for id in 1..=4 {
            insert_message(&db, id).await;
        }
        insert_media(&db, "msg_2_video", 2, "video", false, 0, None).await;

        assert_eq!(visible_message_ids(&db, false).await, vec![1, 2, 3, 4]);
    }

    #[tokio::test]
    async fn pending_media_filter_hides_only_actionable_rows() {
        let db = memory_viewer_db().await;
        for id in 1..=7 {
            insert_message(&db, id).await;
        }
        // No media row: plain text stays visible.
        // Pending, attempts left: hidden.
        insert_media(&db, "msg_2_video", 2, "video", false, 0, None).await;
        // Downloaded: visible regardless of the old attempt counter.
        insert_media(&db, "msg_3_photo", 3, "photo", true, 2, None).await;
        // Terminal operator/filter decision: visible, never redownloaded.
        insert_media(&db, "msg_4_doc", 4, "document", false, 1, Some("oversize")).await;
        // Metadata-only kind: no file, visible.
        insert_media(&db, "msg_5_poll", 5, "poll", false, 0, None).await;
        // Attempt cap reached: terminal for the sweep, visible.
        insert_media(&db, "msg_6_video", 6, "video", false, 5, None).await;
        // One attempt left: still actionable, hidden.
        insert_media(&db, "msg_7_video", 7, "video", false, 4, None).await;

        assert_eq!(visible_message_ids(&db, true).await, vec![1, 3, 4, 5, 6]);
    }

    #[tokio::test]
    async fn pending_media_filter_checks_every_media_row_of_a_message() {
        let db = memory_viewer_db().await;
        for id in 1..=4 {
            insert_message(&db, id).await;
        }
        // One finished file and one actionable file: hidden.
        insert_media(&db, "msg_2_photo", 2, "photo", true, 0, None).await;
        insert_media(&db, "msg_2_video", 2, "video", false, 0, None).await;
        // Every row is finished: visible.
        insert_media(&db, "msg_3_photo", 3, "photo", true, 0, None).await;
        insert_media(&db, "msg_3_doc", 3, "document", true, 0, None).await;
        // Metadata-only plus an actionable row: hidden.
        insert_media(&db, "msg_4_poll", 4, "poll", false, 0, None).await;
        insert_media(&db, "msg_4_video", 4, "video", false, 0, None).await;

        assert_eq!(visible_message_ids(&db, true).await, vec![1, 3]);
    }

    #[test]
    fn pending_media_filter_binds_every_dynamic_value() {
        let (clause, binds) = pending_media_message_filter(7);
        assert!(clause.starts_with("NOT EXISTS (SELECT 1 FROM media md"));
        assert!(clause.contains("md.message_id = m.id"));
        assert!(clause.contains("COALESCE(md.download_attempts, 0) < ?"));
        // No user input reaches the SQL text: one placeholder per bind, in the
        // same order as the predicate (attempt cap first, then the kind list).
        assert_eq!(clause.matches('?').count(), binds.len());
        assert_eq!(binds.len(), 1 + METADATA_ONLY_MEDIA_TYPES.len());
        match &binds[0] {
            Bind::I64(value) => assert_eq!(*value, 7),
            other => panic!("attempt cap must be an integer bind: {other:?}"),
        }
        for (bind, kind) in binds[1..].iter().zip(METADATA_ONLY_MEDIA_TYPES) {
            match bind {
                Bind::Text(value) => assert_eq!(value, kind),
                other => panic!("metadata-only kind must be a text bind: {other:?}"),
            }
        }
    }

    #[test]
    fn pending_media_filter_keeps_search_count_binds_aligned() {
        let (sql, binds) = chat_count_filters(
            &test_chat(),
            None,
            None,
            false,
            false,
            true,
            false,
            5,
            true,
            Backend::Sqlite,
        );
        assert!(sql.contains("NOT EXISTS (SELECT 1 FROM media md"));
        assert_eq!(sql.matches('?').count(), binds.len());
    }

    #[test]
    fn combined_search_count_filter_includes_both_clauses() {
        let (sql, binds) = chat_count_filters(
            &test_chat(),
            None,
            None,
            false,
            false,
            true,
            true,
            5,
            true,
            Backend::Sqlite,
        );
        assert!(sql.contains("NOT EXISTS (SELECT 1 FROM media md"));
        assert!(sql.contains("json_extract(m.raw_data, '$.action_type') IS NULL"));
        // The service clause adds no placeholder; the media predicate's binds
        // still line up with the SQL text.
        assert_eq!(sql.matches('?').count(), binds.len());
    }

    #[tokio::test]
    async fn service_filter_off_returns_service_messages() {
        let db = memory_viewer_db().await;
        insert_message_with_raw(&db, 1, Some(r#"{"action_type":"chat_add_user"}"#)).await;
        insert_message(&db, 2).await;
        insert_message_with_raw(&db, 3, Some(r#"{"foo":"bar"}"#)).await;

        assert_eq!(
            visible_message_ids_with(&db, false, false).await,
            vec![1, 2, 3]
        );
    }

    #[tokio::test]
    async fn service_filter_hides_only_action_type_rows() {
        let db = memory_viewer_db().await;
        insert_message(&db, 1).await;
        insert_message_with_raw(&db, 2, Some(r#"{"action_type":"chat_joined_by_request"}"#)).await;
        insert_message_with_raw(&db, 3, Some(r#"{"foo":"bar"}"#)).await;
        insert_message_with_raw(&db, 4, Some("{}")).await;
        insert_message_with_raw(&db, 5, Some(r#"{"action_type":null}"#)).await;
        insert_message_with_raw(
            &db,
            6,
            Some(r#"{"action_type":"chat_add_user","from_id":7}"#),
        )
        .await;
        // A valid JSON array has no object key: `json_extract` yields NULL.
        insert_message_with_raw(&db, 7, Some("[]")).await;

        assert_eq!(
            visible_message_ids_with(&db, false, true).await,
            vec![1, 3, 4, 5, 7]
        );
    }

    #[tokio::test]
    async fn service_and_pending_filters_compose() {
        let db = memory_viewer_db().await;
        insert_message(&db, 1).await;
        insert_message(&db, 2).await;
        insert_media(&db, "msg_2_video", 2, "video", false, 0, None).await;
        insert_message_with_raw(&db, 3, Some(r#"{"action_type":"chat_joined_by_link"}"#)).await;
        insert_message_with_raw(&db, 4, Some(r#"{"action_type":"chat_add_user"}"#)).await;
        insert_media(&db, "msg_4_video", 4, "video", false, 0, None).await;
        insert_message(&db, 5).await;
        insert_media(&db, "msg_5_photo", 5, "photo", true, 0, None).await;
        insert_message(&db, 6).await;
        insert_message_with_raw(&db, 7, Some("{}")).await;
        insert_message_with_raw(&db, 8, Some(r#"{"foo":"bar"}"#)).await;

        // Service only: 3 and 4 have action_type; 2 is an ordinary pending row.
        assert_eq!(
            visible_message_ids_with(&db, false, true).await,
            vec![1, 2, 5, 6, 7, 8]
        );
        // Pending only: 2 and 4 wait for media; 3 is a service row with no media.
        assert_eq!(
            visible_message_ids_with(&db, true, false).await,
            vec![1, 3, 5, 6, 7, 8]
        );
        // Both: only the ordinary, terminal or non-service rows remain.
        assert_eq!(
            visible_message_ids_with(&db, true, true).await,
            vec![1, 5, 6, 7, 8]
        );
    }

    #[test]
    fn combined_filters_keep_sql_and_binds_in_order() {
        let (clauses, binds) = message_page_filters(
            &test_chat(),
            Some(3),
            false,
            false,
            true,
            true,
            5,
            Backend::Sqlite,
        );
        let sql = clauses.join(" AND ");
        // chat, account, topic, then the pending predicate and its type list.
        assert_eq!(binds.len(), 3 + 1 + METADATA_ONLY_MEDIA_TYPES.len());
        assert_eq!(sql.matches('?').count(), binds.len());
        let pending = sql
            .find("NOT EXISTS (SELECT 1 FROM media md")
            .expect("pending");
        let service = sql.find("json_extract(m.raw_data").expect("service");
        assert!(pending < service);
    }

    #[test]
    fn service_filter_sql_matches_each_backend() {
        assert_eq!(
            service_message_filter_clause(Backend::Sqlite),
            "json_extract(m.raw_data, '$.action_type') IS NULL"
        );
        assert_eq!(
            service_message_filter_clause(Backend::Postgres),
            "(m.raw_data::jsonb ->> 'action_type') IS NULL"
        );
    }
}
