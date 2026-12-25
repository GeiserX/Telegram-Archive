//! Viewer authentication for the archive. Serve with
//! `into_make_service_with_connect_info::<SocketAddr>()` for direct peer IPs.
//! Pass only protected routes to [router]. Merge public assets and health
//! routes into the returned router separately.
mod config;
mod log;
mod oidc;
mod routes;
mod store;
#[cfg(test)]
mod tests;

use axum::{
    Extension, Json, Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use config::{Config, RequestInfo};
use serde_json::json;
use std::{
    collections::{BTreeSet, HashMap},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
pub use store::{end_session, protect_sessions, revoke_share, revoke_viewer};
use ta_db::Database;
use ta_scope::{ChatScope, Principal};
use ta_viewer_admin::{LiveSessions, Revocation};
use tokio::sync::{Semaphore, watch};

type Access = Arc<Auth>;

const TOUCH_INTERVAL_SECS: f64 = 60.0;
const MAX_CACHED_SESSIONS: usize = 1024;
/// How many times, 50 ms apart, an uncached session is read again while SQLite is
/// locked, so a short write does not answer 503.
const COLD_RETRIES: u32 = 5;
/// How long after its last successful database read a cached session still
/// answers while the database is unreadable. A session ended in another
/// process, or by a revocation this cache never heard of, therefore stops
/// working within this many seconds, well inside the documented 60 s for a
/// second viewer. Past it, the session answers 503 and keeps its cookie.
const STALE_SECS: f64 = 30.0;
/// How long a session lookup waits for the database, and the first read of a
/// password or share login for PostgreSQL. A PostgreSQL reader
/// shares the main pool, whose acquire timeout is 30 s, so without this
/// bound a lookup during an outage would fail only after STALE_SECS and the
/// cached session could no longer answer.
const LOOKUP_DEADLINE: Duration = Duration::from_secs(5);
/// The same wait on PostgreSQL for a session that the cache can answer for, so
/// a lock on the login tables holds up no page for long.
const CACHED_WAIT: Duration = Duration::from_millis(200);

#[derive(Clone)]
struct CachedSession {
    user: Identity,
    created_at: f64,
    last_touched: f64,
    // When a database read or this process's login last confirmed it.
    verified_at: f64,
    // Ended by this process. Stays refused while the database is unreadable.
    revoked: bool,
}

struct Auth {
    db: Database,
    // Session lookups only. See store::reader.
    reader: Database,
    probe: store::Probe,
    cfg: Config,
    attempts: Mutex<HashMap<String, Vec<Instant>>>,
    hashing: Arc<Semaphore>,
    // During an outage every request reads its session again.
    stale_warned: log::Seldom,
    // A configured master can still sign in when the database is offline.
    // Unpersisted credentials are never written back after recovery.
    temporary: Mutex<HashMap<String, f64>>,
    // Recently validated persisted sessions, kept so a transient database
    // error never signs the user out, and used to throttle last_accessed writes.
    sessions: Mutex<HashMap<String, CachedSession>>,
    // Bumped, under the sessions lock, by every revocation of cached
    // sessions and every logout. A lookup or login that started before a
    // bump caches nothing, so a session ended while it ran never gets a live
    // entry. A denied lookup never bumps it: unknown cookies must not change
    // what other viewers can cache.
    generation: AtomicU64,
    // Wakes the open sockets of this process once a committed change ended a
    // session. They check their session every two seconds anyway.
    ended: watch::Sender<()>,
}

fn now() -> f64 {
    SystemTime::from(ta_clock::now())
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

#[derive(Clone, PartialEq, Eq)]
struct Failure(u16, &'static str, Option<String>);
impl Failure {
    const DENIED: Self = Self(401, "Unauthorized", None);
    const INVALID: Self = Self(401, "Invalid credentials", None);
    const TOKEN: Self = Self(401, "Invalid or expired token", None);
    const DB: Self = Self(503, "Database temporarily unavailable", None);
    const SETUP: Self = Self(503, "Viewer authentication is not configured", None);
    const NO_PASSWORD: Self = Self(503, "Password sign-in is not configured", None);
    const BAD: Self = Self(400, "Invalid request", None);
    const INTERNAL: Self = Self(500, "Internal server error", None);
    const NO_SHARE: Self = Self(403, "Share links need password authentication", None);
    const fn fixed(status: u16, detail: &'static str) -> Self {
        Self(status, detail, None)
    }
    fn db_cause(cause: impl Into<String>) -> Self {
        Self(503, "Database temporarily unavailable", Some(cause.into()))
    }
    fn is_db(&self) -> bool {
        self.0 == Self::DB.0 && self.1 == Self::DB.1
    }
}

impl From<sqlx::Error> for Failure {
    fn from(err: sqlx::Error) -> Self {
        Self(
            503,
            "Database temporarily unavailable",
            Some(ta_db::describe_sqlx_error(&err)),
        )
    }
}
impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        let mut resp = (
            StatusCode::from_u16(self.0).unwrap(),
            Json(json!({"detail":self.1})),
        )
            .into_response();
        if let Some(cause) = self.2 {
            resp.extensions_mut().insert(ta_db::ErrorCause(cause));
        }
        resp
    }
}

#[derive(Clone)]
struct Identity {
    username: String,
    role: &'static str,
    accounts: Option<String>,
    refs: Option<String>,
    no_download: bool,
    // The share link a token session came from.
    source: Option<i64>,
    // Its row holds only a grant of 7.x, which gives no chat.
    legacy: bool,
}

impl Identity {
    fn new(username: &str, role: &'static str) -> Self {
        Self {
            username: username.into(),
            role,
            accounts: None,
            refs: None,
            no_download: false,
            source: None,
            legacy: false,
        }
    }

    /// Say why a login sees no chat. 9.x's line, which names no one.
    fn log_legacy(&self) {
        if self.legacy {
            log::warn("Viewer identity carries an unconverted legacy grant; denying all chats");
        }
    }

    fn viewer(
        name: &str,
        (accounts, refs, legacy, no_download): (
            Option<String>,
            Option<String>,
            Option<String>,
            i32,
        ),
    ) -> Self {
        fn canonical<T: serde::de::DeserializeOwned + serde::Serialize + Ord>(s: String) -> String {
            let items = serde_json::from_str::<BTreeSet<T>>(&s).unwrap_or_default();
            serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
        }
        let mut user = Self::new(name, "viewer");
        user.no_download = no_download != 0;
        if legacy.is_some() && accounts.is_none() && refs.is_none() {
            user.accounts = Some("[]".into());
            user.refs = Some("[]".into());
            user.legacy = true;
        } else {
            user.accounts = accounts.map(canonical::<i64>);
            user.refs = refs.map(canonical::<String>);
        }
        user
    }

    fn principal(self, ids: &[i64]) -> Principal {
        Principal {
            username: self.username,
            role: self.role.into(),
            no_download: self.no_download,
            scope: ChatScope::from_columns(
                ids.iter().copied(),
                self.accounts.as_deref(),
                self.refs.as_deref(),
                false,
            ),
        }
    }
}

/// A remembered master session lives as long as a stored session would.
fn temporary_live(created: f64, lifetime: u64, at: f64) -> bool {
    at - created <= lifetime as f64
}

impl Auth {
    /// The database could not confirm a remembered master session. The
    /// lookup can outlast the session, so check its age again afterwards.
    fn offline_master(&self, key: &str, at: f64) -> Result<Identity, Failure> {
        let mut temporary = self.temporary.lock().unwrap();
        match temporary.get(key).copied() {
            Some(created) if temporary_live(created, self.cfg.lifetime, at) => {
                Ok(Identity::new(&self.cfg.master, "master"))
            }
            Some(_) => {
                temporary.remove(key);
                Err(Failure::fixed(401, "Session expired"))
            }
            None => Err(Failure::DENIED),
        }
    }

    fn remember_master(&self, key: String) {
        let mut temporary = self.temporary.lock().unwrap();
        if temporary.len() >= 10
            && let Some(oldest) = temporary
                .iter()
                .min_by(|a, b| a.1.total_cmp(b.1))
                .map(|(k, _)| k.clone())
        {
            temporary.remove(&oldest);
        }
        temporary.insert(key, now());
    }

    async fn resolve(&self, meta: &RequestInfo, touch: bool) -> Result<Identity, Failure> {
        if self.cfg.unconfigured() {
            if self.cfg.anonymous {
                return Ok(Identity::new("anonymous", "viewer"));
            }
            return Err(Failure::SETUP);
        }
        if let Some(name) = &meta.proxy {
            if self.cfg.admins.contains(name) {
                return Ok(Identity::new(name, "master"));
            }
            let user = store::proxy(&self.db, name, self.cfg.proxy_all).await?;
            user.log_legacy();
            return Ok(user);
        }
        if !self.cfg.passwords() {
            return Err(Failure::DENIED);
        }
        let key = meta.key.as_deref().ok_or(Failure::DENIED)?;
        let temporary = self.temporary.lock().unwrap().get(key).copied();
        if let Some(created) = temporary {
            let at = now();
            if !temporary_live(created, self.cfg.lifetime, at) {
                self.temporary.lock().unwrap().remove(key);
                return Err(Failure::fixed(401, "Session expired"));
            }
            if at - created < 60.0 {
                return Ok(Identity::new(&self.cfg.master, "master"));
            }
        }
        let generation = self.generation.load(Ordering::SeqCst);
        let mut result = self.lookup(key).await;
        #[cfg(test)]
        after_lookup().await;
        let mut retries = 0;
        while matches!(result, Err(ref e) if e.is_db())
            && retries < COLD_RETRIES
            && matches!(self.reader, Database::Sqlite(_))
            && matches!(self.cached_session(key, now(), Failure::DB), Err(ref e) if e.is_db())
        {
            retries += 1;
            tokio::time::sleep(Duration::from_millis(50)).await;
            result = self.lookup(key).await;
        }
        if temporary.is_some() {
            if matches!(result, Err(ref e) if e.is_db()) {
                return self.offline_master(key, now());
            }
            self.temporary.lock().unwrap().remove(key);
        }
        match result {
            Ok((user, created_at)) => {
                let at = now();
                // Once for each session, not for each of its requests.
                if !self.sessions.lock().unwrap().contains_key(key) {
                    user.log_legacy();
                }
                if self.cache_session(key, &user, created_at, at, touch, generation) {
                    let db = self.reader.clone();
                    let stored_key = ta_scope::viewer_session_id(key);
                    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                        runtime.spawn(async move {
                            store::touch_last_accessed(&db, &stored_key, at).await;
                        });
                    }
                }
                Ok(user)
            }
            Err(e) if e.is_db() => {
                let cause = e.2.clone();
                let kept = self.cached_session(key, now(), e);
                if kept.is_ok() && self.stale_warned.due() {
                    log::warn(format_args!(
                        "Session revalidation failed ({}); keeping the cached session",
                        cause.as_deref().unwrap_or("DatabaseError")
                    ));
                }
                kept
            }
            Err(err) => {
                self.deny_session(key);
                Err(err)
            }
        }
    }

    /// Read a session, giving up with `Failure::DB` after LOOKUP_DEADLINE, or
    /// on PostgreSQL after CACHED_WAIT when the cache can answer.
    async fn lookup(&self, key: &str) -> Result<(Identity, f64), Failure> {
        let cached = matches!(self.reader, Database::Postgres(_)) && self.answers_for(key);
        let wait = if cached { CACHED_WAIT } else { LOOKUP_DEADLINE };
        let read = async {
            #[cfg(test)]
            before_lookup().await;
            store::session(&self.reader, key, &self.cfg, wait).await
        };
        tokio::time::timeout(wait, read)
            .await
            .unwrap_or_else(|_| Err(Failure::db_cause("LookupTimeout")))
    }

    /// Whether the cache can answer for this session without the database: it
    /// ended here, or was confirmed within STALE_SECS and stays so for the wait.
    fn answers_for(&self, key: &str) -> bool {
        self.sessions.lock().unwrap().get(key).is_some_and(|entry| {
            entry.revoked || (0.0..STALE_SECS - 1.0).contains(&(now() - entry.verified_at))
        })
    }

    fn evict_sessions(&self, sessions: &mut HashMap<String, CachedSession>, at: f64) {
        if sessions.len() < MAX_CACHED_SESSIONS {
            return;
        }
        sessions.retain(|_, v| temporary_live(v.created_at, self.cfg.lifetime, at));
        if sessions.len() >= MAX_CACHED_SESSIONS
            && let Some(oldest) = sessions
                .iter()
                .min_by(|a, b| a.1.last_touched.total_cmp(&b.1.last_touched))
                .map(|(k, _)| k.clone())
        {
            sessions.remove(&oldest);
        }
    }

    /// Store a new session and remember it. The login also ended the
    /// user's oldest sessions: they stay refused here while the database is
    /// unreadable.
    async fn issue(
        &self,
        key: &str,
        login: store::Login<'_>,
        waits: &mut store::Waits,
    ) -> Result<Identity, Failure> {
        let generation = self.generation.load(Ordering::SeqCst);
        let (user, created_at, pruned) = store::issue(&self.db, key, login, waits).await?;
        user.log_legacy();
        let mut sessions = self.sessions.lock().unwrap();
        // A revocation that ran while the login was stored may have ended
        // this session, so only cache it when none did.
        let unrevoked = self.generation.load(Ordering::SeqCst) == generation;
        if !pruned.is_empty() {
            self.generation.fetch_add(1, Ordering::SeqCst);
            self.ended.send_replace(());
            for (cached, entry) in sessions.iter_mut() {
                if entry.user.username == user.username
                    && pruned.contains(&ta_scope::viewer_session_id(cached))
                {
                    entry.revoked = true;
                }
            }
        }
        if unrevoked {
            self.evict_sessions(&mut sessions, created_at);
            sessions.insert(
                key.to_owned(),
                CachedSession {
                    user: user.clone(),
                    created_at,
                    last_touched: created_at,
                    verified_at: created_at,
                    revoked: false,
                },
            );
        }
        Ok(user)
    }

    /// End the matching cached sessions after a committed revocation, so
    /// they stay refused while the database is unreadable.
    fn revoke_cached(
        &self,
        mut ends: impl FnMut(&str, &CachedSession) -> bool,
    ) -> Vec<(String, String)> {
        let mut sessions = self.sessions.lock().unwrap();
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.ended.send_replace(());
        let mut ended = Vec::new();
        for (key, entry) in sessions.iter_mut() {
            if !entry.revoked && ends(key, entry) {
                entry.revoked = true;
                ended.push((key.clone(), entry.user.username.clone()));
            }
        }
        ended
    }

    fn cache_session(
        &self,
        key: &str,
        user: &Identity,
        created_at: f64,
        at: f64,
        touch: bool,
        generation: u64,
    ) -> bool {
        let mut sessions = self.sessions.lock().unwrap();
        // A revocation ran after this lookup's read. The read may predate
        // it, so it confirms nothing now.
        if self.generation.load(Ordering::SeqCst) != generation {
            return false;
        }
        if let Some(entry) = sessions.get_mut(key) {
            if entry.revoked {
                return false;
            }
            entry.user = user.clone();
            entry.created_at = created_at;
            entry.verified_at = at;
            if touch && at - entry.last_touched >= TOUCH_INTERVAL_SECS {
                entry.last_touched = at;
                return true;
            }
            return false;
        }
        self.evict_sessions(&mut sessions, at);
        sessions.insert(
            key.to_owned(),
            CachedSession {
                user: user.clone(),
                created_at,
                last_touched: if touch { at } else { 0.0 },
                verified_at: at,
                revoked: false,
            },
        );
        touch
    }

    /// Answer for a session while the database is unreadable. `Failure::DB`
    /// means the cache cannot answer: the session is unknown, or its last
    /// confirmation is more than STALE_SECS old (or in the future, after a
    /// clock step).
    fn cached_session(&self, key: &str, at: f64, fallback: Failure) -> Result<Identity, Failure> {
        let mut sessions = self.sessions.lock().unwrap();
        match sessions.get(key) {
            Some(entry) if entry.revoked => Err(Failure::DENIED),
            Some(entry) if !temporary_live(entry.created_at, self.cfg.lifetime, at) => {
                sessions.remove(key);
                Err(Failure::fixed(401, "Session expired"))
            }
            Some(entry) if (0.0..=STALE_SECS).contains(&(at - entry.verified_at)) => {
                Ok(entry.user.clone())
            }
            _ => Err(fallback),
        }
    }

    /// The database denied this session. Refuse a cached entry for it also
    /// while the database is unreadable. An uncached key gets no entry, so
    /// unknown cookies never take cache room from verified sessions.
    fn deny_session(&self, key: &str) {
        if let Some(entry) = self.sessions.lock().unwrap().get_mut(key) {
            entry.revoked = true;
        }
    }

    /// Refuse a session this process saw end, also while the database is
    /// unreadable. A lookup that started earlier caches nothing, so it cannot
    /// bring the session back once this entry is evicted.
    fn forget_session(&self, key: &str) {
        let mut sessions = self.sessions.lock().unwrap();
        self.generation.fetch_add(1, Ordering::SeqCst);
        let at = now();
        if !sessions.contains_key(key) {
            self.evict_sessions(&mut sessions, at);
        }
        sessions.insert(
            key.to_owned(),
            CachedSession {
                user: Identity::new("", "viewer"),
                created_at: at,
                last_touched: at,
                verified_at: at,
                revoked: true,
            },
        );
    }
}

impl LiveSessions for Auth {
    fn matching(&self, target: Revocation<'_>) -> Vec<(String, String)> {
        self.sessions
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, entry)| !entry.revoked && ends(target, key, entry))
            .map(|(key, entry)| (key.clone(), entry.user.username.clone()))
            .collect()
    }

    // This cache holds no sockets. It wakes them, and they read the change.
    fn revoke(&self, target: Revocation<'_>) -> Vec<(String, String)> {
        self.revoke_cached(|key, entry| ends(target, key, entry))
    }
}

