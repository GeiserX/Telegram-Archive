//! Web Push configuration and subscription endpoints, plus the delivery
//! helpers the realtime path may call.
//!
//! Storage semantics mirror `telegram_archive/web/push.py`: the grant is a
//! snapshot taken at subscribe time, NULL means unrestricted, and the legacy
//! `allowed_chat_ids` column is only a rollback tombstone.

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::Duration;

use super::auth::AuthUser;
use super::state::{AppState, ChatContext};
use crate::db::Bind;
use crate::util;

use web_push::{
    ContentEncoding, HyperWebPushClient, SubscriptionInfo, VapidSignatureBuilder, WebPushClient,
    WebPushError, WebPushMessageBuilder,
};

const REQUIRED_MESSAGE: &str = "Missing required subscription data";
const ENDPOINT_MESSAGE: &str = "Invalid subscription endpoint";
const NOT_ENABLED_FULL: &str = "Push notifications not enabled. Set PUSH_NOTIFICATIONS=full";
const NOT_ENABLED: &str = "Push notifications not enabled";
const PUSH_TIMEOUT_SECONDS: u64 = 10;
const DEFAULT_ICON: &str = "/static/favicon.ico";

// ---------------------------------------------------------------------------
// HTTP endpoints
// ---------------------------------------------------------------------------

