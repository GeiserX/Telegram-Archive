use crate::{
    App,
    access::{Chat, Identity},
    vapid,
};
use axum::{
    Extension, Json,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode, header::USER_AGENT},
    response::IntoResponse,
};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use sqlx::FromRow;
use std::{
    collections::{HashMap, hash_map::Entry},
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};
use ta_db::{
    Claimant, Collision, Database, PushOwner, SenderSource,
    viewer_log::{PUSH, REALTIME},
};
use ta_scope::{ChatScope, Limited, Principal};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{Instant, timeout, timeout_at},
};
use tokio_stream::wrappers::ReceiverStream;
use url::{Host, Url};

type Error = axum::response::Response;
type Reply = Result<Json<Value>, Error>;

fn bad(detail: &str) -> Error {
    (StatusCode::BAD_REQUEST, Json(json!({"detail":detail}))).into_response()
}
fn unavailable(err: sqlx::Error) -> Error {
    let mut resp = (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"detail":"Database temporarily unavailable"})),
    )
        .into_response();
    resp.extensions_mut()
        .insert(ta_db::ErrorCause(ta_db::describe_sqlx_error(&err)));
    resp
}
fn unauthorized() -> Error {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({"detail":"Unauthorized"})),
    )
        .into_response()
}
fn field<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data[key].as_str().filter(|s| !s.is_empty())
}

pub async fn config(State(app): State<Arc<App>>) -> Json<Value> {
    let keys = app.keys().await;
    Json(
        json!({"mode":app.settings.mode,"enabled":keys.is_some(),"vapid_public_key":keys.map(|k|&k.public)}),
    )
}

// Accept only global unicast addresses. Check every answer and reuse this
// resolution for the actual POST, with redirects and proxies disabled.
fn public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => {
            let [a, b, c, _] = v.octets();
            !v.is_private()
                && !v.is_loopback()
                && !v.is_link_local()
                && !v.is_documentation()
                && a != 0
                && a < 224
                && !(a == 100 && (64..128).contains(&b))
                && !(a == 198 && matches!(b, 18 | 19))
                && !(a == 192 && ((b == 0 && c == 0) || (b == 88 && c == 99)))
        }
        IpAddr::V6(v) => {
            let [a, b, ..] = v.segments();
            // Match the public allocations inside 2001::/23 recognized by
            // Python 3.14 ipaddress. All other special addresses stay excluded.
            if a == 0x2001 && b < 0x200 {
                let [_, _, c, d, e, f, g, h] = v.segments();
                return match b {
                    1 => [c, d, e, f, g] == [0; 5] && matches!(h, 1 | 2),
                    3 | 0x20..=0x3f => true,
                    4 => c == 0x112,
                    _ => false,
                };
            }
            (0x2000..0x4000).contains(&a)
                && !(a == 0x2001 && (b == 0xdb8))
                && a != 0x2002
                && !(0x3ff0..=0x3fff).contains(&a)
        }
    }
}

pub(crate) fn client(host: &str, addresses: &[SocketAddr]) -> Option<reqwest::ClientBuilder> {
    let Some(tls) = ta_http::tls_config(None) else {
        PUSH.warn("Push notification error: TLS configuration unavailable");
        return None;
    };
    let client = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .user_agent(ta_http::USER_AGENT)
        .no_proxy()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .resolve_to_addrs(host, addresses);
    Some(client)
}

async fn endpoint(raw: &str) -> Option<(Url, Vec<SocketAddr>)> {
    let url = Url::parse(raw).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let port = url.port_or_known_default()?;
    let addrs = match url.host()? {
        Host::Domain(name) => {
            let clean = name.trim_end_matches('.');
            if clean.is_empty()
                || clean == "localhost"
                || clean.ends_with(".local")
                || clean.ends_with(".internal")
            {
                return None;
            }
            timeout(
                Duration::from_secs(5),
                tokio::net::lookup_host((name, port)),
            )
            .await
            .ok()?
            .ok()?
            .collect()
        }
        Host::Ipv4(ip) => vec![SocketAddr::new(ip.into(), port)],
        Host::Ipv6(ip) => vec![SocketAddr::new(ip.into(), port)],
    };
    (!addrs.is_empty() && addrs.iter().all(|a| public(a.ip()))).then_some((url, addrs))
}

