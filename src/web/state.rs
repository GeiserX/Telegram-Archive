//! Shared viewer state: sessions, entitlements, chat scoping, websocket bus.

use axum::http::HeaderMap;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock, broadcast};

use crate::config::Config;
use crate::db::{Bind, Database};

pub const AUTH_COOKIE: &str = "viewer_auth";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionData {
    pub username: String,
    pub role: String,
    #[serde(default)]
    pub allowed_accounts: Option<HashSet<i64>>,
    #[serde(default)]
    pub allowed_chat_refs: Option<HashSet<String>>,
    #[serde(default)]
    pub no_download: bool,
    #[serde(default)]
    pub source_token_id: Option<i64>,
    pub created_at: f64,
    pub last_accessed: f64,
    #[serde(skip)]
    pub validated_at: f64,
}

#[derive(Debug, Clone)]
pub struct UserContext {
    pub username: String,
    pub role: String,
    pub allowed_accounts: Option<HashSet<i64>>,
    pub allowed_chat_refs: Option<HashSet<String>>,
    pub no_download: bool,
}

impl UserContext {
    pub fn master(username: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            role: "master".into(),
            allowed_accounts: None,
            allowed_chat_refs: None,
            no_download: false,
        }
    }
    pub fn anonymous() -> Self {
        Self {
            username: "anonymous".into(),
            role: "viewer".into(),
            allowed_accounts: None,
            allowed_chat_refs: None,
            no_download: false,
        }
    }
    pub fn is_master(&self) -> bool {
        self.role == "master"
    }
    pub fn scope(&self, cfg: &Config) -> ChatScope {
        ChatScope {
            ids: if cfg.display_chat_ids.is_empty() {
                None
            } else {
                Some(cfg.display_chat_ids.iter().copied().collect())
            },
            accounts: self.allowed_accounts.clone(),
            refs: self.allowed_chat_refs.clone(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChatScope {
    pub ids: Option<HashSet<i64>>,
    pub accounts: Option<HashSet<i64>>,
    pub refs: Option<HashSet<String>>,
}

impl ChatScope {
    pub fn allows(&self, chat: &Value) -> bool {
        let id = chat.get("id").and_then(Value::as_i64).unwrap_or(0);
        let account = chat.get("account_id").and_then(Value::as_i64).unwrap_or(1);
        let reference = chat.get("ref").and_then(Value::as_str).unwrap_or("");
        if let Some(ids) = &self.ids {
            if !ids.contains(&id) {
                return false;
            }
        }
        if let Some(accounts) = &self.accounts {
            if !accounts.contains(&account) {
                return false;
            }
        }
        if let Some(refs) = &self.refs {
            if !refs.contains(reference) {
                return false;
            }
        }
        true
    }

    pub fn sql_predicates(&self, alias: &str) -> (String, Vec<Bind>) {
        let mut clauses = Vec::new();
        let mut binds = Vec::new();
        if let Some(ids) = &self.ids {
            if ids.is_empty() {
                clauses.push("1 = 0".to_string());
            } else {
                let placeholders = vec!["?"; ids.len()].join(",");
                clauses.push(format!("{alias}.id IN ({placeholders})"));
                binds.extend(ids.iter().copied().map(Bind::I64));
            }
        }
        if let Some(accounts) = &self.accounts {
            if accounts.is_empty() {
                clauses.push("1 = 0".to_string());
            } else {
                let placeholders = vec!["?"; accounts.len()].join(",");
                clauses.push(format!("{alias}.account_id IN ({placeholders})"));
                binds.extend(accounts.iter().copied().map(Bind::I64));
            }
        }
        if let Some(refs) = &self.refs {
            if refs.is_empty() {
                clauses.push("1 = 0".to_string());
            } else {
                let placeholders = vec!["?"; refs.len()].join(",");
                clauses.push(format!("{alias}.ref IN ({placeholders})"));
                binds.extend(refs.iter().cloned().map(Bind::Text));
            }
        }
        if clauses.is_empty() {
            (String::new(), binds)
        } else {
            (format!(" AND {}", clauses.join(" AND ")), binds)
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChatContext {
    pub account_id: i64,
    pub chat_id: i64,
    pub reference: String,
    pub kind: Option<String>,
}

#[derive(Debug, Clone)]
pub enum WsEvent {
    Json(Value),
    CloseSession(String),
    CloseUser(String),
    CloseToken(i64),
}

#[derive(Clone)]
pub struct PushManager {
    pub enabled: bool,
    pub public_key: Option<String>,
    pub private_key: Option<String>,
    pub contact: String,
}

/// Exact distinct-media bytes for the restricted viewer pair sets, keyed by
/// the `stats_calculated_at` snapshot they were computed for.
///
/// `/api/stats` already derives chats/messages/media counts from that hourly
/// snapshot. This memo lets the media byte total use the same snapshot without
/// rescanning every downloaded media row on each request. A new
/// `stats_calculated_at` (manual refresh or the scheduler) clears the memo;
/// a pair set that does not match any stored entry falls back to one live
/// exact aggregation and is then memoised.
#[derive(Default)]
pub struct StatsMediaCache {
    snapshot: Option<String>,
    entries: Vec<(Vec<(i64, i64)>, i64)>,
}

impl StatsMediaCache {
    pub fn get(&self, snapshot: &str, pairs: &[(i64, i64)]) -> Option<i64> {
        if self.snapshot.as_deref() != Some(snapshot) {
            return None;
        }
        self.entries
            .iter()
            .find(|(entry, _)| entry.as_slice() == pairs)
            .map(|(_, value)| *value)
    }

    pub fn put(&mut self, snapshot: &str, pairs: Vec<(i64, i64)>, value: i64) {
        if self.snapshot.as_deref() != Some(snapshot) {
            self.snapshot = Some(snapshot.to_string());
            self.entries.clear();
        }
        if let Some((_, stored)) = self
            .entries
            .iter_mut()
            .find(|(entry, _)| entry.as_slice() == pairs.as_slice())
        {
            *stored = value;
            return;
        }
        if self.entries.len() >= 64 {
            self.entries.remove(0);
        }
        self.entries.push((pairs, value));
    }
}

#[derive(Clone)]
pub struct AppState {
    pub cfg: Arc<Config>,
    /// Fully rendered index page (theme/background/open flags are config, not
    /// request state). Serving a cheap `Bytes` clone removes a 1.5 MB disk
    /// read and three full-string replacements from every page request.
    pub index_html: Option<bytes::Bytes>,
    /// The same page pre-compressed once at startup (1.51 MB -> 0.31 MB).
    pub index_html_gzip: Option<bytes::Bytes>,
    pub db: Database,
    pub sessions: Arc<RwLock<HashMap<String, SessionData>>>,
    pub login_attempts: Arc<Mutex<HashMap<String, Vec<f64>>>>,
    pub transcript_asks: Arc<Mutex<HashMap<String, Vec<f64>>>>,
    /// Per-client timestamps of `POST .../download`. Kept in memory like the
    /// login and transcript windows; a restart starts a fresh allowance.
    pub media_request_attempts: Arc<Mutex<HashMap<String, Vec<f64>>>>,
    pub ws: broadcast::Sender<WsEvent>,
    /// Signalled when `run_server` is shutting down so background workers
    /// (the PostgreSQL LISTEN consumer) can close their connection cleanly.
    pub shutdown: tokio::sync::watch::Sender<bool>,
    pub http: reqwest::Client,
    pub push: PushManager,
    pub started_at: f64,
    pub changes_cursor_key: Arc<RwLock<Option<[u8; 32]>>>,
    /// Restricted `/api/stats` media bytes, memoised per stats snapshot.
    pub stats_media_cache: Arc<Mutex<StatsMediaCache>>,
}

impl AppState {
    pub fn new(cfg: Config, db: Database) -> Self {
        let (ws, _) = broadcast::channel(1024);
        let (shutdown, _) = tokio::sync::watch::channel(false);
        let push_mode = cfg.push_notifications.as_str();
        let enabled = push_mode == "full"
            && !cfg.vapid_public_key.is_empty()
            && !cfg.vapid_private_key.is_empty();
        let index_html = crate::web::public::render_index_html(&cfg);
        let index_html_gzip = index_html
            .as_ref()
            .and_then(|html| crate::web::public::gzip_index_html(html));
        Self {
            cfg: Arc::new(cfg),
            index_html,
            index_html_gzip,
            db,
            sessions: Arc::new(RwLock::new(HashMap::new())),
            login_attempts: Arc::new(Mutex::new(HashMap::new())),
            transcript_asks: Arc::new(Mutex::new(HashMap::new())),
            media_request_attempts: Arc::new(Mutex::new(HashMap::new())),
            ws,
            shutdown,
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()
                .unwrap_or_default(),
            push: PushManager {
                enabled,
                public_key: std::env::var("VAPID_PUBLIC_KEY")
                    .ok()
                    .filter(|v| !v.is_empty()),
                private_key: std::env::var("VAPID_PRIVATE_KEY")
                    .ok()
                    .filter(|v| !v.is_empty()),
                contact: cfg_vapid_contact(),
            },
            started_at: Utc::now().timestamp_micros() as f64 / 1_000_000.0,
            changes_cursor_key: Arc::new(RwLock::new(None)),
            stats_media_cache: Arc::new(Mutex::new(StatsMediaCache::default())),
        }
    }

    /// Python's `changes_cursor_key`: AES-256 key in the metadata table,
    /// minted once and shared by every viewer on this archive.
    pub async fn changes_cursor_key(&self) -> anyhow::Result<[u8; 32]> {
        if let Some(key) = *self.changes_cursor_key.read().await {
            return Ok(key);
        }
        let stored = self
            .db
            .fetch_one(
                "SELECT value FROM metadata WHERE key = 'changes_cursor_key'",
                &[],
            )
            .await?;
        let key = match stored.and_then(|row| {
            row.get("value")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        }) {
            Some(text) => {
                let bytes = {
                    use base64::Engine;
                    base64::engine::general_purpose::URL_SAFE.decode(text.as_bytes())?
                };
                if bytes.len() != 32 {
                    anyhow::bail!("changes_cursor_key is not 32 bytes");
                }
                let mut key = [0u8; 32];
                key.copy_from_slice(&bytes);
                key
            }
            None => {
                use base64::Engine;
                let key: [u8; 32] = rand::random();
                let encoded = base64::engine::general_purpose::URL_SAFE.encode(key);
                self.db
                    .execute(
                        "INSERT INTO metadata (key, value) VALUES ('changes_cursor_key', ?) ON CONFLICT (key) DO NOTHING",
                        &[Bind::text(encoded)],
                    )
                    .await?;
                let row = self
                    .db
                    .fetch_one(
                        "SELECT value FROM metadata WHERE key = 'changes_cursor_key'",
                        &[],
                    )
                    .await?;
                let text = row
                    .and_then(|row| {
                        row.get("value")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                    })
                    .ok_or_else(|| anyhow::anyhow!("changes_cursor_key could not be created"))?;
                let bytes = base64::engine::general_purpose::URL_SAFE.decode(text.as_bytes())?;
                if bytes.len() != 32 {
                    anyhow::bail!("changes_cursor_key is not 32 bytes");
                }
                let mut key = [0u8; 32];
                key.copy_from_slice(&bytes);
                key
            }
        };
        *self.changes_cursor_key.write().await = Some(key);
        Ok(key)
    }

    pub fn broadcast_json(&self, value: Value) {
        let _ = self.ws.send(WsEvent::Json(value));
    }

    pub fn auth_enabled(&self) -> bool {
        self.cfg.auth_enabled()
    }

    pub fn anonymous_allowed(&self) -> bool {
        crate::util::env_bool("ALLOW_ANONYMOUS_VIEWER", false)
    }

    pub fn proxy_header(&self) -> Option<String> {
        std::env::var("AUTH_PROXY_HEADER")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }

    pub async fn create_session(
        &self,
        username: &str,
        role: &str,
        allowed_accounts: Option<HashSet<i64>>,
        allowed_chat_refs: Option<HashSet<String>>,
        no_download: bool,
        source_token_id: Option<i64>,
    ) -> crate::error::Result<String> {
        let now = Utc::now().timestamp_micros() as f64 / 1_000_000.0;
        let token = crate::util::new_token();

        // Evict the oldest session beyond the per-user cap.
        let stale = {
            let mut stale: Vec<String> = Vec::new();
            let mut sessions = self.sessions.write().await;
            let mut user_sessions: Vec<(String, f64)> = sessions
                .iter()
                .filter(|(_, s)| s.username == username)
                .map(|(k, s)| (k.clone(), s.created_at))
                .collect();
            while user_sessions.len() >= 10 {
                user_sessions
                    .sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
                let (oldest, _) = user_sessions.remove(0);
                sessions.remove(&oldest);
                stale_push(&self.ws, WsEvent::CloseSession(oldest.clone()));
                stale.push(oldest);
            }
            sessions.insert(
                token.clone(),
                SessionData {
                    username: username.to_string(),
                    role: role.to_string(),
                    allowed_accounts: allowed_accounts.clone(),
                    allowed_chat_refs: allowed_chat_refs.clone(),
                    no_download,
                    source_token_id,
                    created_at: now,
                    last_accessed: now,
                    validated_at: now,
                },
            );
            stale
        };

        if !stale.is_empty() {
            for token in &stale {
                let _ = self
                    .db
                    .execute(
                        "DELETE FROM viewer_sessions WHERE token = ?",
                        &[Bind::text(token)],
                    )
                    .await;
            }
        }

        let accounts_json = allowed_accounts.as_ref().map(|set| {
            let mut ids: Vec<i64> = set.iter().copied().collect();
            ids.sort_unstable();
            serde_json::to_string(&ids).unwrap_or_else(|_| "[]".into())
        });
        let refs_json = allowed_chat_refs.as_ref().map(|set| {
            let mut refs: Vec<&String> = set.iter().collect();
            refs.sort();
            serde_json::to_string(&refs).unwrap_or_else(|_| "[]".into())
        });
        let restricted = accounts_json.is_some() || refs_json.is_some();
        let legacy = if restricted { Some("[]") } else { None };

        // A failed write keeps the in-memory login until the next revalidation.
        let _ = self
            .db
            .execute(
                "INSERT INTO viewer_sessions (token, username, role, allowed_chat_ids, allowed_accounts, allowed_chat_refs, no_download, source_token_id, created_at, last_accessed)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                &[
                    Bind::text(&token),
                    Bind::text(username),
                    Bind::text(role),
                    Bind::opt_text(legacy),
                    Bind::opt_text(accounts_json),
                    Bind::opt_text(refs_json),
                    Bind::I64(if no_download { 1 } else { 0 }),
                    Bind::opt_i64(source_token_id),
                    Bind::F64(now),
                    Bind::F64(now),
                ],
            )
            .await;

        Ok(token)
    }

    /// Resolve a cookie, revalidating the database row at most once a minute.
    pub async fn resolve_session(&self, token: &str) -> Option<SessionData> {
        let now = Utc::now().timestamp_micros() as f64 / 1_000_000.0;
        let cached = self.sessions.read().await.get(token).cloned();
        if let Some(session) = cached {
            if now - session.validated_at < 60.0 {
                return Some(session);
            }
            match self
                .db
                .fetch_one(
                    "SELECT * FROM viewer_sessions WHERE token = ?",
                    &[Bind::text(token)],
                )
                .await
            {
                Ok(Some(row)) => {
                    let mut refreshed = session_from_db(&row);
                    refreshed.validated_at = now;
                    self.sessions
                        .write()
                        .await
                        .insert(token.to_string(), refreshed.clone());
                    return Some(refreshed);
                }
                Ok(None) => {
                    self.sessions.write().await.remove(token);
                    return None;
                }
                Err(_) => {
                    // Database unavailable: serve the cached session for a short grace window.
                    let mut retry = session;
                    retry.validated_at = now - 50.0;
                    return Some(retry);
                }
            }
        }

        let row = self
            .db
            .fetch_one(
                "SELECT * FROM viewer_sessions WHERE token = ?",
                &[Bind::text(token)],
            )
            .await
            .ok()
            .flatten()?;
        let mut session = session_from_db(&row);
        if now - session.created_at > self.cfg.auth_session_days as f64 * 86400.0 {
            let _ = self
                .db
                .execute(
                    "DELETE FROM viewer_sessions WHERE token = ?",
                    &[Bind::text(token)],
                )
                .await;
            return None;
        }
        session.validated_at = now;
        self.sessions
            .write()
            .await
            .insert(token.to_string(), session.clone());
        Some(session)
    }

    pub async fn delete_session(&self, token: &str) {
        self.sessions.write().await.remove(token);
        let _ = self
            .db
            .execute(
                "DELETE FROM viewer_sessions WHERE token = ?",
                &[Bind::text(token)],
            )
            .await;
        let _ = self.ws.send(WsEvent::CloseSession(token.to_string()));
    }

    pub async fn delete_user_sessions(&self, username: &str) {
        let tokens = {
            let mut sessions = self.sessions.write().await;
            let tokens: Vec<String> = sessions
                .iter()
                .filter(|(_, s)| s.username == username)
                .map(|(k, _)| k.clone())
                .collect();
            for token in &tokens {
                sessions.remove(token);
            }
            tokens
        };
        let _ = self
            .db
            .execute(
                "DELETE FROM viewer_sessions WHERE username = ?",
                &[Bind::text(username)],
            )
            .await;
        for token in tokens {
            let _ = self.ws.send(WsEvent::CloseSession(token));
        }
        let _ = self.ws.send(WsEvent::CloseUser(username.to_string()));
        let _ = self
            .db
            .execute(
                "DELETE FROM push_subscriptions WHERE username = ?",
                &[Bind::text(username)],
            )
            .await;
    }

    pub async fn delete_token_sessions(&self, token_id: i64) {
        let (tokens, users) = {
            let mut sessions = self.sessions.write().await;
            let affected: Vec<(String, SessionData)> = sessions
                .iter()
                .filter(|(_, s)| s.source_token_id == Some(token_id))
                .map(|(k, s)| (k.clone(), s.clone()))
                .collect();
            for (token, _) in &affected {
                sessions.remove(token);
            }
            (
                affected.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(),
                affected
                    .iter()
                    .map(|(_, s)| s.username.clone())
                    .collect::<Vec<_>>(),
            )
        };
        let _ = self
            .db
            .execute(
                "DELETE FROM viewer_sessions WHERE source_token_id = ?",
                &[Bind::I64(token_id)],
            )
            .await;
        for token in tokens {
            let _ = self.ws.send(WsEvent::CloseSession(token));
        }
        let _ = self.ws.send(WsEvent::CloseToken(token_id));
        for username in users {
            let _ = self
                .db
                .execute(
                    "DELETE FROM push_subscriptions WHERE username = ?",
                    &[Bind::text(username)],
                )
                .await;
        }
    }

    pub async fn audit(
        &self,
        username: &str,
        role: &str,
        action: &str,
        endpoint: &str,
        ip: Option<&str>,
        user_agent: Option<&str>,
    ) {
        let _ = self
            .db
            .execute(
                "INSERT INTO viewer_audit_log (username, role, action, endpoint, ip_address, user_agent, created_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                &[
                    Bind::text(username),
                    Bind::text(role),
                    Bind::text(action),
                    Bind::text(endpoint),
                    Bind::opt_text(ip.map(ToString::to_string)),
                    Bind::opt_text(user_agent.map(|s| crate::util::truncate_chars(s, 500))),
                    Bind::Date(crate::util::now_naive()),
                ],
            )
            .await;
    }

    /// Count a login attempt and return false when over the 15/5min window.
    pub async fn check_rate_limit(&self, ip: &str) -> bool {
        let now = Utc::now().timestamp_micros() as f64 / 1_000_000.0;
        let mut attempts = self.login_attempts.lock().await;
        let entry = attempts.entry(ip.to_string()).or_default();
        entry.retain(|t| now - *t < 300.0);
        entry.len() < 15
    }

    pub async fn record_login_attempt(&self, ip: &str) {
        let now = Utc::now().timestamp_micros() as f64 / 1_000_000.0;
        self.login_attempts
            .lock()
            .await
            .entry(ip.to_string())
            .or_default()
            .push(now);
    }

    pub async fn require_chat(
        &self,
        reference: &str,
        user: &UserContext,
    ) -> crate::error::Result<ChatContext> {
        self.resolve_chat(reference, user)
            .await
            .ok_or(crate::error::Error::NotFound)
    }

    pub async fn resolve_chat(&self, reference: &str, user: &UserContext) -> Option<ChatContext> {
        let row = self
            .db
            .fetch_one(
                "SELECT * FROM chats WHERE ref = ? LIMIT 1",
                &[Bind::text(reference)],
            )
            .await
            .ok()
            .flatten()?;
        if !user.scope(&self.cfg).allows(&row) {
            return None;
        }
        Some(ChatContext {
            account_id: row.get("account_id").and_then(Value::as_i64).unwrap_or(1),
            chat_id: row.get("id").and_then(Value::as_i64).unwrap_or(0),
            reference: reference.to_string(),
            kind: row
                .get("type")
                .and_then(Value::as_str)
                .map(ToString::to_string),
        })
    }
}

fn cfg_vapid_contact() -> String {
    std::env::var("VAPID_CONTACT").unwrap_or_else(|_| "mailto:admin@example.com".into())
}

fn stale_push(ws: &broadcast::Sender<WsEvent>, event: WsEvent) {
    let _ = ws.send(event);
}

pub(crate) fn parse_entitlement<T: std::str::FromStr + std::cmp::Ord + std::hash::Hash>(
    value: Option<&Value>,
) -> Option<HashSet<T>> {
    let text = value.and_then(Value::as_str)?;
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(text) else {
        return Some(HashSet::new());
    };
    let parsed: HashSet<T> = items
        .iter()
        .filter_map(|item| match item {
            Value::Number(n) => n.as_i64().and_then(|v| v.to_string().parse::<T>().ok()),
            Value::String(s) => s.parse::<T>().ok(),
            _ => None,
        })
        .collect();
    Some(parsed)
}

/// (allowed_accounts, allowed_chat_refs) of a viewer/session/token row, fail-closed.
///
/// The grant lives only in the v8.0.0 columns.  Each parses independently —
/// NULL means unrestricted, anything unreadable becomes the empty set, which
/// denies.  The legacy ``allowed_chat_ids`` is never a grant source; its one
/// permitted use is the deny-only guard below: a row carrying a legacy grant
/// while BOTH new columns are NULL is an unconverted 7.x restriction, and
/// reading it as unrestricted would be the fail-open this design prevents.
/// A 8.0 rollback tombstone ("[]") always travels with a populated new column,
/// so it never trips this guard.
pub(crate) fn grants_from_row(row: &Value) -> (Option<HashSet<i64>>, Option<HashSet<String>>) {
    let accounts = parse_entitlement::<i64>(row.get("allowed_accounts"));
    let refs = parse_entitlement::<String>(row.get("allowed_chat_refs"));
    if accounts.is_none()
        && refs.is_none()
        && row
            .get("allowed_chat_ids")
            .and_then(Value::as_str)
            .is_some()
    {
        tracing::warn!("Viewer identity carries an unconverted legacy grant; denying all chats");
        return (Some(HashSet::new()), Some(HashSet::new()));
    }
    (accounts, refs)
}

pub fn session_from_db(row: &Value) -> SessionData {
    let (allowed_accounts, allowed_chat_refs) = grants_from_row(row);
    SessionData {
        username: row
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        role: row
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("viewer")
            .to_string(),
        allowed_accounts,
        allowed_chat_refs,
        no_download: row
            .get("no_download")
            .map(|v| v.as_i64().unwrap_or(0) != 0)
            .unwrap_or(false),
        source_token_id: row.get("source_token_id").and_then(Value::as_i64),
        created_at: row.get("created_at").and_then(Value::as_f64).unwrap_or(0.0),
        last_accessed: row
            .get("last_accessed")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        validated_at: 0.0,
    }
}

pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let cookies = headers.get(axum::http::header::COOKIE)?.to_str().ok()?;
    for part in cookies.split(';') {
        let (key, value) = part.trim().split_once('=')?;
        if key == name {
            return Some(value.to_string());
        }
    }
    None
}

pub fn client_ip(headers: &HeaderMap) -> String {
    if crate::util::env_bool("TRUST_PROXY_HEADERS", false) {
        for header in ["x-forwarded-for", "x-real-ip"] {
            if let Some(value) = headers.get(header).and_then(|v| v.to_str().ok()) {
                if let Some(first) = value.split(',').next() {
                    let trimmed = first.trim();
                    if !trimmed.is_empty() {
                        return trimmed.to_string();
                    }
                }
            }
        }
    }
    "unknown".to_string()
}

/// Python's `_get_secure_cookies`: `SECURE_COOKIES=true`/`false` wins when
/// written explicitly; otherwise the request decides. A TLS-terminating proxy
/// advertises HTTPS through `x-forwarded-proto`, which is the signal the
/// plain-HTTP Rust server can observe (Python also checks `request.url.scheme`
/// for a directly TLS-served deployment).
pub fn secure_cookies(headers: &HeaderMap) -> bool {
    let explicit = std::env::var("SECURE_COOKIES")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match explicit.as_str() {
        "true" => return true,
        "false" => return false,
        _ => {}
    }
    headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .map(|proto| proto.trim().eq_ignore_ascii_case("https"))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_media_cache_is_keyed_by_snapshot_and_pair_set() {
        let mut cache = StatsMediaCache::default();
        cache.put("snapshot-a", vec![(1, 2)], 100);
        assert_eq!(cache.get("snapshot-a", &[(1, 2)]), Some(100));
        assert_eq!(cache.get("snapshot-a", &[(1, 3)]), None);
        // A new stats_calculated_at invalidates every older pair set.
        assert_eq!(cache.get("snapshot-b", &[(1, 2)]), None);
        cache.put("snapshot-b", vec![(1, 2)], 200);
        assert_eq!(cache.get("snapshot-b", &[(1, 2)]), Some(200));
        assert_eq!(cache.get("snapshot-a", &[(1, 2)]), None);
    }

    #[test]
    fn rollback_tombstone_does_not_restrict_the_null_new_column() {
        // A 8.0 token/user row: refs restricted, accounts NULL, and the legacy
        // column carries the "[]" rollback tombstone.  The tombstone must not be
        // read as a legacy 7.x restriction for the NULL accounts column.
        let row = serde_json::json!({
            "allowed_accounts": null,
            "allowed_chat_refs": "[\"ref-a\"]",
            "allowed_chat_ids": "[]",
        });
        let (accounts, refs) = grants_from_row(&row);
        assert_eq!(accounts, None, "NULL accounts must stay unrestricted");
        assert_eq!(refs.expect("refs grant").len(), 1);
    }

    #[test]
    fn legacy_grant_with_both_new_columns_null_fails_closed() {
        let row = serde_json::json!({
            "allowed_accounts": null,
            "allowed_chat_refs": null,
            "allowed_chat_ids": "[1, 2]",
        });
        let (accounts, refs) = grants_from_row(&row);
        assert_eq!(accounts, Some(HashSet::new()));
        assert_eq!(refs, Some(HashSet::new()));
    }

    #[test]
    fn empty_scope_predicate_is_portable_sql() {
        // An empty grant denies everything; the predicate must be valid on both
        // SQLite and PostgreSQL (a bare integer is not a boolean in PostgreSQL).
        let scope = ChatScope {
            refs: Some(HashSet::new()),
            ..ChatScope::default()
        };
        let (predicate, binds) = scope.sql_predicates("c");
        assert_eq!(predicate, " AND 1 = 0");
        assert!(binds.is_empty());
    }
}