fn ends(target: Revocation<'_>, key: &str, entry: &CachedSession) -> bool {
    match target {
        Revocation::Username(name) => entry.user.username == name,
        Revocation::SourceToken(id) => entry.user.source == Some(id),
        Revocation::All { keep } => keep != Some((key, entry.user.username.as_str())),
    }
}

#[cfg(test)]
tokio::task_local! {
    /// Runs once inside the next session lookup of the task that set it,
    /// after its first database read.
    static AFTER_LOOKUP: std::cell::RefCell<Option<store::AfterReadHook>>;
    /// Runs once inside the next session lookup of the task that set it,
    /// before its database read and within LOOKUP_DEADLINE.
    static BEFORE_LOOKUP: std::cell::RefCell<Option<store::AfterReadHook>>;
}

#[cfg(test)]
async fn before_lookup() {
    let hook = BEFORE_LOOKUP
        .try_with(|hook| hook.borrow_mut().take())
        .ok()
        .flatten();
    if let Some(hook) = hook {
        hook().await;
    }
}

#[cfg(test)]
async fn after_lookup() {
    let hook = AFTER_LOOKUP
        .try_with(|hook| hook.borrow_mut().take())
        .ok()
        .flatten();
    if let Some(hook) = hook {
        hook().await;
    }
}

