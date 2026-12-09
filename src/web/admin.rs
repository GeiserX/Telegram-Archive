//! Master-only admin API: viewer accounts, share tokens, chats, audit log,
//! app settings and "end every session".
//!
//! The Python viewer (`telegram_archive/web/main.py`, admin section) is the
//! behavioural reference. JSON shapes, validation messages and audit actions
//! are kept identical.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use rand::Rng;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

use super::auth::MasterUser;
use super::state::{self, AUTH_COOKIE, AppState};
use crate::db::{Bind, Database};
use crate::util;

const INTERNAL_ERROR: &str = "Internal Server Error";
const LEGACY_GRANT_KEY: &str = "allowed_chat_ids is no longer accepted; send allowed_chat_refs";
const MIN_USERNAME: usize = 3;
const MIN_PASSWORD: usize = 8;
const MAX_GRANT_REF: usize = 64;
const PASSWORD_ROUNDS: u32 = 600_000;

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn bad_request(detail: &str) -> Response {
    super::json_error(StatusCode::BAD_REQUEST, detail)
}

fn not_found(detail: &str) -> Response {
    super::json_error(StatusCode::NOT_FOUND, detail)
}

fn internal_error() -> Response {
    super::json_error(StatusCode::INTERNAL_SERVER_ERROR, INTERNAL_ERROR)
}

/// Parse a JSON object body. Python answers 400 when `request.json()` fails.
fn parse_json_object(body: &Bytes) -> std::result::Result<Value, Response> {
    let value: Value = serde_json::from_slice(body).map_err(|_| bad_request("Invalid JSON"))?;
    if !value.is_object() {
        return Err(bad_request("Invalid JSON"));
    }
    Ok(value)
}

/// Python truthiness (`if value:`), used for `is_active` / `no_download`.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(boolean) => *boolean,
        Value::Number(number) => number.as_f64().map(|n| n != 0.0).unwrap_or(false),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Python `str(value)` for the settings endpoint.
fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Null => "None".to_string(),
        other => other.to_string(),
    }
}

fn contains_key(value: &Value, key: &str) -> bool {
    value.get(key).is_some()
}

fn reject_legacy_grant_key(data: &Value) -> std::result::Result<(), Response> {
    if contains_key(data, "allowed_chat_ids") {
        return Err(bad_request(LEGACY_GRANT_KEY));
    }
    Ok(())
}

fn row_text(row: &Value, key: &str) -> Option<String> {
    row.get(key)
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::rng().fill(&mut buf[..]);
    hex::encode(buf)
}

/// `parse_entitlement_column`: NULL means unrestricted, anything unreadable
/// means the empty set. The whole list must consist of the right element type.
fn stored_grant_list(raw: Option<&Value>, accounts: bool) -> Value {
    let Some(raw) = raw else {
        return Value::Null;
    };
    if raw.is_null() {
        return Value::Null;
    }
    let Value::String(text) = raw else {
        return Value::Array(Vec::new());
    };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) else {
        return Value::Array(Vec::new());
    };
    if accounts {
        let mut values = Vec::with_capacity(items.len());
        for item in &items {
            match item {
                Value::Number(number) => match number.as_i64() {
                    Some(id) => values.push(id),
                    None => return Value::Array(Vec::new()),
                },
                _ => return Value::Array(Vec::new()),
            }
        }
        values.sort_unstable();
        values.dedup();
        Value::Array(values.into_iter().map(Value::from).collect())
    } else {
        let mut values = Vec::with_capacity(items.len());
        for item in &items {
            match item {
                Value::String(reference) => values.push(reference.clone()),
                _ => return Value::Array(Vec::new()),
            }
        }
        values.sort();
        values.dedup();
        Value::Array(values.into_iter().map(Value::String).collect())
    }
}

/// `_accounts_grant_json`: None (unrestricted), or a JSON list of account ids.
fn accounts_grant_json(value: Option<&Value>) -> std::result::Result<Option<String>, Response> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(items) = value.as_array() else {
        return Err(bad_request("Invalid account id format"));
    };
    let mut ids: Vec<i64> = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Value::Number(number) => {
                if let Some(id) = number.as_i64() {
                    ids.push(id);
                } else if let Some(float) = number.as_f64() {
                    if !float.is_finite() {
                        return Err(bad_request("Invalid account id format"));
                    }
                    ids.push(float as i64);
                } else {
                    return Err(bad_request("Invalid account id format"));
                }
            }
            Value::String(text) => match text.trim().parse::<i64>() {
                Ok(id) => ids.push(id),
                Err(_) => return Err(bad_request("Invalid account id format")),
            },
            Value::Bool(boolean) => ids.push(if *boolean { 1 } else { 0 }),
            _ => return Err(bad_request("Invalid account id format")),
        }
    }
    ids.sort_unstable();
    ids.dedup();
    let encoded = serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_string());
    Ok(Some(encoded))
}

