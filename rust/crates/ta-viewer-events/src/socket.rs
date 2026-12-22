use crate::{
    App,
    access::{Access, Chat, Identity},
    feed::{Batch, frame},
};
use axum::{
    Extension,
    extract::{
        State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::{
        HeaderMap, StatusCode,
        header::{HOST, ORIGIN},
    },
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use ta_scope::{Limited, Principal};
use tokio_stream::{StreamExt, StreamMap, wrappers::BroadcastStream};

/// Each chat is kept with the grant its feed was chosen for.
type Subscriptions = StreamMap<(Chat, Limited), BroadcastStream<Batch>>;

/// False once the login lost the chat, or got a grant after it subscribed
/// without one: its feed then shows more than the login may see.
fn current(access: &Access, (chat, limited): &(Chat, Limited)) -> bool {
    access.allows(chat) && (limited.get() || !access.limited().get())
}

pub fn origin_allowed(app: &App, headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(ORIGIN) else {
        return true;
    };
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    if origin.is_empty() || (origin != "*" && app.settings.origins.contains(origin)) {
        return true;
    }
    let Some(host) = headers.get(HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    origin
        .split_once("://")
        .is_some_and(|(scheme, authority)| matches!(scheme, "http" | "https") && authority == host)
}

pub async fn upgrade(
    State(app): State<Arc<App>>,
    user: Option<Extension<Principal>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(Extension(user)) = user.filter(|_| origin_allowed(&app, &headers)) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let identity = Identity::new(&app, user, &headers);
    ws.on_upgrade(move |socket| run(socket, app, identity))
}

async fn close(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

async fn send(socket: &mut WebSocket, mut frame: Value) -> bool {
    // Every frame leaves here, so v10 timestamps and booleans are written in one place,
    // whether the event came from the backup's notification or from polling.
    ta_viewer_shape::frame(&mut frame);
    matches!(
        tokio::time::timeout(
            Duration::from_secs(10),
            socket.send(Message::Text(frame.to_string().into()))
        )
        .await,
        Ok(Ok(()))
    )
}

pub async fn action(
    app: &App,
    identity: &Identity,
    subscriptions: &mut Subscriptions,
    request: Value,
) -> Result<Option<Value>, ()> {
    let action = request["action"].as_str();
    if action == Some("ping") {
        return Ok(Some(json!({"type":"pong"})));
    }
    let Some(name) = request["chat_ref"].as_str().filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    match action {
        Some("subscribe") => {
            let access = identity.refresh(app).await.ok().flatten().ok_or(())?;
            let denied = json!({"type":"subscribe_denied","chat_ref":name});
            let Some(chat) = app
                .resolve(name)
                .await
                .ok()
                .flatten()
                .filter(|c| access.allows(c))
            else {
                return Ok(Some(denied));
            };
            if !app.displayed(chat.id).await.unwrap_or(false) {
                return Ok(Some(denied));
            }
            if !subscriptions.keys().any(|(kept, _)| *kept == chat) {
                if subscriptions.len() >= app.settings.subscriptions {
                    return Ok(Some(
                        json!({"type":"subscribe_denied","chat_ref":name,"reason":"subscription_limit"}),
                    ));
                }
                let limited = access.limited();
                let Ok(stream) = app.feeds.subscribe(&app.db, chat.clone(), limited).await else {
                    return Ok(Some(denied));
                };
                subscriptions.insert((chat, limited), stream);
            }
            Ok(Some(json!({"type":"subscribed","chat_ref":name})))
        }
        Some("unsubscribe") => {
            let key = subscriptions.keys().find(|(c, _)| c.chat_ref == name);
            if let Some(key) = key.cloned() {
                subscriptions.remove(&key);
            }
            Ok(Some(json!({"type":"unsubscribed","chat_ref":name})))
        }
        _ => Ok(None),
    }
}

async fn run(mut socket: WebSocket, app: Arc<App>, identity: Identity) {
    let Ok(_permit) = app.connections.try_acquire() else {
        return close(&mut socket, 1013, "Too many connections").await;
    };
    let mut subscriptions = Subscriptions::new();
    let mut check = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! {
            _ = check.tick() => {
                let Ok(Some(access)) = identity.refresh(&app).await else { break };
                if subscriptions.keys().any(|key| !current(&access, key)) { break }
            }
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    let Ok(request @ Value::Object(_)) = serde_json::from_str(&text) else { return };
                    match action(&app,&identity,&mut subscriptions,request).await {
                        Err(()) => break,
                        Ok(Some(reply)) => if !send(&mut socket,reply).await { return },
                        Ok(None) => {}
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => return,
            },
            Some((key, result)) = subscriptions.next(), if !subscriptions.is_empty() => {
                let Ok(batch) = result else { return };
                for event in batch.iter() {
                    let Ok(Some(access)) = identity.refresh(&app).await else { return close(&mut socket,4001,"Session revoked").await };
                    if !current(&access, &key) || app.resolve(&key.0.chat_ref).await.ok().flatten().as_ref()!=Some(&key.0) {
                        return close(&mut socket,4001,"Session revoked").await;
                    }
                    if !send(&mut socket,frame(event.clone(),access.no_download)).await { return }
                }
            }
        }
    }
    close(&mut socket, 4001, "Session revoked").await;
}
