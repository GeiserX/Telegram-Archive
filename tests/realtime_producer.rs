//! Producer-side proof for the realtime notifier.
//!
//! The listener/backup call sites cannot be driven without Telegram
//! credentials, so this exercises the exact `notify::notify` function they call:
//! SQLite must POST the payload to `/internal/push` with the bearer secret, and
//! PostgreSQL must emit the payload with `pg_notify` (when `TA_TEST_PG_URL` is
//! set to a disposable database).
//!
//! The two-viewer websocket proof lives in `docs/rust/historical/realtime-pg-test.sh`.

use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use serde_json::{Value, json};
use telegram_archive::db::Database;
use telegram_archive::telegram::notify::{self, NotificationType};

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Option<(String, Value)>>>);

async fn capture(
    State(captured): State<Captured>,
    headers: HeaderMap,
    body: Bytes,
) -> &'static str {
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let payload = serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null);
    *captured.0.lock().unwrap() = Some((auth, payload));
    "ok"
}

#[tokio::test]
async fn producer_posts_to_internal_push_and_pg_notify() {
    // --- SQLite: HTTP /internal/push with the shared secret -----------------
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("archive.db");
    let captured = Captured::default();
    let app = axum::Router::new()
        .route("/internal/push", post(capture))
        .with_state(captured.clone());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    unsafe {
        std::env::set_var("DATABASE_URL", format!("sqlite://{}", db_path.display()));
        std::env::set_var("DB_TYPE", "sqlite");
        std::env::set_var("INTERNAL_PUSH_SECRET", "producer-test-secret");
        std::env::set_var("VIEWER_HOST", "127.0.0.1");
        std::env::set_var("VIEWER_PORT", addr.port().to_string());
    }

    let db = Database::connect().await.unwrap();
    db.init_schema().await.unwrap();

    let long_text = "a".repeat(600);
    notify::notify(
        &db,
        NotificationType::NewMessage,
        -1001,
        json!({"message": {"id": 5, "text": long_text}}),
        Some(2),
    )
    .await;

    let (auth, payload) = captured.0.lock().unwrap().clone().expect("push captured");
    assert_eq!(auth, "Bearer producer-test-secret");
    assert_eq!(payload["type"], json!("new_message"));
    assert_eq!(payload["chat_id"], json!(-1001));
    assert_eq!(payload["account_id"], json!(2));
    let text = payload["data"]["message"]["text"].as_str().unwrap();
    assert_eq!(text.chars().count(), 501);
    assert!(text.ends_with('…'));

    // Transcript notifications carry exactly Python's id/status fields.
    *captured.0.lock().unwrap() = None;
    let transcript_data = notify::transcript_data(2, -1001, json!(5), json!("media-9"), 42, "done");
    notify::notify(
        &db,
        NotificationType::Transcript,
        -1001,
        transcript_data,
        Some(2),
    )
    .await;
    let (auth, payload) = captured
        .0
        .lock()
        .unwrap()
        .clone()
        .expect("transcript push captured");
    server.abort();
    assert_eq!(auth, "Bearer producer-test-secret");
    assert_eq!(payload["type"], json!("transcript"));
    assert_eq!(payload["chat_id"], json!(-1001));
    assert_eq!(payload["account_id"], json!(2));
    let data = payload["data"].as_object().expect("data object");
    let mut keys: Vec<&str> = data.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec![
            "account_id",
            "chat_id",
            "media_id",
            "message_id",
            "status",
            "transcript_id"
        ]
    );
    assert_eq!(data["account_id"], json!(2));
    assert_eq!(data["chat_id"], json!(-1001));
    assert_eq!(data["message_id"], json!(5));
    assert_eq!(data["media_id"], json!("media-9"));
    assert_eq!(data["transcript_id"], json!(42));
    assert_eq!(data["status"], json!("done"));

    // --- PostgreSQL: pg_notify with the payload as a bound parameter --------
    let Ok(url) = std::env::var("TA_TEST_PG_URL") else {
        eprintln!("TA_TEST_PG_URL not set; skipping the PostgreSQL producer check");
        return;
    };
    unsafe {
        std::env::set_var("DATABASE_URL", &url);
        std::env::set_var("DB_TYPE", "postgresql");
    }
    let pg = Database::connect().await.unwrap();
    pg.init_schema().await.unwrap();

    let mut pg_listener = sqlx::postgres::PgListener::connect(&url).await.unwrap();
    pg_listener.listen("telegram_updates").await.unwrap();

    let tricky = "costs $1 and $D are not placeholders";
    notify::notify(
        &pg,
        NotificationType::Edit,
        77,
        json!({"chat_id": 77, "message_id": 3, "new_text": tricky}),
        Some(1),
    )
    .await;

    let notification = tokio::time::timeout(std::time::Duration::from_secs(10), pg_listener.recv())
        .await
        .expect("pg_notify never arrived")
        .unwrap();
    let payload: Value = serde_json::from_str(notification.payload()).unwrap();
    assert_eq!(payload["type"], json!("edit"));
    assert_eq!(payload["chat_id"], json!(77));
    assert_eq!(payload["data"]["new_text"], json!(tricky));

    let transcript_data = notify::transcript_data(1, 77, json!(3), json!("media-pg"), 99, "failed");
    notify::notify(
        &pg,
        NotificationType::Transcript,
        77,
        transcript_data,
        Some(1),
    )
    .await;
    let notification = tokio::time::timeout(std::time::Duration::from_secs(10), pg_listener.recv())
        .await
        .expect("transcript pg_notify never arrived")
        .unwrap();
    let payload: Value = serde_json::from_str(notification.payload()).unwrap();
    assert_eq!(payload["type"], json!("transcript"));
    assert_eq!(payload["chat_id"], json!(77));
    assert_eq!(
        payload["data"],
        json!({
            "account_id": 1,
            "chat_id": 77,
            "message_id": 3,
            "media_id": "media-pg",
            "transcript_id": 99,
            "status": "failed",
        })
    );
}