/// `_refs_grant_json`: None (unrestricted), or a JSON list of chat refs.
fn refs_grant_json(value: Option<&Value>) -> std::result::Result<Option<String>, Response> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(items) = value.as_array() else {
        return Err(bad_request("Invalid chat ref format"));
    };
    let mut refs: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let Value::String(reference) = item else {
            return Err(bad_request("Invalid chat ref format"));
        };
        let chars = reference.chars().count();
        if chars == 0 || chars > MAX_GRANT_REF {
            return Err(bad_request("Invalid chat ref format"));
        }
        refs.push(reference.clone());
    }
    refs.sort();
    refs.dedup();
    let encoded = serde_json::to_string(&refs).unwrap_or_else(|_| "[]".to_string());
    Ok(Some(encoded))
}

fn viewer_json(row: &Value, include_meta: bool) -> Value {
    let mut object = Map::new();
    object.insert("id".into(), row.get("id").cloned().unwrap_or(Value::Null));
    object.insert(
        "username".into(),
        row.get("username").cloned().unwrap_or(Value::Null),
    );
    object.insert(
        "allowed_accounts".into(),
        stored_grant_list(row.get("allowed_accounts"), true),
    );
    object.insert(
        "allowed_chat_refs".into(),
        stored_grant_list(row.get("allowed_chat_refs"), false),
    );
    object.insert(
        "is_active".into(),
        row.get("is_active").cloned().unwrap_or(Value::from(0)),
    );
    object.insert(
        "no_download".into(),
        row.get("no_download").cloned().unwrap_or(Value::from(0)),
    );
    if include_meta {
        object.insert(
            "created_by".into(),
            row.get("created_by").cloned().unwrap_or(Value::Null),
        );
        object.insert(
            "created_at".into(),
            row.get("created_at").cloned().unwrap_or(Value::Null),
        );
        object.insert(
            "updated_at".into(),
            row.get("updated_at").cloned().unwrap_or(Value::Null),
        );
    }
    Value::Object(object)
}

fn token_json(row: &Value, include_meta: bool) -> Value {
    let mut object = Map::new();
    object.insert("id".into(), row.get("id").cloned().unwrap_or(Value::Null));
    object.insert(
        "label".into(),
        row.get("label").cloned().unwrap_or(Value::Null),
    );
    if include_meta {
        object.insert(
            "created_by".into(),
            row.get("created_by").cloned().unwrap_or(Value::Null),
        );
        object.insert(
            "allowed_accounts".into(),
            stored_grant_list(row.get("allowed_accounts"), true),
        );
    }
    object.insert(
        "allowed_chat_refs".into(),
        stored_grant_list(row.get("allowed_chat_refs"), false),
    );
    object.insert(
        "is_revoked".into(),
        row.get("is_revoked").cloned().unwrap_or(Value::from(0)),
    );
    object.insert(
        "no_download".into(),
        row.get("no_download").cloned().unwrap_or(Value::from(0)),
    );
    object.insert(
        "expires_at".into(),
        row.get("expires_at").cloned().unwrap_or(Value::Null),
    );
    if include_meta {
        object.insert(
            "last_used_at".into(),
            row.get("last_used_at").cloned().unwrap_or(Value::Null),
        );
        object.insert(
            "use_count".into(),
            row.get("use_count").cloned().unwrap_or(Value::from(0)),
        );
        object.insert(
            "created_at".into(),
            row.get("created_at").cloned().unwrap_or(Value::Null),
        );
    }
    Value::Object(object)
}

async fn audit_admin(
    state: &AppState,
    user: &MasterUser,
    headers: &HeaderMap,
    action: &str,
    endpoint: &str,
) {
    let ip = state::client_ip(headers);
    // Match the adapter's column-width clamping (PostgreSQL rejects overflow).
    let action = util::truncate_chars(action, 100);
    let endpoint = util::truncate_chars(endpoint, 255);
    state
        .audit(
            &user.0.username,
            "master",
            &action,
            &endpoint,
            Some(&ip),
            None,
        )
        .await;
}

fn cookie_or_none(headers: &HeaderMap) -> Option<String> {
    state::cookie_value(headers, AUTH_COOKIE)
}