pub async fn subscribe(
    State(app): State<Arc<App>>,
    user: Option<Extension<Principal>>,
    headers: HeaderMap,
    body: Bytes,
) -> Reply {
    let Extension(user) = user.ok_or_else(unauthorized)?;
    if app.keys().await.is_none() {
        return Err(bad(
            "Push notifications not enabled. Set PUSH_NOTIFICATIONS=full",
        ));
    }
    let data: Value = serde_json::from_slice(&body).map_err(|_| bad("Invalid JSON"))?;
    let (Some(raw), Some(p256dh), Some(auth)) = (
        field(&data, "endpoint"),
        field(&data["keys"], "p256dh"),
        field(&data["keys"], "auth"),
    ) else {
        return Err(bad("Missing required subscription data"));
    };
    if !data["chat_id"].is_null() {
        return Err(bad("chat_id is no longer accepted; send chat_ref"));
    }
    // Keys the encoder would refuse can never receive a push: refuse them now
    // instead of storing a registration that answers "subscribed" and is dead.
    if !vapid::valid_keys(p256dh, auth) {
        return Err(bad("Invalid subscription keys"));
    }
    endpoint(raw).await.ok_or_else(|| {
        crate::log::warn("Rejected push subscription with invalid endpoint");
        bad("Invalid subscription endpoint")
    })?;
    let identity = Identity::new(&app, user, &headers);
    let access = identity
        .refresh(&app)
        .await
        .map_err(unavailable)?
        .ok_or_else(unauthorized)?;
    let missing = || {
        (
            StatusCode::NOT_FOUND,
            Json(json!({"detail":"Chat not found"})),
        )
            .into_response()
    };
    let topic = match &data["chat_ref"] {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        Value::String(name) => {
            let chat = app
                .resolve(name)
                .await
                .map_err(unavailable)?
                .filter(|c| access.allows(c))
                .ok_or_else(missing)?;
            if !app.displayed(chat.id).await.map_err(unavailable)? {
                return Err(missing());
            }
            Some(chat)
        }
        _ => return Err(missing()),
    };
    let user = &identity.user;
    let name = topic.as_ref().map(|c| c.chat_ref.as_str());
    let agent: String = headers
        .get(USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .chars()
        .take(500)
        .collect();
    // A channel records only its owner name, and delivery decides by that
    // name. Session liveness, grant snapshots, ownership and the channel
    // upsert all run in one transaction that holds the name, so a logout,
    // reset, end-all or link change that removes the name's channels either
    // committed first and is seen here, or runs after and removes this one.
    // A refusal stores nothing; the session stays valid for reads and sockets.
    const UPSERT: &str = "INSERT INTO push_subscriptions (endpoint,p256dh,auth,chat_id,username,allowed_chat_ids,allowed_accounts,allowed_chat_refs,user_agent)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9)
         ON CONFLICT(endpoint) DO UPDATE SET p256dh=excluded.p256dh, auth=excluded.auth, chat_id=excluded.chat_id,
         username=excluded.username, allowed_chat_ids=excluded.allowed_chat_ids, allowed_accounts=excluded.allowed_accounts,
         allowed_chat_refs=excluded.allowed_chat_refs, user_agent=excluded.user_agent,
         last_used_at=CURRENT_TIMESTAMP RETURNING id";
    let failed = |err: sqlx::Error| {
        let mut resp = (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail":"Failed to store subscription"})),
        )
            .into_response();
        resp.extensions_mut()
            .insert(ta_db::ErrorCause(ta_db::describe_sqlx_error(&err)));
        resp
    };
    macro_rules! register {
        ($tx:expr, $refresh:ident) => {{
            let mut tx = $tx;
            // Lock order: the name first, then plain reads only. The purge
            // paths hold session and link rows when they take the name, so
            // a row lock or row write here would close a lock cycle on
            // PostgreSQL. The test postgres_purge_holding_rows_and_subscribe_
            // holding_the_name_do_not_deadlock pins this.
            ta_db::lock_name(&mut *tx, &user.username)
                .await
                .map_err(unavailable)?;
            let access = identity
                .$refresh(&app, &mut *tx)
                .await
                .map_err(unavailable)?
                .ok_or_else(unauthorized)?;
            if let Some(chat) = &topic
                && !access.allows(chat)
            {
                return Err(missing());
            }
            let (accounts, granted_refs) = access.snapshot();
            // The topic column is numeric. Intersect the grant with the requested
            // ref so equal chat ids on another account cannot match this topic.
            let refs = name.map(|r| json!([r]).to_string()).or(granted_refs);
            let legacy = (accounts.is_some() || refs.is_some()).then_some("[]");
            let owner = ta_db::push_owner(
                &mut *tx,
                &user.username,
                &app.settings.configured,
                ta_clock::now().naive_utc(),
            )
            .await
            .map_err(unavailable)?;
            registrable(owner, user, access.source)?;
            sqlx::query_scalar::<_, i32>(UPSERT)
                .bind(raw)
                .bind(p256dh)
                .bind(auth)
                .bind(topic.as_ref().map(|c| c.id))
                .bind(&user.username)
                .bind(legacy)
                .bind(accounts)
                .bind(refs)
                .bind(agent)
                .fetch_one(&mut *tx)
                .await
                .map_err(failed)?;
            tx.commit().await.map_err(failed)?;
        }};
    }
    match &app.db {
        Database::Sqlite(pool) => register!(
            pool.begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(unavailable)?,
            refresh_sqlite
        ),
        Database::Postgres(pool) => {
            register!(pool.begin().await.map_err(unavailable)?, refresh_postgres)
        }
    }
    PUSH.info(format_args!(
        "Push subscription stored for {}",
        logged_name(user)
    ));
    Ok(Json(json!({"status":"subscribed","chat_ref":name})))
}

/// 9.x also logs the start of the endpoint, which says which browser it is.
fn logged_name(user: &Principal) -> &str {
    match user.username.as_str() {
        "" => "anonymous",
        name => name,
    }
}

/// A session registers under its name only when it is the name's owner and
/// of the owner's kind: a share session for its own link, a viewer session
/// for a viewer account, a master session for a configured principal. The
/// anonymous viewer is the one configured principal with the viewer role
/// (`ta-viewer-access`): `anonymous` is configured only while no login is,
/// so no viewer account session can carry that name then. A refusal says
/// what to change.
fn registrable(owner: PushOwner, user: &Principal, source: Option<i32>) -> Result<(), Error> {
    let refused = |status: StatusCode, detail: &str| {
        Err((status, Json(json!({ "detail": detail }))).into_response())
    };
    let token = user.role == "token";
    match owner {
        PushOwner::Owner(Claimant::Share(id)) if token && source == Some(id) => Ok(()),
        PushOwner::Owner(Claimant::Viewer) if user.role == "viewer" => Ok(()),
        PushOwner::Owner(Claimant::Configured)
            if user.role == "master" || (user.role == "viewer" && user.username == "anonymous") =>
        {
            Ok(())
        }
        PushOwner::Collision(Collision::SharedLabel) => refused(
            StatusCode::CONFLICT,
            "Push is unavailable: more than one share link has this label. Rename one of the links.",
        ),
        PushOwner::Collision(Collision::DeadLink) => refused(
            StatusCode::CONFLICT,
            "Push is unavailable: a share link with this label still exists (expired or revoked). Delete or rename it to turn on push for this name.",
        ),
        PushOwner::Collision(Collision::SharedName) => refused(
            StatusCode::CONFLICT,
            "Push is unavailable: this name belongs to more than one account or share link. Rename one of them.",
        ),
        _ if token => refused(
            StatusCode::FORBIDDEN,
            "Push is unavailable: this share link has expired, was revoked or was renamed.",
        ),
        _ => refused(
            StatusCode::FORBIDDEN,
            "Push is unavailable for this account.",
        ),
    }
}

pub async fn unsubscribe(
    State(app): State<Arc<App>>,
    user: Option<Extension<Principal>>,
    body: Bytes,
) -> Reply {
    let Extension(user) = user.ok_or_else(unauthorized)?;
    if app.settings.mode != "full" {
        return Err(bad("Push notifications not enabled"));
    }
    let data: Value = serde_json::from_slice(&body).map_err(|_| bad("Invalid JSON"))?;
    let raw = field(&data, "endpoint").ok_or_else(|| bad("Missing endpoint"))?;
    // The browser has already left the push service. A failed delete must say
    // so, so the browser keeps the endpoint and retries; a missing row is
    // still a success.
    let removed = query!(
        &app.db,
        fetch_optional,
        (i32,),
        "DELETE FROM push_subscriptions WHERE endpoint=$1 AND username=$2 RETURNING id",
        raw,
        &user.username
    )
    .map_err(unavailable)?;
    if removed.is_some() {
        PUSH.info(format_args!(
            "Push subscription removed for {}",
            logged_name(&user)
        ));
    }
    Ok(Json(json!({"status":"unsubscribed"})))
}

#[derive(FromRow)]
pub struct Subscription {
    id: i32,
    endpoint: String,
    p256dh: String,
    auth: String,
    username: Option<String>,
    chat_id: Option<i64>,
    allowed_chat_ids: Option<String>,
    allowed_accounts: Option<String>,
    allowed_chat_refs: Option<String>,
}

/// The devices that may receive this chat, each with whether its login is
/// limited, which decides the sender details its text may name.
pub async fn recipients(app: &App, chat: &Chat) -> sqlx::Result<Vec<(Subscription, Limited)>> {
    if !app.displayed(chat.id).await? {
        return Ok(vec![]);
    }
    let rows = query!(&app.db,fetch_all,Subscription,
        "SELECT id, endpoint, p256dh, auth, username, chat_id, allowed_chat_ids, allowed_accounts, allowed_chat_refs
         FROM push_subscriptions WHERE chat_id IS NULL OR chat_id=$1",chat.id)?;
    let mut out = vec![];
    let mut live = HashMap::new();
    for row in rows {
        let scope = ChatScope::from_columns(
            [],
            row.allowed_accounts.as_deref(),
            row.allowed_chat_refs.as_deref(),
            row.allowed_chat_ids.is_some(),
        );
        if !chat.allowed(&scope) {
            continue;
        }
        let owner = row.username.clone().unwrap_or_default();
        if !live.contains_key(&owner) {
            let scopes = app.owner_scopes(&owner).await?;
            live.insert(owner.clone(), scopes);
        }
        if let Some(scopes) = &live[&owner]
            && scopes.iter().all(|s| chat.allowed(s))
        {
            // A channel for one chat stores that chat as its grant, whoever
            // registered it. Any other stored grant came from the login.
            let stored = (row.chat_id.is_none() && scope.limited().get()).then_some(&scope);
            let limited = Limited::of(scopes.iter().chain(stored));
            out.push((row, limited));
        }
    }
    Ok(out)
}

impl Subscription {
    #[cfg(test)]
    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    // A logout, replacement or grant change can happen while this delivery
    // waits for a slot or for DNS. Do not send to a stale registration.
    pub(crate) async fn current(&self, app: &App, chat: &Chat) -> sqlx::Result<bool> {
        let name = self.username.as_deref().unwrap_or_default();
        let existing = query!(&app.db,fetch_optional,(i32,),
            "SELECT id FROM push_subscriptions WHERE id=$1 AND endpoint=$2 AND p256dh=$3 AND auth=$4
             AND COALESCE(username,'')=$5 AND (chat_id IS NULL OR chat_id=$6)
             AND allowed_accounts IS NOT DISTINCT FROM $7 AND allowed_chat_refs IS NOT DISTINCT FROM $8
             AND allowed_chat_ids IS NOT DISTINCT FROM $9",
             self.id,&self.endpoint,&self.p256dh,&self.auth,name,chat.id,&self.allowed_accounts,&self.allowed_chat_refs,&self.allowed_chat_ids)?;
        Ok(existing.is_some()
            && app.owner_allows(name, chat).await?
            && app.resolve(&chat.chat_ref).await?.as_ref() == Some(chat))
    }

    // Only 404 and 410 say the subscription is gone. A 403 answers a request
    // the push service refused, often for our own VAPID or clock state, and
    // deleting on it would silently drop every device of that service.
    pub async fn prune(&self, app: &App, status: u16) {
        if !(200..300).contains(&status) {
            PUSH.warn(format!("Push notification failed: HTTP {status}"));
        }
        if matches!(status, 404 | 410) {
            let removed = query!(&app.db,fetch_optional,(i32,),
                "DELETE FROM push_subscriptions WHERE id=$1 AND endpoint=$2 AND p256dh=$3 AND auth=$4
                 AND username IS NOT DISTINCT FROM $5 RETURNING id",self.id,&self.endpoint,&self.p256dh,&self.auth,&self.username);
            if matches!(removed, Ok(Some(_))) {
                PUSH.info("Push subscription removed: the push service no longer has it");
            }
        }
    }

    async fn send_with<R, RFut, F, Fut>(
        &self,
        app: &App,
        chat: &Chat,
        keys: &vapid::Keys,
        payload: &[u8],
        resolve: &R,
        transport: &F,
    ) -> bool
    where
        R: Fn(String) -> RFut + Sync,
        RFut: std::future::Future<Output = Option<(Url, Vec<SocketAddr>)>> + Send,
        F: Fn(reqwest::Client, Url, String, Vec<u8>) -> Fut + Sync,
        Fut: std::future::Future<Output = Option<u16>> + Send,
    {
        let Some(body) = vapid::encrypt(&self.p256dh, &self.auth, payload) else {
            PUSH.warn("Push notification error: encryption failed");
            return false;
        };
        // Resolve DNS and build the pinned HTTP client BEFORE checking `current()`
        // so a logout or grant revocation during the lookup (up to 5 s) cancels
        // delivery before any POST is sent.
        let Some((url, addresses)) = resolve(self.endpoint.clone()).await else {
            PUSH.warn("Push notification error: invalid endpoint");
            return false;
        };
        let Some(client) = build_client(&url, &addresses) else {
            return false;
        };
        let auth = keys.authorization(&url.origin().ascii_serialization(), &app.settings.contact);
        if !matches!(self.current(app, chat).await, Ok(true)) {
            return false;
        }
        let Some(status) = transport(client, url, auth, body).await else {
            return false;
        };
        self.prune(app, status).await;
        (200..300).contains(&status)
    }
}

// Web Push follows the live notification path only, as in Python: the
// bridge hands each resolved `new_message` frame to `notify`, which queues it
// and returns. Rows written by backups, imports, catch-up or listener
// backfills send no notification, so they send no push.
//
// The socket path never waits on a push service. A full queue drops the
// newest notice, as the notification receiver drops callbacks past its
// limit. At most NOTICES notices deliver at once, each to at most SENDS
// devices at once, and the queue holds at most QUEUE notices.
pub(crate) const QUEUE: usize = 256;
const NOTICES: usize = 4;
const SENDS: usize = 8;
// Preview length in code points. A notice keeps one more to know if it was cut.
const PREVIEW: usize = 100;

/// How long the push for a message waits for its sender's name, from the
/// arrival of the message (#1026). Nothing else waits: a held push takes no
/// place in the queue.
const NAME_WAIT: Duration = Duration::from_secs(5);

/// The pushes that wait, by account, chat and message. The waiting task owns
/// its entry and alone removes it. The sender is taken when the wait ends.
type Key = (i32, i64, i64);
type Waiting = Mutex<HashMap<Key, Option<oneshot::Sender<Option<String>>>>>;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(crate) struct Queue {
    tx: mpsc::Sender<Notice>,
    // Taken once by `start`. Until then notices wait here, so tests can
    // inspect the queue without a delivery task or network access.
    pub(super) rx: Mutex<Option<mpsc::Receiver<Notice>>>,
    // Set once at a clean stop: the task takes no more notices.
    pub(super) stop: watch::Sender<bool>,
    // At most QUEUE per account, so that no account uses up another's.
    waiting: Arc<Waiting>,
}

impl Default for Queue {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel(QUEUE);
        Self {
            tx,
            rx: Mutex::new(Some(rx)),
            stop: watch::Sender::new(false),
            waiting: Arc::default(),
        }
    }
}

impl Queue {
    /// Queue the push of a message. With `pending` it first waits for the end
    /// of the name lookup, up to NAME_WAIT. A repeated event joins a push that
    /// waits, and ends the wait when it has a name or no lookup. A push whose
    /// wait is over then waits for room in the queue. A clean stop drops a
    /// waiting push, like any notice still queued.
    fn push(&self, mut notice: Notice, pending: bool) {
        let key = (notice.chat.account_id, notice.chat.id, notice.message_id);
        let (found, name) = oneshot::channel();
        {
            let mut waiting = lock(&self.waiting);
            let room = waiting.keys().filter(|k| k.0 == key.0).count() < QUEUE;
            match waiting.entry(key) {
                Entry::Occupied(mut held) => {
                    if (notice.sender.is_some() || !pending)
                        && let Some(found) = held.get_mut().take()
                    {
                        let _ = found.send(notice.sender);
                    }
                    return;
                }
                Entry::Vacant(place) if pending && room => {
                    place.insert(Some(found));
                }
                Entry::Vacant(_) => {
                    // Full or closed: drop this notice, keep the socket path moving.
                    let _ = self.tx.try_send(notice);
                    return;
                }
            }
        }
        let deadline = Instant::now() + NAME_WAIT;
        let waiting = self.waiting.clone();
        let tx = self.tx.downgrade();
        let mut stop = self.stop.subscribe();
        tokio::spawn(async move {
            let stopped = async {
                let _ = stop.wait_for(|stopped| *stopped).await;
            };
            let send = async {
                let name = timeout_at(deadline, name).await;
                notice.sender = name.ok().and_then(Result::ok).flatten();
                if let Some(tx) = tx.upgrade() {
                    let _ = tx.send(notice).await;
                }
            };
            tokio::select! {
                biased;
                () = stopped => {}
                () = send => {}
            }
            lock(&waiting).remove(&key);
        });
    }

    /// End the wait of a message's push, with the name if one was found.
    fn release(&self, key: Key, name: Option<&str>) {
        let mut waiting = lock(&self.waiting);
        if let Some(found) = waiting.get_mut(&key).and_then(Option::take) {
            let _ = found.send(name.map(str::to_owned));
        }
    }
}

/// One live message, reduced to what its push needs.
pub(crate) struct Notice {
    pub(super) chat: Chat,
    pub(super) message_id: i64,
    // At most PREVIEW + 1 code points; empty or absent text is "[Media]".
    pub(super) text: String,
    pub(super) sender: Option<String>,
    // Looked up only when the frame names no sender.
    pub(super) sender_id: Option<i64>,
}

// Python truthiness for a decoded JSON value.
fn falsy(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    }
}

// `resolve_sender_display_name`: the capture-time sender name, then the
// user's first and last name, then the username.
fn sender_name(
    sender: Option<&str>,
    first: Option<&str>,
    last: Option<&str>,
    username: Option<&str>,
) -> Option<String> {
    let full = format!("{} {}", first.unwrap_or_default(), last.unwrap_or_default());
    [sender, Some(full.as_str()), username]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|v| !v.is_empty())
        .map(str::to_owned)
}

