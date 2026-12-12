//! `/ws/updates`: one authenticated, entitlement-checked live socket per tab.
//!
//! Frames are JSON objects with a top-level `type` and, for chat-scoped events,
//! a `chat_ref`. The bus (`AppState::ws`) carries those frames plus the
//! revocation events (`CloseSession`, `CloseUser`, `CloseToken`) that must end
//! matching sockets with close code 4001.

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::auth;
use super::state::{self, AppState, UserContext, WsEvent};
use crate::util;

const REVOKED_CODE: u16 = 4001;
const TRY_LATER_CODE: u16 = 1013;

static CONNECTIONS: AtomicUsize = AtomicUsize::new(0);

struct ConnectionGuard;

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        CONNECTIONS.fetch_sub(1, Ordering::SeqCst);
    }
}

fn try_reserve(max_connections: usize) -> Option<ConnectionGuard> {
    CONNECTIONS
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
            if current < max_connections {
                Some(current + 1)
            } else {
                None
            }
        })
        .ok()
        .map(|_| ConnectionGuard)
}

#[derive(Clone)]
struct SocketIdentity {
    username: String,
    session_key: Option<String>,
    source_token_id: Option<i64>,
}

pub async fn updates(
    State(state): State<AppState>,
    ws: WebSocketUpgrade,
    request: Request,
) -> Response {
    if !origin_allowed(request.headers()) {
        return super::json_error(StatusCode::FORBIDDEN, "Forbidden origin");
    }

    let (parts, _body) = request.into_parts();
    let user = match auth::resolve_user(&parts, &state).await {
        Ok(user) => user,
        Err(error) => {
            tracing::debug!("WebSocket authentication refused: {error}");
            return error.into_response();
        }
    };

    let cookie = state::cookie_value(&parts.headers, state::AUTH_COOKIE);
    let identity = match cookie {
        Some(token) => {
            let session = state.resolve_session(&token).await;
            match session {
                Some(session) if session.username == user.username => SocketIdentity {
                    username: user.username.clone(),
                    session_key: Some(token),
                    source_token_id: session.source_token_id,
                },
                _ => SocketIdentity {
                    username: user.username.clone(),
                    session_key: None,
                    source_token_id: None,
                },
            }
        }
        None => SocketIdentity {
            username: user.username.clone(),
            session_key: None,
            source_token_id: None,
        },
    };

    ws.on_upgrade(move |socket| handle_socket(socket, state, user, identity))
}

