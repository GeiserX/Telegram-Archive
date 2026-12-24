use crate::{App, access::Chat};
use axum::{
    Json, Router,
    body::Bytes,
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use subtle::ConstantTimeEq;
use ta_db::Database;
use ta_notify::realtime::{RealtimeListener, RealtimeNotifier, resolve_internal_push_secret};

/// A proxy adds one of these. The backup, the only sender, adds none.
const PROXY_HEADERS: [&str; 6] = [
    "x-forwarded-for",
    "x-real-ip",
    "forwarded",
    "x-forwarded-proto",
    "x-forwarded-host",
    "via",
];

struct Bridge {
    app: Arc<App>,
    secret: Option<String>,
    _listener: Option<RealtimeListener>,
}

pub(super) fn routes(app: Arc<App>, sqlite_path: &std::path::Path) -> Router {
    app.feeds.attach_bridge();
    let explicit = ta_config::environment::var("INTERNAL_PUSH_SECRET").ok();
    let (secret, listener) = match &app.db {
        Database::Postgres(pool) => {
            let weak = Arc::downgrade(&app);
            let listener =
                RealtimeNotifier::postgres(pool.clone()).listen_ordered(move |payload| {
                    let weak = weak.clone();
                    async move {
                        if let Some(app) = weak.upgrade() {
                            // A blocked lookup must not stall the entire channel.
                            let _ = tokio::time::timeout(
                                std::time::Duration::from_secs(15),
                                deliver(&app, payload),
                            )
                            .await;
                        }
                    }
                });
            (explicit.filter(|s| !s.is_empty()), Some(listener))
        }
        Database::Sqlite(_) => {
            let url = ta_config::environment::var("DATABASE_URL")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| ta_db::sqlite_url(sqlite_path).ok())
                .unwrap_or_default();
            (
                resolve_internal_push_secret(&url, explicit.as_deref()),
                None,
            )
        }
    };
    Router::new()
        .route("/internal/push", post(internal))
        .with_state(Arc::new(Bridge {
            app,
            secret,
            _listener: listener,
        }))
}

async fn internal(
    State(bridge): State<Arc<Bridge>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ip = peer.ip().to_canonical();
    let private = match ip {
        IpAddr::V4(addr) => addr.is_private() || addr.is_link_local(),
        IpAddr::V6(addr) => addr.is_unique_local() || addr.is_unicast_link_local(),
    };
    let forbidden =
        |reason| (StatusCode::FORBIDDEN, Json(json!({"detail":reason}))).into_response();
    if !ip.is_loopback() && !private {
        crate::log::warn(format!("Rejected /internal/push from non-private IP: {ip}"));
        return forbidden("Forbidden");
    }
    if let Some(expected) = &bridge.secret {
        let auth = headers
            .get("authorization")
            .map_or(&[][..], |h| h.as_bytes());
        if !bool::from(auth.ct_eq(format!("Bearer {expected}").as_bytes())) {
            crate::log::warn(format!(
                "Rejected /internal/push: invalid or missing secret from {ip}"
            ));
            return forbidden("Forbidden");
        }
    } else if !ip.is_loopback()
        // PostgreSQL delivers events with its own notifications.
        || matches!(bridge.app.db, Database::Postgres(_))
        || PROXY_HEADERS.iter().any(|name| headers.contains_key(*name))
    {
        crate::log::warn(format!(
            "Rejected /internal/push from {ip}: INTERNAL_PUSH_SECRET is required"
        ));
        return forbidden("INTERNAL_PUSH_SECRET required");
    }
    // The messages of the parser name a place in the body, never its text.
    let refused = |reason: &dyn std::fmt::Display| {
        crate::log::warn(format_args!("Error handling internal push: {reason}"));
        None
    };
    let cause = match serde_json::from_slice::<Value>(&body) {
        Ok(payload @ Value::Object(_)) => match deliver(&bridge.app, payload).await {
            Ok(()) => return Json(json!({"status":"ok"})).into_response(),
            Err(err) => Some(ta_db::describe_sqlx_error(&err)),
        },
        Ok(_) => refused(&"the body is not a JSON object"),
        Err(error) => refused(&error),
    };
    let mut resp = (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"status":"error","detail":"Internal push processing failed"})),
    )
        .into_response();
    if let Some(cause) = cause {
        resp.extensions_mut().insert(ta_db::ErrorCause(cause));
    }
    resp
}

pub(super) async fn deliver(app: &App, payload: Value) -> sqlx::Result<()> {
    let Some(id) = payload["chat_id"].as_i64() else {
        return Ok(());
    };
    if !app.displayed(id).await? {
        return Ok(());
    }
    let account = payload["account_id"].as_i64();
    // Only a missing or null account can use legacy chat resolution.
    if account.is_none() && !payload["account_id"].is_null() {
        return Ok(());
    }
    let chats = query!(
        &app.db,
        fetch_all,
        Chat,
        "SELECT account_id,id,ref AS chat_ref FROM chats WHERE id=$1 AND (CAST($2 AS BIGINT) IS NULL OR account_id=$2) ORDER BY account_id LIMIT 2",
        id,
        account
    )?;
    // Unscoped legacy notifications cannot identify one of several copies.
    if let [chat] = chats.as_slice()
        && !chat.chat_ref.is_empty()
        && let Some(mut event) = super::feed::incoming(chat, &payload)
    {
        super::push::notify(app, chat, &event);
        let waited = event.as_object_mut().and_then(|e| e.remove("name_pending"));
        if waited == Some(json!(false)) {
            // A lookup ended without a name. That concerns only the push.
            return Ok(());
        }
        app.feeds.publish(chat, event).await;
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn routes_with_secret(app: Arc<App>, secret: Option<String>) -> Router {
    Router::new()
        .route("/internal/push", post(internal))
        .with_state(Arc::new(Bridge {
            app,
            secret,
            _listener: None,
        }))
}