impl Notice {
    /// Read the `new_message` frame the bridge publishes. A shape Python
    /// cannot read (no message object, text or id of another type) sends
    /// no push there either.
    pub(super) fn from_event(chat: &Chat, event: &Value) -> Option<Self> {
        if event["type"] != "new_message" {
            return None;
        }
        let message = event["message"].as_object()?;
        static NULL: Value = Value::Null;
        let get = |key: &str| message.get(key).unwrap_or(&NULL);
        let text = match get("text") {
            v if falsy(v) => "[Media]",
            Value::String(s) => s.as_str(),
            _ => return None,
        };
        let message_id = match message.get("id") {
            None => 0,
            Some(v) => v.as_i64()?,
        };
        let sender = sender_name(
            get("sender_name").as_str(),
            get("first_name").as_str(),
            get("last_name").as_str(),
            get("username").as_str(),
        );
        Some(Self {
            chat: chat.clone(),
            message_id,
            text: text.chars().take(PREVIEW + 1).collect(),
            sender_id: get("sender_id").as_i64().filter(|id| *id != 0),
            sender,
        })
    }

    pub fn payload(&self, title: Option<&str>, sender: Option<&str>) -> Value {
        let mut chars = self.text.chars();
        let mut preview: String = chars.by_ref().take(PREVIEW).collect();
        if chars.next().is_some() {
            preview.push_str("...");
        }
        let body = match sender {
            Some(name) => format!("{name}: {preview}"),
            None => preview,
        };
        let name = &self.chat.chat_ref;
        let id = self.message_id;
        json!({"title":title.filter(|s|!s.is_empty()).unwrap_or("Telegram"),
            "body":body,"icon":"/static/favicon.ico","tag":format!("chat-{name}"),
            "data":{"type":"new_message","chat_ref":name,"message_id":id,"url":format!("/?chat={name}&msg={id}")},
            "timestamp":format!("{:?}",ta_clock::now().naive_utc())})
    }

