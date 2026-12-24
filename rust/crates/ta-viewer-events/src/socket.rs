use crate::{
    App,
    access::{Access, Chat, Identity},
    feed::{Batch, frame},
    log,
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
use tokio::sync::watch;
use tokio_stream::{StreamExt, StreamMap, wrappers::BroadcastStream};

/// Each chat is kept with the grant its feed was chosen for.
type Subscriptions = StreamMap<(Chat, Limited), BroadcastStream<Batch>>;

/// Why the viewer closes a socket: the close code and its text.
type End = (u16, &'static str);
const REVOKED: End = (4001, "Session revoked");
/// The session may still be valid. 1013 asks the page to try again later.
const AWAY: End = (1013, "Database temporarily unavailable");

/// False once the login lost the chat, or got a grant after it subscribed
/// without one: its feed then shows more than the login may see.
fn serves(access: &Access, (chat, limited): &(Chat, Limited)) -> bool {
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
    ended: Option<Extension<watch::Receiver<()>>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(Extension(user)) = user.filter(|_| origin_allowed(&app, &headers)) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let identity = Identity::new(&app, user, &headers);
    ws.on_upgrade(move |socket| run(socket, app, identity, ended.map(|e| e.0)))
}

/// Returns when a session of this process ended. Never without that signal.
async fn session_ended(signal: &mut Option<watch::Receiver<()>>) {
    if let Some(signal) = signal
        && signal.changed().await.is_ok()
    {
        return;
    }
    std::future::pending().await
}

async fn close(socket: &mut WebSocket, (code, reason): End) {
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
}

async fn send(socket: &mut WebSocket, mut frame: Value) -> Result<(), &'static str> {
    // Every frame leaves here, so v10 timestamps and booleans are written in one place,
    // whether the event came from the backup's notification or from polling.
    ta_viewer_shape::frame(&mut frame);
    let sent = socket.send(Message::Text(frame.to_string().into()));
    match tokio::time::timeout(Duration::from_secs(10), sent).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err("the connection is closed"),
        Err(_) => Err("no answer within 10s"),
    }
}

/// The access this socket still has. An outage ends every socket.
pub(crate) async fn check(app: &App, identity: &Identity) -> Result<Access, End> {
    let checked = identity.refresh(app).await;
    if let Err(e) = &checked
        && app.check_failed.due()
    {
        log::warn(format_args!(
            "Session revalidation sweep failed ({})",
            ta_db::describe_sqlx_error(e)
        ));
    }
    checked.map_err(|_| AWAY)?.ok_or(REVOKED)
}

/// Whether the socket may stay open, with every chat it subscribed to.
async fn keeps(app: &App, identity: &Identity, subscriptions: &Subscriptions) -> Result<(), End> {
    let access = check(app, identity).await?;
    if subscriptions.keys().all(|key| serves(&access, key)) {
        Ok(())
    } else {
        Err(REVOKED)
    }
}

/// The chat of a live event, as it is in the archive now.
pub(crate) async fn current(app: &App, chat: &Chat) -> Result<Option<Chat>, End> {
    let read = app.resolve(&chat.chat_ref).await;
    if let Err(e) = &read
        && app.read_failed.due()
    {
        log::warn(format_args!(
            "Realtime chat resolution failed ({}); dropping event",
            ta_db::describe_sqlx_error(e)
        ));
    }
    read.map_err(|_| AWAY)
}

pub async fn action(
    app: &App,
    identity: &Identity,
    subscriptions: &mut Subscriptions,
    request: Value,
) -> Result<Option<Value>, End> {
    let action = request["action"].as_str();
    if action == Some("ping") {
        return Ok(Some(json!({"type":"pong"})));
    }
    let Some(name) = request["chat_ref"].as_str().filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    match action {
        Some("subscribe") => {
            let access = check(app, identity).await?;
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

async fn run(
    mut socket: WebSocket,
    app: Arc<App>,
    identity: Identity,
    mut ended: Option<watch::Receiver<()>>,
) {
    let Ok(_permit) = app.connections.try_acquire() else {
        log::warn(format_args!(
            "WebSocket refused: connection cap reached ({})",
            app.settings.connections
        ));
        return close(&mut socket, (1013, "Too many connections")).await;
    };
    let mut subscriptions = Subscriptions::new();
    let mut ticks = tokio::time::interval(Duration::from_secs(2));
    let end = loop {
        tokio::select! {
            // The regular checks keep their times. If they all started again
            // here, every open page would ask the database at the same moment.
            () = session_ended(&mut ended) => if let Err(end) = keeps(&app, &identity, &subscriptions).await { break end },
            _ = ticks.tick() => if let Err(end) = keeps(&app, &identity, &subscriptions).await { break end },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    let request = match serde_json::from_str(&text) {
                        Ok(request @ Value::Object(_)) => request,
                        Ok(_) => return log::error("WebSocket error: the message is not a JSON object"),
                        Err(error) => return log::error(format_args!("WebSocket error: {error}")),
                    };
                    match action(&app,&identity,&mut subscriptions,request).await {
                        Err(end) => break end,
                        Ok(Some(reply)) => if send(&mut socket,reply).await.is_err() { return },
                        Ok(None) => {}
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Binary(_))) => return log::error("WebSocket error: the message is not text"),
                _ => return,
            },
            Some((key, result)) = subscriptions.next(), if !subscriptions.is_empty() => {
                let Ok(batch) = result else { return };
                for event in batch.iter() {
                    let access = match check(&app, &identity).await {
                        Ok(access) => access,
                        Err(end) => return close(&mut socket, end).await,
                    };
                    match current(&app, &key.0).await {
                        Err(end) => return close(&mut socket, end).await,
                        Ok(chat) if serves(&access, &key) && chat.as_ref() == Some(&key.0) => {}
                        Ok(_) => return close(&mut socket, REVOKED).await,
                    }
                    if let Err(reason) = send(&mut socket,frame(event.clone(),access.no_download)).await {
                        log::warn(format_args!("Failed to send to websocket: {reason}"));
                        return;
                    }
                }
            }
        }
    };
    close(&mut socket, end).await;
}