fn clear_auth_cookie() -> HeaderValue {
    HeaderValue::from_static("viewer_auth=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0")
}

// ---------------------------------------------------------------------------
// Viewers
// ---------------------------------------------------------------------------

pub async fn list_viewers(State(state): State<AppState>, _user: MasterUser) -> Response {
    match state
        .db
        .fetch_all(
            "SELECT * FROM viewer_accounts ORDER BY created_at DESC, id DESC",
            &[],
        )
        .await
    {
        Ok(rows) => {
            let viewers: Vec<Value> = rows.iter().map(|row| viewer_json(row, true)).collect();
            axum::Json(json!({ "viewers": viewers })).into_response()
        }
        Err(_) => internal_error(),
    }
}

pub async fn create_viewer(
    State(state): State<AppState>,
    user: MasterUser,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let data = match parse_json_object(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Err(response) = reject_legacy_grant_key(&data) {
        return response;
    }

    let username = data
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let password = data
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let is_active = data.get("is_active").map(truthy).unwrap_or(true);
    let no_download = data.get("no_download").map(truthy).unwrap_or(false);

    if username.chars().count() < MIN_USERNAME {
        return bad_request("Username must be at least 3 characters");
    }
    if password.chars().count() < MIN_PASSWORD {
        return bad_request("Password must be at least 8 characters");
    }
    if state.auth_enabled()
        && !state.cfg.viewer_username.is_empty()
        && username.eq_ignore_ascii_case(&state.cfg.viewer_username)
    {
        return super::json_error(
            StatusCode::CONFLICT,
            "Username conflicts with master account",
        );
    }

    match fetch_viewer_by_username(&state.db, &username).await {
        Ok(Some(_)) => return super::json_error(StatusCode::CONFLICT, "Username already exists"),
        Ok(None) => {}
        Err(_) => return internal_error(),
    }

    let accounts_json = match accounts_grant_json(data.get("allowed_accounts")) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let refs_json = match refs_grant_json(data.get("allowed_chat_refs")) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let restricted = accounts_json.is_some() || refs_json.is_some();
    let legacy = if restricted { Some("[]") } else { None };

    let salt = random_hex(32);
    let hash_password = password.clone();
    let hash_salt = salt.clone();
    let password_hash = match tokio::task::spawn_blocking(move || {
        util::pbkdf2_password(&hash_password, &hash_salt, PASSWORD_ROUNDS)
    })
    .await
    {
        Ok(hash) => hash,
        Err(_) => return internal_error(),
    };
    let now = util::now_naive();

    if state
        .db
        .execute(
            "INSERT INTO viewer_accounts (username, password_hash, salt, allowed_chat_ids, allowed_accounts, allowed_chat_refs, is_active, no_download, created_by, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            &[
                Bind::text(&username),
                Bind::text(&password_hash),
                Bind::text(&salt),
                Bind::opt_text(legacy),
                Bind::opt_text(accounts_json),
                Bind::opt_text(refs_json),
                Bind::I64(if is_active { 1 } else { 0 }),
                Bind::I64(if no_download { 1 } else { 0 }),
                Bind::text(&user.0.username),
                Bind::Date(now),
                Bind::Date(now),
            ],
        )
        .await
        .is_err()
    {
        return internal_error();
    }

    let account = match fetch_viewer_by_username(&state.db, &username).await {
        Ok(Some(row)) => row,
        _ => return internal_error(),
    };
    audit_admin(
        &state,
        &user,
        &headers,
        "viewer_created",
        "/api/admin/viewers",
    )
    .await;

    let mut response = viewer_json(&account, false);
    if let Value::Object(map) = &mut response {
        map.remove("created_by");
        map.remove("created_at");
        map.remove("updated_at");
    }
    axum::Json(response).into_response()
}