    /// Complete the payload from the database: the chat title, and the
    /// sender row when the frame named nobody. A frame's own names are what
    /// the receiving account's session saw.
    pub(super) async fn render(&self, app: &App, source: SenderSource) -> sqlx::Result<Value> {
        let title = query!(
            &app.db,
            fetch_optional,
            (Option<String>,),
            "SELECT title FROM chats WHERE account_id=$1 AND id=$2",
            self.chat.account_id,
            self.chat.id
        )?
        .and_then(|(t,)| t);
        let mut sender = self.sender.clone();
        if sender.is_none()
            && let Some(id) = self.sender_id
        {
            type Names = (Option<String>, Option<String>, Option<String>);
            let user = if source.own() {
                query!(
                    &app.db,
                    fetch_optional,
                    Names,
                    "SELECT first_name,last_name,username FROM chats WHERE account_id=$1 AND id=$2 AND id>0",
                    self.chat.account_id,
                    id
                )?
            } else {
                query!(
                    &app.db,
                    fetch_optional,
                    Names,
                    "SELECT first_name,last_name,username FROM users WHERE id=$1",
                    id
                )?
            };
            if let Some((first, last, username)) = user {
                sender = sender_name(None, first.as_deref(), last.as_deref(), username.as_deref());
            }
        }
        Ok(self.payload(title.as_deref(), sender.as_deref()))
    }
}

