//! Viewer authentication for the archive. Serve with
//! `into_make_service_with_connect_info::<SocketAddr>()` for direct peer IPs.
//! Pass only protected routes to [router]. Merge public assets and health
//! routes into the returned router separately.
mod config;
mod oidc;
mod routes;
mod store;
#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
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
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
pub use store::{end_session, protect_sessions, revoke_share, revoke_viewer};
use ta_db::Database;
use ta_scope::{ChatScope, Principal};
use tokio::sync::Semaphore;

type Access = Arc<Auth>;

const TOUCH_INTERVAL_SECS: f64 = 60.0;
const MAX_CACHED_SESSIONS: usize = 1024;
/// How many times, 50 ms apart, an uncached session is read again while SQLite is
/// locked, so a short write does not answer 503.
const COLD_RETRIES: u32 = 5;

#[derive(Clone)]
struct CachedSession {
    user: Identity,
    created_at: f64,
    last_touched: f64,
    // Ended by this process. Stays refused while the database is unreadable.
    revoked: bool,
}

struct Auth {
    db: Database,
    // Session lookups only. See store::reader.
    reader: Database,
    cfg: Config,
    attempts: Mutex<HashMap<String, Vec<Instant>>>,
    hashing: Arc<Semaphore>,
    // A configured master can still sign in when the database is offline.
    // Unpersisted credentials are never written back after recovery.
    temporary: Mutex<HashMap<String, f64>>,
    // Recently validated persisted sessions, kept so a transient database
    // error never signs the user out, and used to throttle last_accessed writes.
    sessions: Mutex<HashMap<String, CachedSession>>,
}

fn now() -> f64 {
    SystemTime::from(ta_clock::now())
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Failure(u16, &'static str);
impl Failure {
    const DENIED: Self = Self(401, "Unauthorized");
    const INVALID: Self = Self(401, "Invalid credentials");
    const TOKEN: Self = Self(401, "Invalid or expired token");
    const DB: Self = Self(503, "Database temporarily unavailable");
    const SETUP: Self = Self(503, "Viewer authentication is not configured");
    const BAD: Self = Self(400, "Invalid request");
    const INTERNAL: Self = Self(500, "Internal server error");
    const NO_SHARE: Self = Self(403, "Share links need password authentication");
}

impl From<sqlx::Error> for Failure {
    fn from(_: sqlx::Error) -> Self {
        Self::DB
    }
}
impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (
            StatusCode::from_u16(self.0).unwrap(),
            Json(json!({"detail":self.1})),
        )
            .into_response()
    }
}

#[derive(Clone)]
struct Identity {
    username: String,
    role: &'static str,
    accounts: Option<String>,
    refs: Option<String>,
    no_download: bool,
}

impl Identity {
    fn new(username: &str, role: &'static str) -> Self {
        Self {
            username: username.into(),
            role,
            accounts: None,
            refs: None,
            no_download: false,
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
                Err(Failure(401, "Session expired"))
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
            return store::proxy(&self.db, name, self.cfg.proxy_all).await;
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
                return Err(Failure(401, "Session expired"));
            }
            if at - created < 60.0 {
                return Ok(Identity::new(&self.cfg.master, "master"));
            }
        }
        let mut result = store::session(&self.reader, key, &self.cfg).await;
        let mut retries = 0;
        while matches!(result, Err(Failure::DB))
            && retries < COLD_RETRIES
            && matches!(self.reader, Database::Sqlite(_))
            && !self.sessions.lock().unwrap().contains_key(key)
        {
            retries += 1;
            tokio::time::sleep(Duration::from_millis(50)).await;
            result = store::session(&self.reader, key, &self.cfg).await;
        }
        if temporary.is_some() {
            if matches!(result, Err(Failure::DB)) {
                return self.offline_master(key, now());
            }
            self.temporary.lock().unwrap().remove(key);
        }
        match result {
            Ok((user, created_at)) => {
                let at = now();
                if self.cache_session(key, &user, created_at, at, touch) {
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
            Err(Failure::DB) => self.cached_session(key, now()),
            Err(err) => {
                self.forget_session(key);
                Err(err)
            }
        }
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

    fn remember_session(&self, key: &str, user: &Identity, created_at: f64) {
        let mut sessions = self.sessions.lock().unwrap();
        self.evict_sessions(&mut sessions, created_at);
        sessions.insert(
            key.to_owned(),
            CachedSession {
                user: user.clone(),
                created_at,
                last_touched: created_at,
                revoked: false,
            },
        );
    }

    fn cache_session(
        &self,
        key: &str,
        user: &Identity,
        created_at: f64,
        at: f64,
        touch: bool,
    ) -> bool {
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(entry) = sessions.get_mut(key) {
            if entry.revoked {
                return false;
            }
            entry.user = user.clone();
            entry.created_at = created_at;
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
                revoked: false,
            },
        );
        touch
    }

    fn cached_session(&self, key: &str, at: f64) -> Result<Identity, Failure> {
        let mut sessions = self.sessions.lock().unwrap();
        match sessions.get(key) {
            Some(entry) if entry.revoked => Err(Failure::DENIED),
            Some(entry) if temporary_live(entry.created_at, self.cfg.lifetime, at) => {
                Ok(entry.user.clone())
            }
            Some(_) => {
                sessions.remove(key);
                Err(Failure(401, "Session expired"))
            }
            None => Err(Failure::DB),
        }
    }

    /// Refuse a session this process saw end, also while the database is
    /// unreadable.
    fn forget_session(&self, key: &str) {
        let mut sessions = self.sessions.lock().unwrap();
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
                revoked: true,
            },
        );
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
        Err(Failure::DB) => return Err(Failure::DB),
        Err(_) if request.uri().path() == "/ws/updates" => {
            return Ok(StatusCode::FORBIDDEN.into_response());
        }
        other => other?,
    };
    if request.uri().path().starts_with("/api/admin/")
        && (user.role != "master" || meta.viewer_only)
    {
        return Err(Failure(403, "Admin access required"));
    }
    // A cold cache must not turn a database outage into a 503 for sessions
    // that still resolve, such as a temporary master.
    let display = ta_scope::display_filter(&auth.cfg.display, || {
        store::normalize(&auth.db, &auth.cfg.display)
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
    request.extensions_mut().insert(user.principal(&display));
    Ok(next.run(request).await)
}

/// Add public authentication endpoints and enforce authentication on every
/// supplied route. The operator display filter applies to all principals.
pub fn router(db: Database, protected: Router) -> Router {
    build(db, protected, Config::load().unwrap_or_default())
}

fn build(db: Database, protected: Router, cfg: Config) -> Router {
    let auth = Arc::new(Auth {
        reader: store::reader(&db),
        db,
        cfg,
        attempts: Mutex::default(),
        temporary: Mutex::default(),
        sessions: Mutex::default(),
        hashing: Arc::new(Semaphore::new(4)),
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
                    auth.sessions
                        .lock()
                        .unwrap()
                        .retain(|_, v| v.created_at >= cutoff);
                    store::sweep(&auth.db, cutoff).await;
                }
            }
        });
    }
    let protected = protected
        .merge(
            Router::new()
                .route(routes::END, post(routes::end_all))
                .with_state(auth.clone()),
        )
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
