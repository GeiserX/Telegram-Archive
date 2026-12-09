//! Internal realtime push and websocket broadcast helpers.

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use crate::db::Bind;
use crate::web::public;
use crate::web::state::{AppState, WsEvent};

use super::json_error;

type ApiResult = std::result::Result<Response, Response>;

/// Push one JSON frame into the viewer's websocket broadcast channel.
pub fn broadcast_json(state: &AppState, frame: Value) {
    let _ = state.ws.send(WsEvent::Json(frame));
}

fn internal_push_secret(state: &AppState) -> Option<String> {
    if let Ok(value) = std::env::var("INTERNAL_PUSH_SECRET") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if state.db.is_sqlite() {
        let path = state.cfg.database_path.parent()?.join(".push-secret");
        if let Ok(value) = std::fs::read_to_string(path) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

async fn chat_ref_for(
    state: &AppState,
    chat_id: i64,
    account_id: Option<i64>,
) -> Result<Option<String>, Response> {
    let row = match account_id {
        Some(account_id) => state
            .db
            .fetch_one(
                "SELECT ref FROM chats WHERE id = ? AND account_id = ? LIMIT 1",
                &[Bind::I64(chat_id), Bind::I64(account_id)],
            )
            .await
            .map_err(|_| {
                json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Internal push processing failed",
                )
            })?,
        None => {
            let rows = state
                .db
                .fetch_all(
                    "SELECT ref FROM chats WHERE id = ? ORDER BY account_id LIMIT 2",
                    &[Bind::I64(chat_id)],
                )
                .await
                .map_err(|_| {
                    json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Internal push processing failed",
                    )
                })?;
            if rows.len() != 1 {
                return Ok(None);
            }
            rows.into_iter().next()
        }
    };
    Ok(row.and_then(|row| {
        row.get("ref")
            .and_then(Value::as_str)
            .map(ToString::to_string)
    }))
}

fn without_contact_vcard(raw_data: &mut Value) {
    public::without_contact_vcard(raw_data);
}

fn shape_message_media(state: &AppState, message: &mut Value, chat_ref: &str) {
    let Some(object) = message.as_object_mut() else {
        return;
    };
    let message_id = object.get("id").and_then(Value::as_i64);
    if let Some(media) = object.get("media").filter(|value| value.is_object()) {
        let mut media = media.clone();
        public::attach_media_url(&mut media, message_id, chat_ref, &state.cfg.media_path);
        object.insert("media".to_string(), media);
    }
    if let Some(raw_data) = object.get_mut("raw_data") {
        public::with_string_document_ids(raw_data);
        without_contact_vcard(raw_data);
    }
}

fn build_frame(state: &AppState, payload: &Value, chat_ref: &str) -> Option<Value> {
    let notification_type = payload.get("type").and_then(Value::as_str)?;
    let data = payload.get("data").cloned().unwrap_or_else(|| json!({}));
    let frame = match notification_type {
        "new_message" => {
            let mut message = data.get("message").cloned().unwrap_or(Value::Null);
            if message.is_object() {
                shape_message_media(state, &mut message, chat_ref);
            }
            json!({"type": "new_message", "chat_ref": chat_ref, "message": message})
        }
        "edit" => {
            let mut frame = Map::new();
            frame.insert("type".into(), Value::String("edit".to_string()));
            frame.insert("chat_ref".into(), Value::String(chat_ref.to_string()));
            frame.insert(
                "message_id".into(),
                data.get("message_id").cloned().unwrap_or(Value::Null),
            );
            frame.insert(
                "new_text".into(),
                data.get("new_text").cloned().unwrap_or(Value::Null),
            );
            frame.insert(
                "edit_date".into(),
                data.get("edit_date").cloned().unwrap_or(Value::Null),
            );
            frame.insert(
                "edit_hide".into(),
                data.get("edit_hide").cloned().unwrap_or(Value::Null),
            );
            if let Some(mut entities) = data.get("entities").cloned() {
                public::string_document_ids(&mut entities);
                frame.insert("entities".into(), entities);
            }
            if let Some(media) = data.get("media").filter(|value| value.is_object()) {
                let mut media = media.clone();
                let message_id = data.get("message_id").and_then(Value::as_i64);
                public::attach_media_url(&mut media, message_id, chat_ref, &state.cfg.media_path);
                frame.insert("media".into(), media);
            }
            Value::Object(frame)
        }
        "delete" => json!({
            "type": "delete",
            "chat_ref": chat_ref,
            "message_id": data.get("message_id").cloned().unwrap_or(Value::Null),
            "deletion_mode": data.get("deletion_mode").cloned().unwrap_or_else(|| Value::String("hard".into())),
            "deleted_at": data.get("deleted_at").cloned().unwrap_or(Value::Null),
        }),
        "pin" => json!({
            "type": "pin",
            "chat_ref": chat_ref,
            "message_ids": data.get("message_ids").cloned().unwrap_or_else(|| json!([])),
            "pinned": data.get("pinned").cloned().unwrap_or(Value::Bool(true)),
        }),
        "reaction" => json!({
            "type": "reaction",
            "chat_ref": chat_ref,
            "message_id": data.get("message_id").cloned().unwrap_or(Value::Null),
            "reactions": data.get("reactions").cloned().unwrap_or_else(|| json!([])),
        }),
        "transcript" => json!({
            "type": "transcript",
            "chat_ref": chat_ref,
            "message_id": data.get("message_id").cloned().unwrap_or(Value::Null),
            "transcript_id": data.get("transcript_id").cloned().unwrap_or(Value::Null),
            "status": data.get("status").cloned().unwrap_or(Value::Null),
        }),
        _ => return None,
    };
    Some(frame)
}