/// Queue a push for a `new_message` frame after the bridge resolved its
/// chat. Never waits: the socket delivery that follows is not delayed by
/// the database or a push service.
pub(super) fn notify(app: &App, chat: &Chat, event: &Value) {
    if app.settings.mode != "full" {
        return;
    }
    if let Some(notice) = Notice::from_event(chat, event) {
        app.push.push(notice, event["name_pending"] == true);
    } else if let Some(id) = event["message_id"].as_i64() {
        let name = event["sender_name"].as_str();
        if name.is_some() || event["name_pending"] == false {
            app.push.release((chat.account_id, chat.id, id), name);
        }
    }
}

fn build_client(url: &Url, addresses: &[SocketAddr]) -> Option<reqwest::Client> {
    let Some(host) = url.host_str() else {
        PUSH.warn("Push notification error: invalid endpoint host");
        return None;
    };
    let Ok(client) = client(host, addresses)?.build() else {
        PUSH.warn("Push notification error: HTTP client unavailable");
        return None;
    };
    Some(client)
}

async fn real_http_transport(
    client: reqwest::Client,
    url: Url,
    auth: String,
    body: Vec<u8>,
) -> Option<u16> {
    let Ok(result) = client
        .post(url)
        .header("Authorization", auth)
        .header("Content-Encoding", "aes128gcm")
        .header("Content-Type", "application/octet-stream")
        .header("TTL", "0")
        .body(body)
        .send()
        .await
    else {
        PUSH.warn("Push notification error: request failed");
        return None;
    };
    Some(result.status().as_u16())
}