pub async fn update_viewer(
    State(state): State<AppState>,
    user: MasterUser,
    headers: HeaderMap,
    Path(viewer_id): Path<i64>,
    body: Bytes,
) -> Response {
    let data = match parse_json_object(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Err(response) = reject_legacy_grant_key(&data) {
        return response;
    }

    let existing = match state
        .db
        .fetch_one(
            "SELECT * FROM viewer_accounts WHERE id = ? LIMIT 1",
            &[Bind::I64(viewer_id)],
        )
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return not_found("Viewer not found"),
        Err(_) => return internal_error(),
    };
    let existing_username = row_text(&existing, "username").unwrap_or_default();

    let mut assignments: Vec<String> = Vec::new();
    let mut binds: Vec<Bind> = Vec::new();
    let mut final_accounts = row_text(&existing, "allowed_accounts");
    let mut final_refs = row_text(&existing, "allowed_chat_refs");
    let mut grants_changed = false;

    if let Some(value) = data.get("password") {
        if let Value::String(text) = value {
            if !text.is_empty() {
                let password = text.trim();
                if password.chars().count() < MIN_PASSWORD {
                    return bad_request("Password must be at least 8 characters");
                }
                let salt = random_hex(32);
                let hash_password = password.to_string();
                let hash_salt = salt.clone();
                let password_hash = match tokio::task::spawn_blocking(move || {
                    util::pbkdf2_password(&hash_password, &hash_salt, PASSWORD_ROUNDS)
                })
                .await
                {
                    Ok(hash) => hash,
                    Err(_) => return internal_error(),
                };
                assignments.push("password_hash = ?".into());
                binds.push(Bind::text(password_hash));
                assignments.push("salt = ?".into());
                binds.push(Bind::text(salt));
            }
        } else if truthy(value) {
            return bad_request("Password must be at least 8 characters");
        }
    }

    if contains_key(&data, "allowed_accounts") {
        match accounts_grant_json(data.get("allowed_accounts")) {
            Ok(value) => {
                final_accounts = value.clone();
                assignments.push("allowed_accounts = ?".into());
                binds.push(Bind::opt_text(value));
                grants_changed = true;
            }
            Err(response) => return response,
        }
    }
    if contains_key(&data, "allowed_chat_refs") {
        match refs_grant_json(data.get("allowed_chat_refs")) {
            Ok(value) => {
                final_refs = value.clone();
                assignments.push("allowed_chat_refs = ?".into());
                binds.push(Bind::opt_text(value));
                grants_changed = true;
            }
            Err(response) => return response,
        }
    }
    if grants_changed {
        let tombstone = if final_accounts.is_some() || final_refs.is_some() {
            Some("[]".to_string())
        } else {
            None
        };
        assignments.push("allowed_chat_ids = ?".into());
        binds.push(Bind::opt_text(tombstone));
    }

    if let Some(value) = data.get("is_active") {
        assignments.push("is_active = ?".into());
        binds.push(Bind::I64(if truthy(value) { 1 } else { 0 }));
    }
    if let Some(value) = data.get("no_download") {
        assignments.push("no_download = ?".into());
        binds.push(Bind::I64(if truthy(value) { 1 } else { 0 }));
    }

    if assignments.is_empty() {
        return bad_request("No fields to update");
    }

    assignments.push("updated_at = ?".into());
    binds.push(Bind::Date(util::now_naive()));
    binds.push(Bind::I64(viewer_id));
    let sql = format!(
        "UPDATE viewer_accounts SET {} WHERE id = ?",
        assignments.join(", ")
    );
    if state.db.execute(&sql, &binds).await.is_err() {
        return internal_error();
    }

    let account = match state
        .db
        .fetch_one(
            "SELECT * FROM viewer_accounts WHERE id = ? LIMIT 1",
            &[Bind::I64(viewer_id)],
        )
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return not_found("Viewer not found"),
        Err(_) => return internal_error(),
    };

    state.delete_user_sessions(&existing_username).await;
    let action = format!("viewer_updated:{existing_username}");
    let endpoint = format!("/api/admin/viewers/{viewer_id}");
    audit_admin(&state, &user, &headers, &action, &endpoint).await;
    let mut response = viewer_json(&account, false);
    if let Value::Object(map) = &mut response {
        map.remove("no_download");
    }
    axum::Json(response).into_response()
}

pub async fn delete_viewer(
    State(state): State<AppState>,
    user: MasterUser,
    headers: HeaderMap,
    Path(viewer_id): Path<i64>,
) -> Response {
    let existing = match state
        .db
        .fetch_one(
            "SELECT * FROM viewer_accounts WHERE id = ? LIMIT 1",
            &[Bind::I64(viewer_id)],
        )
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return not_found("Viewer not found"),
        Err(_) => return internal_error(),
    };
    let existing_username = row_text(&existing, "username").unwrap_or_default();

    state.delete_user_sessions(&existing_username).await;
    if state
        .db
        .execute(
            "DELETE FROM viewer_accounts WHERE id = ?",
            &[Bind::I64(viewer_id)],
        )
        .await
        .is_err()
    {
        return internal_error();
    }

    let action = format!("viewer_deleted:{existing_username}");
    let endpoint = format!("/api/admin/viewers/{viewer_id}");
    audit_admin(&state, &user, &headers, &action, &endpoint).await;
    axum::Json(json!({ "success": true })).into_response()
}