/// Turn one notification payload into a websocket frame and fan it out.
/// Shared by the HTTP `/internal/push` path (SQLite) and the PostgreSQL
/// `LISTEN` consumer so both produce exactly the same frame shape.
async fn dispatch_payload(state: &AppState, payload: &Value) -> anyhow::Result<()> {
    let Some(chat_id) = payload.get("chat_id").and_then(Value::as_i64) else {
        return Ok(());
    };
    if !state.cfg.display_chat_ids.is_empty() && !state.cfg.display_chat_ids.contains(&chat_id) {
        return Ok(());
    }
    let account_id = payload.get("account_id").and_then(Value::as_i64);
    let Some(chat_ref) = chat_ref_for(state, chat_id, account_id)
        .await
        .map_err(|_| anyhow::anyhow!("chat lookup for an internal notification failed"))?
    else {
        return Ok(());
    };
    if let Some(frame) = build_frame(state, payload, &chat_ref) {
        broadcast_json(state, frame);
    }
    Ok(())
}

pub async fn internal_push(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> ApiResult {
    if let Some(secret) = internal_push_secret(&state) {
        let provided = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let expected = format!("Bearer {secret}");
        if !crate::util::constant_time_eq(provided, &expected) {
            return Err(json_error(StatusCode::FORBIDDEN, "Forbidden"));
        }
    }

    dispatch_payload(&state, &payload).await.map_err(|_| {
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal push processing failed",
        )
    })?;
    Ok(Json(json!({"status": "ok"})).into_response())
}

/// In-flight callback ceiling: at overload the NEWEST notification is dropped
/// and counted, keeping already-queued work draining in order (Python's
/// `_MAX_CALLBACK_TASKS`).
const MAX_CALLBACK_TASKS: usize = 200;

/// Spawn the PostgreSQL `LISTEN telegram_updates` consumer. No-op on SQLite.
pub fn spawn_postgres_listener(state: AppState) -> Option<tokio::task::JoinHandle<()>> {
    if state.db.is_sqlite() {
        return None;
    }
    Some(tokio::spawn(run_postgres_listener(state)))
}

async fn run_postgres_listener(state: AppState) {
    use sqlx::postgres::PgListener;

    let url = crate::db::database_url();
    let mut shutdown = state.shutdown.subscribe();
    let inflight = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicU64::new(0));

    loop {
        if *shutdown.borrow() {
            return;
        }
        let mut listener = match PgListener::connect(&url).await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!("PostgreSQL LISTEN connect failed: {error}");
                if wait_for_shutdown(&mut shutdown, Duration::from_secs(5)).await {
                    return;
                }
                continue;
            }
        };
        if let Err(error) = listener.listen("telegram_updates").await {
            tracing::warn!("PostgreSQL LISTEN failed: {error}");
            if wait_for_shutdown(&mut shutdown, Duration::from_secs(5)).await {
                return;
            }
            continue;
        }
        tracing::info!("PostgreSQL LISTEN connected on telegram_updates");

        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        return;
                    }
                }
                notification = listener.recv() => {
                    match notification {
                        Ok(notification) => {
                            let payload = notification.payload().to_string();
                            dispatch_raw(&state, &payload, &inflight, &dropped);
                        }
                        Err(error) => {
                            tracing::warn!("PostgreSQL LISTEN receive failed: {error}");
                            break;
                        }
                    }
                }
            }
        }

        if wait_for_shutdown(&mut shutdown, Duration::from_secs(5)).await {
            return;
        }
    }
}

/// Returns true when shutdown was signalled while waiting.
async fn wait_for_shutdown(
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
    delay: Duration,
) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(delay) => false,
        changed = shutdown.changed() => changed.is_err() || *shutdown.borrow(),
    }
}

fn dispatch_raw(
    state: &AppState,
    raw: &str,
    inflight: &Arc<AtomicUsize>,
    dropped: &Arc<AtomicU64>,
) {
    if inflight.load(Ordering::Relaxed) >= MAX_CALLBACK_TASKS {
        let total = dropped.fetch_add(1, Ordering::Relaxed) + 1;
        // Payload is never logged (PII rule); counts only.
        if total == 1 || total % 100 == 0 {
            tracing::warn!(
                "Realtime notification dropped: {MAX_CALLBACK_TASKS} callbacks in flight ({total} dropped total)"
            );
        }
        return;
    }
    let Ok(payload) = serde_json::from_str::<Value>(raw) else {
        // Never log the raw payload -- it may contain message content.
        tracing::warn!("Invalid JSON in PostgreSQL notification");
        return;
    };

    inflight.fetch_add(1, Ordering::Relaxed);
    let state = state.clone();
    let inflight = Arc::clone(inflight);
    tokio::spawn(async move {
        if let Err(error) = dispatch_payload(&state, &payload).await {
            tracing::warn!("Realtime callback failed: {error}");
        }
        inflight.fetch_sub(1, Ordering::Relaxed);
    });
}