/// Each device a notice goes to, with its own text: one per kind of login,
/// never one login's text for another. Scope, display filter and owner
/// liveness are checked here, and again per device right before its POST
/// (`Subscription::current`).
pub(super) async fn addressed(
    app: &App,
    notice: &Notice,
) -> sqlx::Result<Vec<(Subscription, String)>> {
    let subs = recipients(app, &notice.chat).await.inspect_err(|err| {
        PUSH.error(format!(
            "Failed to get push subscriptions: {}",
            ta_db::describe_sqlx_error(err)
        ));
    })?;
    let mut bodies = HashMap::new();
    let mut out = Vec::new();
    for (sub, limited) in subs {
        let body = match bodies.entry(limited) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(new) => {
                let source = app.db.sender_source(limited).await;
                let payload = notice.render(app, source).await.inspect_err(|err| {
                    REALTIME.warn(format!(
                        "Realtime callback failed: {}",
                        ta_db::describe_sqlx_error(err)
                    ));
                })?;
                new.insert(payload.to_string())
            }
        };
        out.push((sub, body.clone()));
    }
    Ok(out)
}

async fn deliver(app: &App, notice: Notice) {
    deliver_with(
        app,
        notice,
        |raw: String| async move { endpoint(&raw).await },
        real_http_transport,
    )
    .await;
}