async fn fetch_viewer_by_username(db: &Database, username: &str) -> anyhow::Result<Option<Value>> {
    db.fetch_one(
        "SELECT * FROM viewer_accounts WHERE username = ? LIMIT 1",
        &[Bind::text(username)],
    )
    .await
}

// ---------------------------------------------------------------------------
// Chats and audit
// ---------------------------------------------------------------------------

pub async fn chats(State(state): State<AppState>, _user: MasterUser) -> Response {
    // Same ordering as `db.get_all_chats()`: last message first, then id.
    let sql = "SELECT c.*, \
               (SELECT MAX(m.date) FROM messages m \
                 WHERE m.account_id = c.account_id AND m.chat_id = c.id) AS last_message_date, \
               CASE WHEN (SELECT MAX(m.date) FROM messages m \
                 WHERE m.account_id = c.account_id AND m.chat_id = c.id) IS NULL \
                    THEN 1 ELSE 0 END AS message_less_rank \
               FROM chats c \
               ORDER BY message_less_rank, last_message_date DESC, c.id DESC, c.account_id DESC";
    let rows = match state.db.fetch_all(sql, &[]).await {
        Ok(rows) => rows,
        Err(_) => return internal_error(),
    };

    let mut chats = Vec::with_capacity(rows.len());
    for row in &rows {
        let title = match row.get("title").and_then(Value::as_str) {
            Some(text) if !text.is_empty() => Some(text.to_string()),
            _ => {
                let first = row.get("first_name").and_then(Value::as_str).unwrap_or("");
                let last = row.get("last_name").and_then(Value::as_str).unwrap_or("");
                let joined = [first, last]
                    .iter()
                    .filter(|part| !part.is_empty())
                    .copied()
                    .collect::<Vec<_>>()
                    .join(" ");
                if !joined.is_empty() {
                    Some(joined)
                } else {
                    row.get("username")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .map(ToString::to_string)
                        .or_else(|| row.get("id").map(python_str))
                }
            }
        };
        chats.push(json!({
            "id": row.get("id").cloned().unwrap_or(Value::Null),
            "ref": row.get("ref").cloned().unwrap_or(Value::Null),
            "account_id": row.get("account_id").cloned().unwrap_or(Value::Null),
            "title": title,
            "type": row.get("type").cloned().unwrap_or(Value::Null),
            "username": row.get("username").cloned().unwrap_or(Value::Null),
            "first_name": row.get("first_name").cloned().unwrap_or(Value::Null),
            "last_name": row.get("last_name").cloned().unwrap_or(Value::Null),
            "account_deleted_at": row.get("account_deleted_at").cloned().unwrap_or(Value::Null),
        }));
    }
    axum::Json(json!({ "chats": chats })).into_response()
}

pub async fn audit(
    State(state): State<AppState>,
    _user: MasterUser,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let limit = query
        .get("limit")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(100)
        .clamp(1, 500);
    let offset = query
        .get("offset")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0)
        .max(0);
    let username = query
        .get("username")
        .filter(|value| !value.is_empty())
        .cloned();
    let action = query
        .get("action")
        .filter(|value| !value.is_empty())
        .cloned();

    let mut clauses: Vec<&str> = Vec::new();
    let mut binds: Vec<Bind> = Vec::new();
    if let Some(username) = username {
        clauses.push("username = ?");
        binds.push(Bind::text(username));
    }
    if let Some(action) = action {
        clauses.push("action LIKE ?");
        binds.push(Bind::text(format!("{action}%")));
    }
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    binds.push(Bind::I64(limit));
    binds.push(Bind::I64(offset));
    let sql = format!(
        "SELECT * FROM viewer_audit_log{where_sql} ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?"
    );

    let logs = match state.db.fetch_all(&sql, &binds).await {
        Ok(rows) => rows,
        Err(_) => return internal_error(),
    };
    axum::Json(json!({ "logs": logs, "limit": limit, "offset": offset })).into_response()
}

// ---------------------------------------------------------------------------
// Share tokens
// ---------------------------------------------------------------------------

pub async fn list_tokens(State(state): State<AppState>, _user: MasterUser) -> Response {
    match state
        .db
        .fetch_all(
            "SELECT * FROM viewer_tokens ORDER BY created_at DESC, id DESC",
            &[],
        )
        .await
    {
        Ok(rows) => {
            let tokens: Vec<Value> = rows.iter().map(|row| token_json(row, true)).collect();
            axum::Json(json!({ "tokens": tokens })).into_response()
        }
        Err(_) => internal_error(),
    }
}