pub async fn config(State(state): State<AppState>) -> Response {
    let enabled = state.push.enabled;
    let public_key = if enabled {
        state
            .push
            .public_key
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    axum::Json(json!({
        "mode": state.cfg.push_notifications,
        "enabled": enabled,
        "vapid_public_key": public_key,
    }))
    .into_response()
}

pub async fn subscribe(
    State(state): State<AppState>,
    auth: AuthUser,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.push.enabled {
        return super::json_error(axum::http::StatusCode::BAD_REQUEST, NOT_ENABLED_FULL);
    }

    let data: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(value) if value.is_object() => value,
        _ => return super::json_error(axum::http::StatusCode::BAD_REQUEST, "Invalid JSON"),
    };

    let endpoint = data
        .get("endpoint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let keys = data.get("keys");
    let p256dh = keys
        .and_then(|keys| keys.get("p256dh"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let auth_secret = keys
        .and_then(|keys| keys.get("auth"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if endpoint.is_empty() || p256dh.is_empty() || auth_secret.is_empty() {
        return super::json_error(axum::http::StatusCode::BAD_REQUEST, REQUIRED_MESSAGE);
    }

    // The 7.x field is refused rather than ignored: silently dropping a
    // scoping request would store a GLOBAL subscription — a widening.
    if data
        .get("chat_id")
        .map(|value| !value.is_null())
        .unwrap_or(false)
    {
        return super::json_error(
            axum::http::StatusCode::BAD_REQUEST,
            "chat_id is no longer accepted; send chat_ref",
        );
    }

    if !validate_push_endpoint(&endpoint).await {
        tracing::warn!("Rejected push subscription with invalid endpoint");
        return super::json_error(axum::http::StatusCode::BAD_REQUEST, ENDPOINT_MESSAGE);
    }

    let chat_ref = match data.get("chat_ref") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.is_empty() => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(value) if !json_truthy(value) => None,
        Some(Value::Number(number)) => Some(number.to_string()),
        Some(Value::Bool(boolean)) => Some(boolean.to_string()),
        Some(_) => None,
    };
    let chat_ctx: Option<ChatContext> = match &chat_ref {
        Some(reference) => match state.resolve_chat(reference, &auth.0).await {
            Some(chat) => Some(chat),
            None => return super::json_error(axum::http::StatusCode::NOT_FOUND, "Chat not found"),
        },
        None => None,
    };

    let user_agent = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .map(|value| util::truncate_chars(value, 500))
        .unwrap_or_default();

    let accounts_json = auth.0.allowed_accounts.as_ref().map(|accounts| {
        let mut values: Vec<i64> = accounts.iter().copied().collect();
        values.sort_unstable();
        serde_json::to_string(&values).unwrap_or_else(|_| "[]".to_string())
    });
    let refs_json = auth.0.allowed_chat_refs.as_ref().map(|refs| {
        let mut values: Vec<&String> = refs.iter().collect();
        values.sort();
        serde_json::to_string(&values).unwrap_or_else(|_| "[]".to_string())
    });
    let restricted = accounts_json.is_some() || refs_json.is_some();
    let legacy = if restricted { Some("[]") } else { None };
    let chat_id = chat_ctx.as_ref().map(|chat| chat.chat_id);
    let now = util::now_naive();

    let updated = state
        .db
        .execute(
            "UPDATE push_subscriptions SET p256dh = ?, auth = ?, chat_id = ?, username = ?, allowed_chat_ids = ?, allowed_accounts = ?, allowed_chat_refs = ?, user_agent = ?, last_used_at = ? WHERE endpoint = ?",
            &[
                Bind::text(&p256dh),
                Bind::text(&auth_secret),
                Bind::opt_i64(chat_id),
                Bind::text(&auth.0.username),
                Bind::opt_text(legacy),
                Bind::opt_text(accounts_json.clone()),
                Bind::opt_text(refs_json.clone()),
                Bind::text(&user_agent),
                Bind::Date(now),
                Bind::text(&endpoint),
            ],
        )
        .await;

    let stored = match updated {
        Ok(rows) if rows > 0 => true,
        Ok(_) => {
            state
                .db
                .execute(
                    "INSERT INTO push_subscriptions (endpoint, p256dh, auth, chat_id, username, allowed_chat_ids, allowed_accounts, allowed_chat_refs, user_agent, created_at, last_used_at)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    &[
                        Bind::text(&endpoint),
                        Bind::text(&p256dh),
                        Bind::text(&auth_secret),
                        Bind::opt_i64(chat_id),
                        Bind::text(&auth.0.username),
                        Bind::opt_text(legacy),
                        Bind::opt_text(accounts_json),
                        Bind::opt_text(refs_json),
                        Bind::text(&user_agent),
                        Bind::Date(now),
                        Bind::NullDate,
                    ],
                )
                .await.is_ok()
        }
        _ => false,
    };

    if !stored {
        return super::json_error(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to store subscription",
        );
    }
    tracing::info!(
        "Push subscription stored for {}: {}...",
        auth.0.username,
        util::truncate_chars(&endpoint, 50)
    );
    axum::Json(json!({
        "status": "subscribed",
        "chat_ref": chat_ctx.as_ref().map(|chat| chat.reference.clone()),
    }))
    .into_response()
}

pub async fn unsubscribe(State(state): State<AppState>, auth: AuthUser, body: Bytes) -> Response {
    if !state.push.enabled {
        return super::json_error(axum::http::StatusCode::BAD_REQUEST, NOT_ENABLED);
    }

    let data: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(value) if value.is_object() => value,
        _ => return super::json_error(axum::http::StatusCode::BAD_REQUEST, "Invalid JSON"),
    };
    let endpoint = data
        .get("endpoint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if endpoint.is_empty() {
        return super::json_error(axum::http::StatusCode::BAD_REQUEST, "Missing endpoint");
    }

    let status = match state
        .db
        .execute(
            "DELETE FROM push_subscriptions WHERE endpoint = ? AND username = ?",
            &[Bind::text(&endpoint), Bind::text(&auth.0.username)],
        )
        .await
    {
        Ok(_) => "unsubscribed",
        Err(error) => {
            tracing::error!("Push unsubscribe error: {error}");
            "not_found"
        }
    };
    axum::Json(json!({ "status": status })).into_response()
}

// ---------------------------------------------------------------------------
// Delivery helpers (used by realtime)
// ---------------------------------------------------------------------------

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(boolean) => *boolean,
        Value::Number(number) => number.as_f64().map(|n| n != 0.0).unwrap_or(false),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// The nearest equivalent of `PushNotificationManager.notify_new_message`.
#[allow(clippy::too_many_arguments)]
pub async fn notify_new_message(
    state: &AppState,
    account_id: Option<i64>,
    chat_id: i64,
    chat_ref: &str,
    chat_title: &str,
    sender_name: &str,
    message_text: &str,
    message_id: i64,
) -> usize {
    let preview = if message_text.chars().count() > 100 {
        format!("{}...", util::truncate_chars(message_text, 100))
    } else {
        message_text.to_string()
    };
    let body = if sender_name.is_empty() {
        preview
    } else {
        format!("{sender_name}: {preview}")
    };
    let data = json!({
        "type": "new_message",
        "chat_ref": chat_ref,
        "message_id": message_id,
        "url": format!("/?chat={chat_ref}&msg={message_id}"),
    });
    let tag = format!("chat-{chat_ref}");
    send_notification(
        state,
        chat_title,
        &body,
        Some(chat_id),
        data,
        None,
        Some(tag.as_str()),
        account_id,
        Some(chat_ref),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn send_notification(
    state: &AppState,
    title: &str,
    body: &str,
    chat_id: Option<i64>,
    data: Value,
    icon: Option<&str>,
    tag: Option<&str>,
    account_id: Option<i64>,
    chat_ref: Option<&str>,
) -> usize {
    if !state.push.enabled {
        return 0;
    }
    let Some(private_key) = state.push.private_key.clone() else {
        return 0;
    };
    let subscriptions = match get_subscriptions(state, chat_id, account_id, chat_ref).await {
        Ok(subscriptions) => subscriptions,
        Err(error) => {
            tracing::error!("Failed to get push subscriptions: {error}");
            return 0;
        }
    };
    if subscriptions.is_empty() {
        return 0;
    }

    let tag_value = match tag {
        Some(tag) => tag.to_string(),
        None => format!("telegram-archive-{}", chat_ref.unwrap_or("all")),
    };
    let payload = json!({
        "title": title,
        "body": body,
        "icon": icon.unwrap_or(DEFAULT_ICON),
        "tag": tag_value,
        "data": data,
        "timestamp": util::format_naive(&util::now_naive()),
    });
    let payload_text = payload.to_string();
    let client = HyperWebPushClient::new();
    let mut sent = 0usize;
    let mut prune: Vec<String> = Vec::new();

    for subscription_row in &subscriptions {
        let subscription = SubscriptionInfo::new(
            subscription_row.endpoint.as_str(),
            subscription_row.p256dh.as_str(),
            subscription_row.auth.as_str(),
        );

        let signature_builder = if private_key.contains("-----BEGIN") {
            VapidSignatureBuilder::from_pem(
                std::io::Cursor::new(private_key.as_bytes()),
                &subscription,
            )
        } else {
            VapidSignatureBuilder::from_base64(&private_key, &subscription)
        };
        let mut signature_builder = match signature_builder {
            Ok(builder) => builder,
            Err(error) => {
                tracing::error!("Failed to initialize VAPID signing: {error}");
                break;
            }
        };
        signature_builder.add_claim("sub", state.push.contact.clone());
        let signature = match signature_builder.build() {
            Ok(signature) => signature,
            Err(error) => {
                tracing::warn!("Failed to build VAPID signature: {error}");
                continue;
            }
        };

        let mut message_builder = WebPushMessageBuilder::new(&subscription);
        message_builder.set_payload(ContentEncoding::Aes128Gcm, payload_text.as_bytes());
        message_builder.set_vapid_signature(signature);
        let message = match message_builder.build() {
            Ok(message) => message,
            Err(error) => {
                tracing::warn!("Failed to build push message: {error}");
                continue;
            }
        };

        match tokio::time::timeout(
            Duration::from_secs(PUSH_TIMEOUT_SECONDS),
            client.send(message),
        )
        .await
        {
            Ok(Ok(())) => sent += 1,
            Ok(Err(error)) => {
                tracing::warn!("Push notification failed: {error}");
                if matches!(
                    error,
                    WebPushError::EndpointNotFound(_) | WebPushError::EndpointNotValid(_)
                ) {
                    prune.push(subscription_row.endpoint.clone());
                }
            }
            Err(_) => {
                tracing::warn!(
                    "Push notification timed out: {}...",
                    util::truncate_chars(&subscription_row.endpoint, 50)
                );
            }
        }
    }

    for endpoint in prune {
        let _ = state
            .db
            .execute(
                "DELETE FROM push_subscriptions WHERE endpoint = ?",
                &[Bind::text(endpoint)],
            )
            .await;
    }
    if sent > 0 {
        tracing::info!("Sent {sent} push notifications");
    }
    sent
}

struct PushRow {
    endpoint: String,
    p256dh: String,
    auth: String,
}

async fn get_subscriptions(
    state: &AppState,
    chat_id: Option<i64>,
    account_id: Option<i64>,
    chat_ref: Option<&str>,
) -> anyhow::Result<Vec<PushRow>> {
    let (sql, binds): (&str, Vec<Bind>) = match chat_id {
        Some(chat_id) => (
            "SELECT * FROM push_subscriptions WHERE chat_id IS NULL OR chat_id = ?",
            vec![Bind::I64(chat_id)],
        ),
        None => ("SELECT * FROM push_subscriptions", Vec::new()),
    };
    let rows = state.db.fetch_all(sql, &binds).await?;

    let mut entitled_rows: Vec<&Value> = Vec::new();
    for row in &rows {
        let accounts = parse_accounts_grant(row);
        let refs = parse_refs_grant(row);
        // Deny-only legacy guard: a row carrying a legacy grant while BOTH
        // v8 columns are NULL is an unconverted 7.x restriction.
        if accounts.is_none() && refs.is_none() && !row_is_null(row, "allowed_chat_ids") {
            continue;
        }
        if let Some(accounts) = &accounts {
            let needed = account_id;
            if needed.map(|id| !accounts.contains(&id)).unwrap_or(true) {
                continue;
            }
        }
        if let Some(refs) = &refs {
            let needed = chat_ref;
            if needed
                .map(|reference| !refs.contains(reference))
                .unwrap_or(true)
            {
                continue;
            }
        }
        entitled_rows.push(row);
    }

    let owners: HashSet<String> = entitled_rows
        .iter()
        .filter_map(|row| row.get("username").and_then(Value::as_str))
        .filter(|name| !name.is_empty())
        .map(ToString::to_string)
        .collect();
    let live = live_owners(state, &owners).await;

    let mut subscriptions = Vec::with_capacity(entitled_rows.len());
    for row in entitled_rows {
        let owner = row.get("username").and_then(Value::as_str).unwrap_or("");
        if !owner.is_empty() && !live.contains(owner) {
            continue;
        }
        let Some(endpoint) = row.get("endpoint").and_then(Value::as_str) else {
            continue;
        };
        let Some(p256dh) = row.get("p256dh").and_then(Value::as_str) else {
            continue;
        };
        let Some(auth) = row.get("auth").and_then(Value::as_str) else {
            continue;
        };
        subscriptions.push(PushRow {
            endpoint: endpoint.to_string(),
            p256dh: p256dh.to_string(),
            auth: auth.to_string(),
        });
    }
    Ok(subscriptions)
}

/// Which owners still resolve to a principal allowed to receive.
async fn live_owners(state: &AppState, usernames: &HashSet<String>) -> HashSet<String> {
    if usernames.is_empty() {
        return HashSet::new();
    }

    let mut configured: HashSet<String> = HashSet::new();
    if !state.cfg.viewer_username.is_empty() {
        configured.insert(state.cfg.viewer_username.clone());
    }
    for name in std::env::var("AUTH_PROXY_ADMIN_USERS")
        .unwrap_or_default()
        .split(',')
    {
        let name = name.trim();
        if !name.is_empty() {
            configured.insert(name.to_string());
        }
    }
    if state.anonymous_allowed() {
        configured.insert("anonymous".to_string());
    }
    if state.cfg.oidc_enabled() {
        for name in std::env::var("OIDC_ADMIN_USERS")
            .unwrap_or_default()
            .split(',')
        {
            let name = name.trim().to_lowercase();
            if !name.is_empty() {
                configured.insert(name);
            }
        }
    }

    let mut live: HashSet<String> = usernames
        .iter()
        .filter(|name| configured.contains(name.as_str()))
        .cloned()
        .collect();
    let remaining: HashSet<String> = usernames.difference(&live).cloned().collect();
    let token_names: HashSet<String> = remaining
        .iter()
        .filter(|name| name.starts_with("token:"))
        .cloned()
        .collect();
    let account_names: HashSet<String> = remaining.difference(&token_names).cloned().collect();

    if !account_names.is_empty() {
        let mut sql = String::from(
            "SELECT username FROM viewer_accounts WHERE is_active = 1 AND username IN (",
        );
        sql.push_str(&vec!["?"; account_names.len()].join(","));
        sql.push(')');
        let binds: Vec<Bind> = account_names.iter().cloned().map(Bind::Text).collect();
        if let Ok(rows) = state.db.fetch_all(&sql, &binds).await {
            for row in &rows {
                if let Some(name) = row.get("username").and_then(Value::as_str) {
                    live.insert(name.to_string());
                }
            }
        }
    }

    if !token_names.is_empty() {
        let now = util::now_naive();
        let result = state
            .db
            .fetch_all(
                "SELECT id, label FROM viewer_tokens WHERE is_revoked = 0 AND (expires_at IS NULL OR expires_at > ?)",
                &[Bind::Date(now)],
            )
            .await;
        if let Ok(rows) = result {
            for row in &rows {
                let id = row.get("id").and_then(Value::as_i64).unwrap_or(0);
                let label = row.get("label").and_then(Value::as_str);
                let minted = match label {
                    Some(label) if !label.is_empty() => format!("token:{label}"),
                    _ => format!("token:token:{id}"),
                };
                if token_names.contains(&minted) {
                    live.insert(minted);
                }
            }
        }
    }

    live
}

fn row_is_null(row: &Value, key: &str) -> bool {
    row.get(key).map(Value::is_null).unwrap_or(true)
}

fn raw_grant_text<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row.get(key).and_then(Value::as_str)
}

/// `parse_entitlement_column` for `allowed_accounts`.
fn parse_accounts_grant(row: &Value) -> Option<HashSet<i64>> {
    let legacy = !row_is_null(row, "allowed_chat_ids");
    let Some(text) = raw_grant_text(row, "allowed_accounts") else {
        return if legacy { Some(HashSet::new()) } else { None };
    };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) else {
        return Some(HashSet::new());
    };
    let mut values = HashSet::new();
    for item in items {
        match item {
            Value::Number(number) => match number.as_i64() {
                Some(id) => {
                    values.insert(id);
                }
                None => return Some(HashSet::new()),
            },
            _ => return Some(HashSet::new()),
        }
    }
    Some(values)
}

/// `parse_entitlement_column` for `allowed_chat_refs`.
fn parse_refs_grant(row: &Value) -> Option<HashSet<String>> {
    let legacy = !row_is_null(row, "allowed_chat_ids");
    let Some(text) = raw_grant_text(row, "allowed_chat_refs") else {
        return if legacy { Some(HashSet::new()) } else { None };
    };
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) else {
        return Some(HashSet::new());
    };
    let mut values = HashSet::new();
    for item in items {
        match item {
            Value::String(reference) => {
                values.insert(reference);
            }
            _ => return Some(HashSet::new()),
        }
    }
    Some(values)
}

// ---------------------------------------------------------------------------
// Endpoint validation (SSRF guard)
// ---------------------------------------------------------------------------

/// A public https URL. Resolves the hostname and rejects every non-public
/// address, matching `push.validate_push_endpoint`.
async fn validate_push_endpoint(endpoint: &str) -> bool {
    let Ok(url) = url::Url::parse(endpoint) else {
        return false;
    };
    if url.scheme() != "https" {
        return false;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.to_lowercase();
    let host = host.trim_end_matches('.').to_string();
    if host.is_empty()
        || host == "localhost"
        || host.ends_with(".local")
        || host.ends_with(".internal")
    {
        return false;
    }

    let lookup = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((host.as_str(), 443u16)),
    )
    .await;
    let Ok(Ok(addresses)) = lookup else {
        return false;
    };
    let mut saw_address = false;
    for address in addresses {
        saw_address = true;
        if !is_public_ip(address.ip()) {
            return false;
        }
    }
    saw_address
}

fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(address) => {
            !(address.is_private()
                || address.is_loopback()
                || address.is_link_local()
                || address.is_broadcast()
                || is_documentation_v4(address)
                || address.is_multicast()
                || address.is_unspecified())
        }
        std::net::IpAddr::V6(address) => {
            if address.is_loopback()
                || address.is_unspecified()
                || address.is_multicast()
                || address.is_unique_local()
                || address.is_unicast_link_local()
                || is_documentation_v6(address)
            {
                return false;
            }
            match address.to_ipv4_mapped() {
                Some(v4) => is_public_ip(std::net::IpAddr::V4(v4)),
                None => true,
            }
        }
    }
}

fn is_documentation_v4(address: std::net::Ipv4Addr) -> bool {
    let octets = address.octets();
    matches!(
        (octets[0], octets[1], octets[2]),
        (192, 0, 2) | (198, 51, 100) | (203, 0, 113)
    )
}

fn is_documentation_v6(address: std::net::Ipv6Addr) -> bool {
    let segments = address.segments();
    segments[0] == 0x2001 && segments[1] == 0x0db8
}