async fn enforce(
    State(auth): State<Access>,
    mut request: Request,
    next: Next,
) -> Result<Response, Failure> {
    let meta = RequestInfo::read(&request, &auth.cfg);
    if matches!(
        request.uri().path(),
        "/api/notifications/settings" | "/api/push/config"
    ) {
        return Ok(next.run(request).await);
    }
    let user = match auth.resolve(&meta, true).await {
        Err(e) if e.is_db() => return Err(e),
        Err(_) if request.uri().path() == "/ws/updates" => {
            return Ok(StatusCode::FORBIDDEN.into_response());
        }
        other => other?,
    };
    if request.uri().path().starts_with("/api/admin/")
        && (user.role != "master" || meta.viewer_only)
    {
        return Err(Failure::fixed(403, "Admin access required"));
    }
    // A cold cache must not turn a database outage into a 503 for sessions
    // that still resolve, such as a temporary master.
    let display = ta_scope::display_filter(&auth.cfg.display, || {
        ta_db::normalize_display_chat_ids(&auth.db, &auth.cfg.display)
    })
    .await;
    if meta.proxy.is_none()
        && !auth.cfg.unconfigured()
        && let Some(key) = meta.key.as_deref()
    {
        let digest = ring::digest::digest(&ring::digest::SHA256, key.as_bytes());
        request.extensions_mut().insert(ta_scope::VerifiedSession {
            username: user.username.clone(),
            id: hex::encode(digest.as_ref()),
        });
    }
    if request.uri().path() == "/ws/updates" {
        request.extensions_mut().insert(auth.ended.subscribe());
    }
    request.extensions_mut().insert(user.principal(&display));
    Ok(next.run(request).await)
}