pub async fn create_token(
    State(state): State<AppState>,
    user: MasterUser,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let data = match parse_json_object(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Err(response) = reject_legacy_grant_key(&data) {
        return response;
    }

    let label = data
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string);
    let no_download = data.get("no_download").map(truthy).unwrap_or(false);

    let refs_value = data.get("allowed_chat_refs");
    let Some(refs_value) = refs_value else {
        return bad_request("allowed_chat_refs is required (list of chat refs)");
    };
    let Some(refs_array) = refs_value.as_array() else {
        return bad_request("allowed_chat_refs is required (list of chat refs)");
    };
    if refs_array.is_empty() {
        return bad_request("allowed_chat_refs is required (list of chat refs)");
    }
    let refs_json = match refs_grant_json(Some(refs_value)) {
        Ok(Some(value)) => value,
        Ok(None) => "[]".to_string(),
        Err(response) => return response,
    };

    let expires_at = match data.get("expires_at") {
        None => None,
        Some(Value::Null) => None,
        Some(Value::String(text)) => match util::parse_naive(text) {
            Some(date) => Some(date),
            None => {
                return bad_request("Invalid expires_at format. Use ISO 8601.");
            }
        },
        Some(value) if !truthy(value) => None,
        Some(_) => return bad_request("Invalid expires_at format. Use ISO 8601."),
    };

    let plaintext_token = random_hex(32);
    let salt = random_hex(32);
    let hash_input = plaintext_token.clone();
    let hash_salt = salt.clone();
    let token_hash = match tokio::task::spawn_blocking(move || {
        util::pbkdf2_password_bytes(
            &hash_input,
            &hex::decode(&hash_salt).unwrap_or_default(),
            PASSWORD_ROUNDS,
        )
    })
    .await
    {
        Ok(hash) => hash,
        Err(_) => return internal_error(),
    };
    let now = util::now_naive();

    if state
        .db
        .execute(
            "INSERT INTO viewer_tokens (label, token_hash, token_salt, created_by, allowed_chat_ids, allowed_accounts, allowed_chat_refs, is_revoked, no_download, expires_at, last_used_at, use_count, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            &[
                Bind::opt_text(label.clone()),
                Bind::text(&token_hash),
                Bind::text(&salt),
                Bind::text(&user.0.username),
                Bind::text("[]"),
                Bind::NullText,
                Bind::text(&refs_json),
                Bind::I64(0),
                Bind::I64(if no_download { 1 } else { 0 }),
                Bind::opt_date(expires_at),
                Bind::NullDate,
                Bind::I64(0),
                Bind::Date(now),
            ],
        )
        .await
        .is_err()
    {
        return internal_error();
    }

    let record = match state
        .db
        .fetch_one(
            "SELECT * FROM viewer_tokens WHERE token_hash = ? LIMIT 1",
            &[Bind::text(&token_hash)],
        )
        .await
    {
        Ok(Some(row)) => row,
        _ => return internal_error(),
    };
    let token_id = record.get("id").and_then(Value::as_i64).unwrap_or(0);
    let action = format!("token_created:{token_id}");
    audit_admin(&state, &user, &headers, &action, "/api/admin/tokens").await;

    axum::Json(json!({
        "id": record.get("id").cloned().unwrap_or(Value::Null),
        "label": record.get("label").cloned().unwrap_or(Value::Null),
        "token": plaintext_token,
        "allowed_chat_refs": stored_grant_list(record.get("allowed_chat_refs"), false),
        "no_download": record.get("no_download").cloned().unwrap_or(Value::from(0)),
        "expires_at": record.get("expires_at").cloned().unwrap_or(Value::Null),
        "created_at": record.get("created_at").cloned().unwrap_or(Value::Null),
    }))
    .into_response()
}

