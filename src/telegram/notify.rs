//! Realtime notification producer, mirroring `telegram_archive/realtime.py`.
//!
//! PostgreSQL uses `SELECT pg_notify('telegram_updates', $1)` with the payload
//! as a bind parameter. SQLite POSTs the same JSON to the viewer's
//! `/internal/push` endpoint with the shared push secret. A failed notification
//! never fails the listener/backup operation that produced it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use crate::db::{Bind, Database};

/// Values of Python's `NotificationType` enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationType {
    NewMessage,
    Edit,
    Delete,
    ChatUpdate,
    Pin,
    Reaction,
    Transcript,
}

impl NotificationType {
    pub fn as_str(self) -> &'static str {
        match self {
            NotificationType::NewMessage => "new_message",
            NotificationType::Edit => "edit",
            NotificationType::Delete => "delete",
            NotificationType::ChatUpdate => "chat_update",
            NotificationType::Pin => "pin",
            NotificationType::Reaction => "reaction",
            NotificationType::Transcript => "transcript",
        }
    }
}

/// PostgreSQL's NOTIFY payload stops at 8000 bytes; the viewer frame adds its
/// envelope, so edits with entities/media are trimmed below that budget.
const NOTIFY_ENTITIES_BUDGET: usize = 6000;
const MAX_NOTIFY_TEXT: usize = 500;

/// The frame envelope Python builds in `RealtimeNotifier.notify`.
pub fn build_payload(
    notification_type: NotificationType,
    chat_id: i64,
    data: Value,
    account_id: Option<i64>,
) -> Value {
    json!({
        "type": notification_type.as_str(),
        "chat_id": chat_id,
        "account_id": account_id,
        "data": truncate_notify_data(data, MAX_NOTIFY_TEXT),
    })
}