/// Add public authentication endpoints and enforce authentication on every
/// supplied route. The operator display filter applies to all principals.
pub fn router(db: Database, protected: Router) -> Router {
    build(db, protected, Config::load().unwrap_or_default())
}

/// Build the access router from an explicit environment lookup instead of the
/// process environment. Only compiled for tests.
#[cfg(any(test, feature = "test-router"))]
pub fn router_from_vars(db: Database, protected: Router, get: impl Fn(&str) -> String) -> Router {
    build(db, protected, Config::from_vars(get).unwrap_or_default())
}

fn build(db: Database, protected: Router, cfg: Config) -> Router {
    if !cfg.auth_configured() {
        log::error(
            "Viewer authentication is not configured. Set VIEWER_USERNAME/VIEWER_PASSWORD, AUTH_PROXY_HEADER, or ALLOW_ANONYMOUS_VIEWER=true",
        );
    } else if cfg.unconfigured() {
        log::warn("Viewer authentication is DISABLED by explicit ALLOW_ANONYMOUS_VIEWER=true");
    } else if cfg.passwords() {
        log::info(format_args!(
            "Viewer authentication is ENABLED (Master: {}, Session: {} days)",
            cfg.master,
            cfg.lifetime / 86400
        ));
    } else {
        log::info(format_args!(
            "Trusted proxy authentication is ENABLED (Header: {})",
            cfg.proxy_label
        ));
    }
    if let Some(oidc) = &cfg.oidc {
        log::info(format!(
            "OpenID Connect single sign-on is ENABLED (Issuer: {})",
            oidc.issuer_for_log()
        ));
    }
    let auth = Arc::new(Auth {
        reader: store::reader(&db),
        probe: Default::default(),
        db,
        cfg,
        attempts: Mutex::default(),
        temporary: Mutex::default(),
        sessions: Mutex::default(),
        generation: AtomicU64::new(0),
        ended: watch::Sender::new(()),
        hashing: Arc::new(Semaphore::new(4)),
        stale_warned: Default::default(),
    });
    let weak = Arc::downgrade(&auth);
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(900)).await;
                let Some(auth) = weak.upgrade() else { break };
                auth.attempts
                    .lock()
                    .unwrap()
                    .retain(|_, v| v.last().is_some_and(|t| t.elapsed().as_secs() < 300));
                if auth.cfg.lifetime > 0 {
                    let cutoff = now() - auth.cfg.lifetime as f64;
                    auth.temporary.lock().unwrap().retain(|_, v| *v >= cutoff);
                    let expired = {
                        let mut sessions = auth.sessions.lock().unwrap();
                        let before = sessions.len();
                        sessions.retain(|_, v| v.created_at >= cutoff);
                        before - sessions.len()
                    };
                    if expired > 0 {
                        log::info(format_args!(
                            "Cleaned up {expired} expired sessions from cache"
                        ));
                    }
                    store::sweep(&auth.db, cutoff).await;
                }
            }
        });
    }
    // The admin routes end this cache's sessions with their committed
    // revocations through this hook.
    let live: Arc<dyn LiveSessions> = auth.clone();
    let protected = protected
        .merge(
            Router::new()
                .route(routes::END, post(routes::end_all))
                .with_state(auth.clone()),
        )
        .layer(Extension(live))
        .layer(middleware::from_fn_with_state(auth.clone(), enforce));
    Router::new()
        .route("/api/auth/check", get(routes::check))
        .route("/api/login", post(routes::login))
        .route("/api/oidc/login", get(oidc::login))
        .route(oidc::CALLBACK, get(oidc::callback))
        .route("/auth/token", post(routes::share))
        .route("/api/logout", post(routes::logout))
        .with_state(auth)
        .merge(protected)
}