pub(crate) async fn deliver_with<R, RFut, F, Fut>(
    app: &App,
    notice: Notice,
    resolve: R,
    transport: F,
) where
    R: Fn(String) -> RFut + Sync,
    RFut: std::future::Future<Output = Option<(Url, Vec<SocketAddr>)>> + Send,
    F: Fn(reqwest::Client, Url, String, Vec<u8>) -> Fut + Sync,
    Fut: std::future::Future<Output = Option<u16>> + Send,
{
    let Some(keys) = app.keys().await else {
        return;
    };
    let Ok(subs) = addressed(app, &notice).await else {
        return;
    };
    let sent = std::sync::atomic::AtomicUsize::new(0);
    let chat = &notice.chat;
    let resolve = &resolve;
    let transport = &transport;
    stream::iter(&subs)
        .for_each_concurrent(SENDS, |(sub, body)| {
            let sent = &sent;
            async move {
                if sub
                    .send_with(app, chat, keys, body.as_bytes(), resolve, transport)
                    .await
                {
                    sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        })
        .await;
    let sent = sent.load(std::sync::atomic::Ordering::Relaxed);
    if sent > 0 {
        PUSH.info(format!("Sent {sent} push notifications"));
    }
}

#[cfg(test)]
pub(crate) async fn deliver_with_transport<F, Fut>(app: &App, notice: Notice, transport: F)
where
    F: Fn(String, String, Vec<u8>) -> Fut + Sync,
    Fut: std::future::Future<Output = Option<u16>> + Send,
{
    let resolve = |raw: String| async move {
        if let Ok(url) = Url::parse(&raw)
            && url.scheme() == "https"
            && url.host_str() == Some("push.example")
        {
            return Some((url, vec![SocketAddr::from(([198, 51, 100, 1], 443))]));
        }
        endpoint(&raw).await
    };
    deliver_with(app, notice, resolve, |_client, url, auth, body| {
        transport(url.to_string(), auth, body)
    })
    .await;
}

/// Start the delivery task once. It holds only a weak reference: it ends
/// when the app, and with it the queue sender, is dropped, or once
/// [crate::Delivery::stop] is called.
pub fn start(app: &Arc<App>) -> Option<tokio::task::JoinHandle<()>> {
    let rx = app.push.rx.lock().ok()?.take()?;
    let weak = Arc::downgrade(app);
    let mut stop = app.push.stop.subscribe();
    let stopped = async move {
        let _ = stop.wait_for(|stopped| *stopped).await;
    };
    // The deliveries in flight finish after a stop.
    Some(tokio::spawn(
        ReceiverStream::new(rx)
            .take_until(stopped)
            .for_each_concurrent(NOTICES, move |notice| {
                let weak = weak.clone();
                async move {
                    if let Some(app) = weak.upgrade() {
                        deliver(&app, notice).await;
                    }
                }
            }),
    ))
}

#[cfg(test)]
mod address_tests {
    #[test]
    fn special_ipv6_allocations() {
        for (address, global) in [
            ("2001:3::1", true),
            ("2001:4:112::10", true),
            ("2001:4::1", false),
            ("2001:db8::1", false),
            ("::1", false),
            ("fc00::1", false),
            ("::ffff:127.0.0.1", false),
        ] {
            assert_eq!(super::public(address.parse().unwrap()), global);
        }
    }
}