async fn handle_socket(
    socket: WebSocket,
    state: AppState,
    user: UserContext,
    identity: SocketIdentity,
) {
    let max_connections = util::env_int("MAX_WS_CONNECTIONS", 200).max(0) as usize;
    let Some(_guard) = try_reserve(max_connections) else {
        let mut socket = socket;
        let _ = send_close(&mut socket, TRY_LATER_CODE, "Too many connections").await;
        tracing::warn!("WebSocket refused: connection cap reached ({max_connections})");
        return;
    };

    let max_subscriptions =
        util::env_int("MAX_WS_SUBSCRIPTIONS_PER_CONNECTION", 16).max(0) as usize;
    let mut subscriptions: HashSet<String> = HashSet::new();
    let mut events = state.ws.subscribe();
    let (mut sink, mut stream) = socket.split();

    loop {
        tokio::select! {
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(action) = serde_json::from_str::<Value>(&text) else {
                            break;
                        };
                        if !handle_action(
                            &state,
                            &user,
                            &action,
                            &mut subscriptions,
                            max_subscriptions,
                            &mut sink,
                        )
                        .await
                        {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(_)) => {}
                }
            }
            event = events.recv() => {
                match event {
                    Ok(WsEvent::Json(mut frame)) => {
                        if user.no_download {
                            scrub_no_download(&mut frame);
                        }
                        let relevant = match frame.get("chat_ref").and_then(Value::as_str) {
                            Some(chat_ref) => subscriptions.contains(chat_ref),
                            // A frame with no chat_ref is a global event
                            // (Python's `broadcast_to_all` shape).
                            None => true,
                        };
                        if !relevant {
                            continue;
                        }
                        if !send_json(&mut sink, &frame).await {
                            break;
                        }
                    }
                    Ok(WsEvent::CloseSession(token)) => {
                        if identity.session_key.as_deref() == Some(token.as_str()) {
                            let _ = send_sink_close(&mut sink, REVOKED_CODE, "Session revoked").await;
                            break;
                        }
                    }
                    Ok(WsEvent::CloseUser(username)) => {
                        if identity.username == username {
                            let _ = send_sink_close(&mut sink, REVOKED_CODE, "Session revoked").await;
                            break;
                        }
                    }
                    Ok(WsEvent::CloseToken(token_id)) => {
                        if identity.source_token_id == Some(token_id) {
                            let _ = send_sink_close(&mut sink, REVOKED_CODE, "Session revoked").await;
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // The bus is lossy by design; a slow tab catches up
                        // from the chat's HTTP state on its next render.
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

async fn handle_action(
    state: &AppState,
    user: &UserContext,
    action: &Value,
    subscriptions: &mut HashSet<String>,
    max_subscriptions: usize,
    sink: &mut SplitSink<WebSocket, Message>,
) -> bool {
    let Some(action_type) = action.get("action").and_then(Value::as_str) else {
        return true;
    };
    match action_type {
        "subscribe" => {
            let Some(chat_ref) = action
                .get("chat_ref")
                .and_then(Value::as_str)
                .filter(|reference| !reference.is_empty())
            else {
                return true;
            };
            if state.resolve_chat(chat_ref, user).await.is_none() {
                return send_json(
                    sink,
                    &json!({ "type": "subscribe_denied", "chat_ref": chat_ref }),
                )
                .await;
            }
            if !subscriptions.contains(chat_ref) && subscriptions.len() >= max_subscriptions {
                return send_json(
                    sink,
                    &json!({
                        "type": "subscribe_denied",
                        "chat_ref": chat_ref,
                        "reason": "subscription_limit",
                    }),
                )
                .await;
            }
            subscriptions.insert(chat_ref.to_string());
            send_json(sink, &json!({ "type": "subscribed", "chat_ref": chat_ref })).await
        }
        "unsubscribe" => {
            let Some(chat_ref) = action
                .get("chat_ref")
                .and_then(Value::as_str)
                .filter(|reference| !reference.is_empty())
            else {
                return true;
            };
            subscriptions.remove(chat_ref);
            send_json(
                sink,
                &json!({ "type": "unsubscribed", "chat_ref": chat_ref }),
            )
            .await
        }
        "ping" => send_json(sink, &json!({ "type": "pong" })).await,
        _ => true,
    }
}

async fn send_json(sink: &mut SplitSink<WebSocket, Message>, value: &Value) -> bool {
    let text = value.to_string();
    sink.send(Message::Text(text.into())).await.is_ok()
}

async fn send_close(
    socket: &mut WebSocket,
    code: u16,
    reason: &str,
) -> std::result::Result<(), axum::Error> {
    socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await
}

async fn send_sink_close(
    sink: &mut SplitSink<WebSocket, Message>,
    code: u16,
    reason: &str,
) -> bool {
    sink.send(Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    })))
    .await
    .is_ok()
}

/// Strip downloadable media from a live frame for a no-download login: the
/// same fields the messages API blanks (`file_path`, `url`, transcripts, vCard).
fn scrub_no_download(frame: &mut Value) {
    let Some(object) = frame.as_object_mut() else {
        return;
    };
    if let Some(message) = object.get_mut("message") {
        scrub_message(message);
    }
    if let Some(media) = object.get_mut("media") {
        scrub_media(media);
    }
}

fn scrub_message(message: &mut Value) {
    let Some(object) = message.as_object_mut() else {
        return;
    };
    if let Some(media) = object.get_mut("media") {
        scrub_media(media);
    }
    if let Some(Value::Array(items)) = object.get_mut("media_items") {
        for item in items {
            scrub_media(item);
        }
    }
    if let Some(Value::Object(raw_data)) = object.get_mut("raw_data") {
        if let Some(Value::Object(contact)) = raw_data.get_mut("contact") {
            contact.remove("vcard");
        }
    }
}

fn scrub_media(media: &mut Value) {
    let Some(object) = media.as_object_mut() else {
        return;
    };
    object.insert("file_path".into(), Value::Null);
    object.insert("url".into(), Value::Null);
    object.insert("downloaded".into(), Value::Bool(false));
    object.insert("no_download".into(), Value::Bool(true));
    object.remove("transcript");
    object.remove("transcripts");
}

fn origin_allowed(headers: &axum::http::HeaderMap) -> bool {
    let Some(origin) = headers.get("origin").and_then(|value| value.to_str().ok()) else {
        return true;
    };
    let Ok(parsed) = url::Url::parse(origin) else {
        return false;
    };
    let origin_host = match parsed.host_str() {
        Some(host) => match parsed.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.to_string(),
        },
        None => String::new(),
    };
    if !origin_host.is_empty() {
        if let Some(host) = headers.get("host").and_then(|value| value.to_str().ok()) {
            if origin_host == host {
                return true;
            }
        }
    }
    let allowed = std::env::var("CORS_ORIGINS").unwrap_or_else(|_| "*".to_string());
    allowed
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .any(|entry| entry == origin || entry == "*")
}