pub async fn update_token(
    State(state): State<AppState>,
    user: MasterUser,
    headers: HeaderMap,
    Path(token_id): Path<i64>,
    body: Bytes,
) -> Response {
    let data = match parse_json_object(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Err(response) = reject_legacy_grant_key(&data) {
        return response;
    }

    let mut assignments: Vec<String> = Vec::new();
    let mut binds: Vec<Bind> = Vec::new();
    let mut scope_changed = false;

    if contains_key(&data, "label") {
        let label = match data.get("label") {
            Some(Value::String(text)) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
            Some(Value::Null) => None,
            Some(value) if !truthy(value) => None,
            Some(_) => return bad_request("Invalid label"),
            None => None,
        };
        assignments.push("label = ?".into());
        binds.push(Bind::opt_text(label));
    }

    if contains_key(&data, "allowed_chat_refs") {
        let Some(value) = data.get("allowed_chat_refs") else {
            return bad_request("allowed_chat_refs must be a non-empty list");
        };
        match value.as_array() {
            Some(items) if !items.is_empty() => {}
            _ => return bad_request("allowed_chat_refs must be a non-empty list"),
        }
        let refs_json = match refs_grant_json(Some(value)) {
            Ok(Some(value)) => value,
            _ => return bad_request("allowed_chat_refs must be a non-empty list"),
        };
        assignments.push("allowed_chat_refs = ?".into());
        binds.push(Bind::text(refs_json));
        assignments.push("allowed_chat_ids = ?".into());
        binds.push(Bind::text("[]"));
        scope_changed = true;
    }

    if let Some(value) = data.get("is_revoked") {
        assignments.push("is_revoked = ?".into());
        binds.push(Bind::I64(if truthy(value) { 1 } else { 0 }));
        scope_changed = true;
    }
    if let Some(value) = data.get("no_download") {
        assignments.push("no_download = ?".into());
        binds.push(Bind::I64(if truthy(value) { 1 } else { 0 }));
        scope_changed = true;
    }

    if assignments.is_empty() {
        return bad_request("No fields to update");
    }

    binds.push(Bind::I64(token_id));
    let sql = format!(
        "UPDATE viewer_tokens SET {} WHERE id = ?",
        assignments.join(", ")
    );
    if state.db.execute(&sql, &binds).await.is_err() {
        return internal_error();
    }

    let updated = match state
        .db
        .fetch_one(
            "SELECT * FROM viewer_tokens WHERE id = ? LIMIT 1",
            &[Bind::I64(token_id)],
        )
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return not_found("Token not found"),
        Err(_) => return internal_error(),
    };

    if scope_changed {
        state.delete_token_sessions(token_id).await;
    }

    let action = format!("token_updated:{token_id}");
    let endpoint = format!("/api/admin/tokens/{token_id}");
    audit_admin(&state, &user, &headers, &action, &endpoint).await;
    axum::Json(token_json(&updated, false)).into_response()
}

pub async fn delete_token(
    State(state): State<AppState>,
    user: MasterUser,
    headers: HeaderMap,
    Path(token_id): Path<i64>,
) -> Response {
    state.delete_token_sessions(token_id).await;
    match state
        .db
        .execute(
            "DELETE FROM viewer_tokens WHERE id = ?",
            &[Bind::I64(token_id)],
        )
        .await
    {
        Ok(0) => return not_found("Token not found"),
        Ok(_) => {}
        Err(_) => return internal_error(),
    }

    let action = format!("token_deleted:{token_id}");
    let endpoint = format!("/api/admin/tokens/{token_id}");
    audit_admin(&state, &user, &headers, &action, &endpoint).await;
    axum::Json(json!({ "success": true })).into_response()
}

// ---------------------------------------------------------------------------
// Sessions and app settings
// ---------------------------------------------------------------------------

fn parse_query_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" | "t" | "y" => Some(true),
        "false" | "0" | "no" | "off" | "f" | "n" => Some(false),
        _ => None,
    }
}