/// Python's `_notify` data for a transcript: ids and status only, because
/// PostgreSQL's NOTIFY payload is bounded and the browser fetches the rows.
pub fn transcript_data(
    account_id: i64,
    chat_id: i64,
    message_id: Value,
    media_id: Value,
    transcript_id: i64,
    status: &str,
) -> Value {
    json!({
        "account_id": account_id,
        "chat_id": chat_id,
        "message_id": message_id,
        "media_id": media_id,
        "transcript_id": transcript_id,
        "status": status,
    })
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn truncate_text(text: &str, max_text: usize) -> Option<String> {
    if text.chars().count() <= max_text {
        return None;
    }
    let mut cut: String = text.chars().take(max_text).collect();
    cut.push('…');
    Some(cut)
}

/// Mirrors `_truncate_notify_data`: shorten `message.text` / `new_text`, then
/// drop `entities` and `media` when the serialized data would exceed the
/// PostgreSQL budget. Text is never dropped.
pub fn truncate_notify_data(mut data: Value, max_text: usize) -> Value {
    if let Some(message) = data.get_mut("message").and_then(Value::as_object_mut) {
        if let Some(text) = message.get("text").and_then(Value::as_str) {
            if !text.is_empty() {
                if let Some(cut) = truncate_text(text, max_text) {
                    message.insert("text".into(), Value::String(cut));
                }
            }
        }
    }

    if let Some(text) = data.get("new_text").and_then(Value::as_str) {
        if !text.is_empty() {
            if let Some(cut) = truncate_text(text, max_text) {
                if let Some(object) = data.as_object_mut() {
                    object.insert("new_text".into(), Value::String(cut));
                    // The entities describe the whole text, which just changed.
                    object.remove("entities");
                }
            }
        }
    }

    for key in ["entities", "media"] {
        if !data.get(key).is_some_and(truthy) {
            continue;
        }
        let size = serde_json::to_vec(&data)
            .map(|bytes| bytes.len())
            .unwrap_or(0);
        if size > NOTIFY_ENTITIES_BUDGET {
            if let Some(object) = data.as_object_mut() {
                object.remove(key);
            }
        }
    }

    data
}

/// Deliver one notification. Errors are logged and swallowed, exactly like
/// Python's `notify()`: a viewer that is down must not fail a capture.
pub async fn notify(
    db: &Database,
    notification_type: NotificationType,
    chat_id: i64,
    data: Value,
    account_id: Option<i64>,
) {
    let payload = build_payload(notification_type, chat_id, data, account_id);
    let result = if db.is_sqlite() {
        notify_http(&payload).await
    } else {
        notify_postgres(db, &payload).await
    };
    if let Err(error) = result {
        warn_push_failure(&error.to_string());
    } else {
        HTTP_FAILURE_WARNED.store(false, Ordering::Relaxed);
    }
}

async fn notify_postgres(db: &Database, payload: &Value) -> anyhow::Result<()> {
    let body = serde_json::to_string(payload)?;
    // Bound parameter, never interpolated: JSON can contain `$1` or similar.
    db.execute(
        "SELECT pg_notify('telegram_updates', ?)",
        &[Bind::text(body)],
    )
    .await?;
    Ok(())
}

fn viewer_endpoint() -> String {
    let host = crate::util::env_str("VIEWER_HOST", "localhost");
    let port = crate::util::env_str("VIEWER_PORT", "8080");
    format!("http://{host}:{port}/internal/push")
}

fn push_secret() -> Option<String> {
    if let Some(value) = crate::util::env_opt("INTERNAL_PUSH_SECRET") {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let path = crate::util::database_path();
    let secret_path = path.parent()?.join(".push-secret");
    let value = std::fs::read_to_string(secret_path).ok()?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

async fn notify_http(payload: &Value) -> anyhow::Result<()> {
    let body = serde_json::to_string(payload)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let mut request = client
        .post(viewer_endpoint())
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body);
    if let Some(secret) = push_secret() {
        request = request.header(reqwest::header::AUTHORIZATION, format!("Bearer {secret}"));
    }
    let response = request.send().await?;
    if response.status() != reqwest::StatusCode::OK {
        anyhow::bail!("HTTP notification returned {}", response.status());
    }
    Ok(())
}

/// Python warns on the first HTTP failure and logs later ones at DEBUG until a
/// push succeeds. Keep that behavior, without logging message content.
static HTTP_FAILURE_WARNED: AtomicBool = AtomicBool::new(false);

fn warn_push_failure(message: &str) {
    if HTTP_FAILURE_WARNED.swap(true, Ordering::Relaxed) {
        tracing::debug!("{message}");
    } else {
        tracing::warn!("{message} (later failures are logged at DEBUG until a push succeeds)");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_new_message_text_at_five_hundred_chars() {
        let long = "a".repeat(600);
        let data = json!({"message": {"text": long, "id": 7}});
        let truncated = truncate_notify_data(data, MAX_NOTIFY_TEXT);
        let text = truncated["message"]["text"].as_str().unwrap();
        assert_eq!(text.chars().count(), MAX_NOTIFY_TEXT + 1);
        assert!(text.ends_with('…'));
        assert_eq!(truncated["message"]["id"], json!(7));
    }

    #[test]
    fn keeps_text_at_or_below_the_limit() {
        let text = "a".repeat(MAX_NOTIFY_TEXT);
        let data = json!({"message": {"text": text.clone()}});
        let truncated = truncate_notify_data(data, MAX_NOTIFY_TEXT);
        assert_eq!(truncated["message"]["text"], json!(text));
    }

    #[test]
    fn truncating_new_text_drops_entities() {
        let data = json!({
            "new_text": "b".repeat(600),
            "entities": [{"type": "bold", "offset": 0, "length": 600}],
        });
        let truncated = truncate_notify_data(data, MAX_NOTIFY_TEXT);
        assert!(truncated["new_text"].as_str().unwrap().ends_with('…'));
        assert!(truncated.get("entities").is_none());
    }

    #[test]
    fn drops_large_entities_but_keeps_small_media_and_text() {
        let data = json!({
            "new_text": "short",
            "entities": [{"type": "custom_emoji", "blob": "x".repeat(7000)}],
            "media": {"type": "photo"},
        });
        let truncated = truncate_notify_data(data, MAX_NOTIFY_TEXT);
        assert_eq!(truncated["new_text"], json!("short"));
        assert!(truncated.get("entities").is_none());
        // Python re-measures after dropping entities, so this small media stays.
        assert_eq!(truncated["media"], json!({"type": "photo"}));
    }

    #[test]
    fn drops_large_media_but_keeps_text() {
        let data = json!({
            "new_text": "short",
            "media": {"blob": "x".repeat(7000)},
        });
        let truncated = truncate_notify_data(data, MAX_NOTIFY_TEXT);
        assert_eq!(truncated["new_text"], json!("short"));
        assert!(truncated.get("media").is_none());
    }

    #[test]
    fn payload_keeps_nulls_and_type_names() {
        let data = json!({"message": {"id": 1, "text": Value::Null}});
        let payload = build_payload(NotificationType::NewMessage, -1001, data, None);
        assert_eq!(payload["type"], json!("new_message"));
        assert_eq!(payload["chat_id"], json!(-1001));
        assert!(payload["account_id"].is_null());
        assert!(payload["data"]["message"]["text"].is_null());

        let payload = build_payload(NotificationType::Transcript, 5, json!({}), Some(3));
        assert_eq!(payload["type"], json!("transcript"));
        assert_eq!(payload["account_id"], json!(3));
        assert_eq!(payload["data"], json!({}));
    }
}