pub async fn end_all_sessions(
    State(state): State<AppState>,
    user: MasterUser,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut keep_current = query
        .get("keep_current")
        .and_then(|raw| parse_query_bool(raw));
    if keep_current.is_none() && !body.is_empty() {
        let value: Value = match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(_) => return bad_request("Body must be JSON"),
        };
        let Some(object) = value.as_object() else {
            return bad_request("Body must be a JSON object");
        };
        keep_current = match object.get("keep_current") {
            None => Some(false),
            Some(Value::Bool(boolean)) => Some(*boolean),
            Some(_) => return bad_request("keep_current must be true or false"),
        };
    }
    let keep_current = keep_current.unwrap_or(false);

    let caller_token = match cookie_or_none(&headers) {
        Some(token) => {
            // A cookie that resolved to a different principal is not the caller.
            let sessions = state.sessions.read().await;
            match sessions.get(&token) {
                Some(session) if session.username == user.0.username => Some(token),
                _ => None,
            }
        }
        None => None,
    };
    let keep_token = if keep_current {
        caller_token.clone()
    } else {
        None
    };

    let rows = match state
        .db
        .fetch_all("SELECT token, username FROM viewer_sessions", &[])
        .await
    {
        Ok(rows) => rows,
        Err(_) => return internal_error(),
    };
    let delete_result = match &keep_token {
        Some(token) => {
            state
                .db
                .execute(
                    "DELETE FROM viewer_sessions WHERE token <> ?",
                    &[Bind::text(token)],
                )
                .await
        }
        None => state.db.execute("DELETE FROM viewer_sessions", &[]).await,
    };
    if delete_result.is_err() {
        return internal_error();
    }

    let mut ended: HashMap<String, String> = HashMap::new();
    for row in &rows {
        let token = row.get("token").and_then(Value::as_str).unwrap_or("");
        let username = row.get("username").and_then(Value::as_str).unwrap_or("");
        if token.is_empty() || keep_token.as_deref() == Some(token) {
            continue;
        }
        ended.insert(token.to_string(), username.to_string());
    }

    let cached_tokens = {
        let mut sessions = state.sessions.write().await;
        let stale: Vec<(String, String)> = sessions
            .iter()
            .filter(|(token, _)| keep_token.as_deref() != Some(token.as_str()))
            .map(|(token, session)| (token.clone(), session.username.clone()))
            .collect();
        for (token, _) in &stale {
            sessions.remove(token);
        }
        stale
    };
    for (token, username) in cached_tokens {
        ended.insert(token.clone(), username);
        let _ = state
            .ws
            .send(crate::web::state::WsEvent::CloseSession(token));
    }

    let usernames: HashSet<String> = ended
        .values()
        .filter(|username| !username.is_empty())
        .cloned()
        .collect();
    for username in usernames {
        let _ = state
            .db
            .execute(
                "DELETE FROM push_subscriptions WHERE username = ?",
                &[Bind::text(username)],
            )
            .await;
    }

    // Best effort: the sessions are already gone, and a failed audit write
    // must not leave the caller's cookie in place.
    let action = if keep_token.is_some() {
        "sessions_ended_all:kept_current"
    } else {
        "sessions_ended_all"
    };
    audit_admin(
        &state,
        &user,
        &headers,
        action,
        "/api/admin/sessions/end-all",
    )
    .await;

    let ended_count = ended.len();
    let current_session_ended = caller_token.is_some() && keep_token.is_none();
    let mut response = axum::Json(json!({
        "success": true,
        "ended": ended_count,
        "current_session_ended": current_session_ended,
    }))
    .into_response();
    if current_session_ended {
        response
            .headers_mut()
            .append(header::SET_COOKIE, clear_auth_cookie());
        if let Ok(value) = HeaderValue::from_str("\"cache\"") {
            response.headers_mut().insert("Clear-Site-Data", value);
        }
    }
    response
}

pub async fn settings(State(state): State<AppState>, _user: MasterUser) -> Response {
    let rows = match state.db.fetch_all("SELECT * FROM app_settings", &[]).await {
        Ok(rows) => rows,
        Err(_) => return internal_error(),
    };
    let mut values = Map::new();
    for row in &rows {
        let Some(key) = row.get("key").and_then(Value::as_str) else {
            continue;
        };
        values.insert(
            key.to_string(),
            row.get("value").cloned().unwrap_or(Value::Null),
        );
    }
    axum::Json(json!({ "settings": Value::Object(values) })).into_response()
}

pub async fn update_setting(
    State(state): State<AppState>,
    user: MasterUser,
    headers: HeaderMap,
    Path(key): Path<String>,
    body: Bytes,
) -> Response {
    if key.is_empty() || key.chars().count() > 255 {
        return bad_request("Invalid key");
    }
    let data = match parse_json_object(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let value = match data.get("value") {
        Some(Value::Null) | None => return bad_request("value is required"),
        Some(value) => python_str(value),
    };

    if state
        .db
        .execute(
            "INSERT INTO app_settings (\"key\", value, updated_at) VALUES (?, ?, ?)
             ON CONFLICT (\"key\") DO UPDATE SET value = EXCLUDED.value, updated_at = EXCLUDED.updated_at",
            &[Bind::text(&key), Bind::text(&value), Bind::Date(util::now_naive())],
        )
        .await
        .is_err()
    {
        return internal_error();
    }

    let action = format!("setting_updated:{key}");
    let endpoint = format!("/api/admin/settings/{key}");
    audit_admin(&state, &user, &headers, &action, &endpoint).await;
    axum::Json(json!({ "key": key, "value": value })).into_response()
}
