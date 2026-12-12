//! Shared grammers client construction, session handling, flood-wait retries
//! and peer-id helpers.
//!
//! grammers is intentionally the only Telegram transport (DECISIONS.md ADR-004).
//! Each configured account owns one session file (`<session_path>.session`) and
//! one `SenderPool`; the pool runner is spawned on the current Tokio runtime.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use crate::telegram::session::{self, JsonSession};
use crate::telegram::telethon;
use grammers_client::Client;
use grammers_client::InvocationError;
use grammers_client::sender::{ConnectionParams, RpcError, SenderPool, SenderPoolFatHandle};
use grammers_client::tl;
use grammers_session::Session;
use grammers_session::types::{PeerId, PeerInfo, PeerRef};
use grammers_session::updates::UpdatesLike;
use rand::Rng;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::{AccountConfig, Config};
use crate::error::{Error, Result};

/// Log target mirroring Python's `telegram_archive.connection` module logger.
const LOG_TARGET: &str = "telegram_archive::telegram::connection";
/// Bound on a reconnect probe so a wedged socket cannot stall the retry loop.
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Flood-control knobs, read from [`Config`] once per process.
///
/// Python declares these as module-level constants in `connection.py` and
/// `telegram_backup.py`; a process restart is required for a change to take
/// effect. This build installs the values from `Config::from_env` when the
/// first [`TelegramConnection`] opens, so they are never re-read per call.
#[derive(Debug, Clone, Copy)]
pub struct FloodSettings {
    pub max_flood_retries: i64,
    pub max_flood_wait_seconds: i64,
    pub backoff_min_seconds: f64,
    pub backoff_max_seconds: f64,
    pub flood_wait_log_threshold: i64,
}

impl Default for FloodSettings {
    fn default() -> Self {
        Self {
            max_flood_retries: 5,
            max_flood_wait_seconds: 3600,
            backoff_min_seconds: 2.0,
            backoff_max_seconds: 300.0,
            flood_wait_log_threshold: 10,
        }
    }
}

impl FloodSettings {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            max_flood_retries: cfg.max_flood_retries,
            max_flood_wait_seconds: cfg.max_flood_wait_seconds,
            backoff_min_seconds: cfg.backoff_min_seconds,
            backoff_max_seconds: cfg.backoff_max_seconds,
            flood_wait_log_threshold: cfg.flood_wait_log_threshold,
        }
    }
}

static FLOOD_SETTINGS: OnceLock<FloodSettings> = OnceLock::new();

/// Copy the configured flood knobs into the process-wide retry settings.
///
/// Called from [`TelegramConnection::open`]; the first call wins, matching
/// Python's import-time constants.
pub fn install_flood_settings(cfg: &Config) {
    let _ = FLOOD_SETTINGS.set(FloodSettings::from_config(cfg));
}

fn flood_settings() -> &'static FloodSettings {
    FLOOD_SETTINGS.get_or_init(FloodSettings::default)
}

/// Python: `min(BACKOFF_MAX_SECONDS, BACKOFF_MIN_SECONDS * 2 ** (retries - 1))`.
fn flood_backoff(retries: u32, min_seconds: f64, max_seconds: f64) -> f64 {
    let exponent = retries.saturating_sub(1);
    let factor = 2f64.powi(i32::try_from(exponent).unwrap_or(i32::MAX));
    (min_seconds * factor).min(max_seconds)
}

/// Python: `max(max(0, e.seconds), backoff) + random.uniform(*jitter_range)`.
fn flood_sleep_seconds(
    seconds: u64,
    retries: u32,
    min_seconds: f64,
    max_seconds: f64,
    jitter: f64,
) -> f64 {
    (seconds as f64).max(flood_backoff(retries, min_seconds, max_seconds)) + jitter
}

/// Iterator logging gate: `e.seconds >= FLOOD_WAIT_LOG_THRESHOLD or retries > 1`.
fn should_log_flood(seconds: u64, retries: u32, threshold: i64) -> bool {
    i64::try_from(seconds).unwrap_or(i64::MAX) >= threshold || retries > 1
}

fn flood_retries_exhausted(retries: u32, max_retries: i64) -> bool {
    i64::from(retries) > max_retries
}

fn flood_wait_too_long(seconds: u64, max_wait_seconds: i64) -> bool {
    i64::try_from(seconds).unwrap_or(i64::MAX) > max_wait_seconds
}

fn sleep_duration(seconds: f64) -> Duration {
    if seconds.is_finite() && seconds > 0.0 {
        Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX)
    } else {
        Duration::ZERO
    }
}

/// Python's message iterator resets its consecutive-flood budget whenever a
/// message is yielded. Each helper call owns one item, so this documents and
/// enforces the same progress rule if the loop ever spans several items.
fn note_progress(retries: &mut u32) {
    *retries = 0;
}

/// Where a flood-wait interrupted the work, for Python-shaped log wording.
#[derive(Clone, Copy)]
enum FloodContext<'a> {
    /// One-shot call (`call_with_flood_retry` shape): always log.
    Call(&'a str),
    /// Message/search iterator shape: log only past `FLOOD_WAIT_LOG_THRESHOLD`.
    Iterator { label: &'a str },
}

impl<'a> FloodContext<'a> {
    fn label(self) -> &'a str {
        match self {
            FloodContext::Call(name) => name,
            FloodContext::Iterator { label } => label,
        }
    }
}

/// The `.session` path for a configured base session path.
///
/// Python used `TelegramClient(<path>)`, which appends `.session`; we do the
/// same so an operator moving from the Python build keeps their file name.
/// This is the Telethon SQLite database, which this build only ever reads.
pub fn session_file(base: &Path) -> PathBuf {
    let text = base.to_string_lossy();
    if text.ends_with(".session") {
        base.to_path_buf()
    } else {
        PathBuf::from(format!("{text}.session"))
    }
}

/// The grammers JSON session path for a configured base session path.
///
/// Kept distinct from [`session_file`] so the Python Telethon database and the
/// Rust session can coexist without either overwriting the other.
pub fn json_session_file(base: &Path) -> PathBuf {
    let text = base.to_string_lossy();
    let stem = text.strip_suffix(".session").unwrap_or(&text);
    PathBuf::from(format!("{stem}.json"))
}

/// Ensure the grammers JSON session exists, importing a Telethon `.session`
/// when one is present.
///
/// This is one-way and non-destructive: the Telethon file is opened read-only
/// and is never moved, renamed or deleted. An existing JSON session always
/// wins, so a stale Python file cannot replace a newer Rust login. A legacy
/// Rust JSON session stored at the old `.session` path is migrated too.
///
/// A conversion failure is reported and logged but not fatal: the caller falls
/// back to an empty session (which requires an interactive login), exactly as a
/// missing session would.
pub async fn prepare_json_session(account: &AccountConfig) -> Result<PathBuf> {
    let base = &account.session_path;
    let telethon_path = session_file(base);
    let json_path = json_session_file(base);

    if json_path.exists() {
        return Ok(json_path);
    }
    if let Some(parent) = json_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if !telethon_path.exists() {
        return Ok(json_path);
    }

    let bytes = match std::fs::read(&telethon_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            tracing::warn!(
                "Could not read session file {} ({error}); continuing without it",
                telethon_path.display()
            );
            return Ok(json_path);
        }
    };

    if telethon::looks_like_sqlite(&bytes) {
        match telethon::convert_file(&telethon_path, &json_path).await {
            Ok(()) => tracing::info!(
                "Reusing existing Telethon session {} as {}",
                telethon_path.display(),
                json_path.display()
            ),
            Err(reason) => tracing::warn!(
                "Could not import Telethon session {}: {reason}; \
                 the file was left untouched and a login may be required",
                telethon_path.display()
            ),
        }
    } else if let Some(data) = session::decode_session(&bytes) {
        // Earlier Rust builds wrote the JSON session to the `.session` path.
        // Copy it to the new `.json` path, leaving the old file in place.
        match session::write_session_data(&json_path, &data) {
            Ok(()) => tracing::info!(
                "Migrated grammers JSON session {} to {}",
                telethon_path.display(),
                json_path.display()
            ),
            Err(error) => tracing::warn!(
                "Could not migrate grammers JSON session {} ({error})",
                telethon_path.display()
            ),
        }
    } else {
        tracing::warn!(
            "Session file {} is neither a Telethon SQLite session nor a grammers JSON \
             session; leaving it untouched",
            telethon_path.display()
        );
    }

    Ok(json_path)
}

/// Effective credentials for one configured account, falling back to the
/// top-level `TELEGRAM_*` values for the synthesized legacy account.
fn account_credentials(cfg: &Config, account: &AccountConfig) -> Result<(i32, String)> {
    let api_id = account.api_id.or(cfg.api_id).ok_or_else(|| {
        Error::Config("TELEGRAM_API_ID is required for Telegram operations".into())
    })?;
    let api_hash = account
        .api_hash
        .clone()
        .or_else(|| cfg.api_hash.clone())
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            Error::Config("TELEGRAM_API_HASH is required for Telegram operations".into())
        })?;
    Ok((api_id, api_hash))
}

/// The SOCKS5 URL grammers should use, matching the Python deployment.
fn proxy_url(cfg: &Config) -> Result<Option<String>> {
    match &cfg.telegram_proxy {
        Some(proxy) if proxy.kind == "socks5" => {
            let mut auth = String::new();
            if let Some(username) = proxy.username.as_deref().filter(|v| !v.is_empty()) {
                auth.push_str(&urlencoding::encode(username));
                if let Some(password) = proxy.password.as_deref().filter(|v| !v.is_empty()) {
                    auth.push(':');
                    auth.push_str(&urlencoding::encode(password));
                }
                auth.push('@');
            }
            Ok(Some(format!(
                "socks5://{auth}{}:{}",
                proxy.addr, proxy.port
            )))
        }
        Some(proxy) => Err(Error::Config(format!(
            "TELEGRAM_PROXY_TYPE={} is not supported by this client; only 'socks5' is. \
             Unset the proxy or provide a SOCKS5 one",
            proxy.kind
        ))),
        None => Ok(None),
    }
}

fn connection_params(cfg: &Config, proxy_url: Option<String>) -> Result<ConnectionParams> {
    Ok(ConnectionParams {
        device_model: cfg.telegram_device_model.clone(),
        system_version: "Linux".to_string(),
        app_version: crate::VERSION.to_string(),
        updates_channel_capacity: std::num::NonZeroUsize::new(256)
            .ok_or_else(|| Error::Other(anyhow::anyhow!("invalid update capacity")))?,
        proxy_url,
        ..Default::default()
    })
}

/// Start one independent grammers sender pool over its own TCP connection.
fn spawn_sender_pool(
    session: Arc<JsonSession>,
    api_id: i32,
    params: ConnectionParams,
) -> (
    Client,
    SenderPoolFatHandle,
    JoinHandle<()>,
    mpsc::Receiver<UpdatesLike>,
) {
    let pool = SenderPool::with_configuration(session, api_id, params);
    let SenderPool {
        runner,
        handle,
        updates,
    } = pool;
    let client = Client::new(handle.clone());
    let runner = tokio::spawn(runner.run());
    (client, handle, runner, updates)
}

/// Dedicated clients used by the chunked media downloader.
///
/// grammers' `SenderPool` keeps exactly one TCP connection per datacenter and
/// multiplexes all requests over it. Python's #183 downloader instead creates
/// `PARALLEL_DOWNLOAD_CONNECTIONS` independent `MTProtoSender`s, each with its
/// own socket and one `upload.getFile` at a time. This pool reproduces that
/// transport shape: every worker is a separate `SenderPool` sharing the same
/// account session, so production gets N real TCP streams, not N in-flight
/// requests on one stream.
pub struct DownloadPool {
    primary: Client,
    workers: Vec<Client>,
    extras: Vec<ExtraSenderPool>,
}

struct ExtraSenderPool {
    handle: SenderPoolFatHandle,
    runner: JoinHandle<()>,
}

/// `PARALLEL_DOWNLOAD_CONNECTIONS` real TCP senders, or zero when disabled.
fn download_pool_size(enabled: bool, configured: i64) -> usize {
    if !enabled {
        return 0;
    }
    usize::try_from(configured.clamp(2, 8)).unwrap_or(0)
}

pub(crate) fn configured_download_connections(cfg: &Config) -> usize {
    download_pool_size(
        cfg.parallel_download_enabled,
        cfg.parallel_download_connections,
    )
}

impl DownloadPool {
    /// A pool with no dedicated workers; single-stream download stays on
    /// [`Self::primary`], exactly as before this transport change.
    pub fn single(primary: Client) -> Self {
        Self {
            primary,
            workers: Vec::new(),
            extras: Vec::new(),
        }
    }

    /// The control client. Message refreshes and other non-download calls stay
    /// on this connection so a worker's flood sleep cannot stall them.
    pub fn primary(&self) -> &Client {
        &self.primary
    }

    /// Dedicated media senders, one request each.
    pub fn workers(&self) -> &[Client] {
        &self.workers
    }

    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }
}

impl Drop for DownloadPool {
    fn drop(&mut self) {
        // Closing the handle makes the runner exit; abort is the bounded
        // fallback so a wedged socket cannot keep the process alive.
        for extra in &self.extras {
            extra.handle.quit();
            extra.runner.abort();
        }
    }
}

/// A connected grammers client plus the session it uses.
pub struct TelegramConnection {
    pub client: Client,
    pub session: Arc<JsonSession>,
    pub handle: SenderPoolFatHandle,
    /// Present only when the caller asked for real-time updates.
    pub updates: Option<mpsc::Receiver<UpdatesLike>>,
    api_id: i32,
    runner: JoinHandle<()>,
}

impl TelegramConnection {
    /// Open (or create) the account's session and start the sender pool.
    ///
    /// `want_updates` keeps the update channel alive. The backup sweep does not
    /// need it; the listener does.
    pub async fn open(cfg: &Config, account: &AccountConfig, want_updates: bool) -> Result<Self> {
        install_flood_settings(cfg);
        let (api_id, _api_hash) = account_credentials(cfg, account)?;
        let proxy_url = proxy_url(cfg)?;

        let path = prepare_json_session(account).await?;

        let session = Arc::new(JsonSession::open(&path).map_err(|e| {
            Error::Other(anyhow::anyhow!(
                "opening grammers session {}: {e}",
                path.display()
            ))
        })?);

        let params = connection_params(cfg, proxy_url)?;
        let (client, handle, runner, updates) =
            spawn_sender_pool(Arc::clone(&session), api_id, params);

        tracing::info!("Using grammers session file: {}", path.display());

        Ok(Self {
            client,
            session,
            handle,
            updates: if want_updates { Some(updates) } else { None },
            api_id,
            runner,
        })
    }

    /// Build the dedicated media download senders for this connection.
    ///
    /// Opening a `SenderPool` only spawns its runner; the TCP socket is created
    /// on the first request, so a process that never downloads media pays no
    /// connection cost. Mirrors Python's `ParallelDownloader._build_senders`,
    /// but keeps the senders for the whole run instead of reconnecting per file.
    pub fn download_pool(&self, cfg: &Config) -> Result<DownloadPool> {
        let configured = configured_download_connections(cfg);
        let proxy = proxy_url(cfg)?;
        let mut workers = Vec::with_capacity(configured);
        let mut extras = Vec::with_capacity(configured);
        for _ in 0..configured {
            let params = connection_params(cfg, proxy.clone())?;
            let (client, handle, runner, _updates) =
                spawn_sender_pool(Arc::clone(&self.session), self.api_id, params);
            workers.push(client);
            extras.push(ExtraSenderPool { handle, runner });
        }
        if configured > 0 {
            tracing::info!(
                "Media download transport: {} independent sender connection(s), \
                 one upload.getFile request each",
                configured
            );
        }
        Ok(DownloadPool {
            primary: self.client.clone(),
            workers,
            extras,
        })
    }

    /// True when Telegram accepts the session's authorization.
    pub async fn is_authorized(&self) -> Result<bool> {
        self.client
            .is_authorized()
            .await
            .map_err(|e| Error::Telegram(e.to_string()))
    }

    /// A cloneable handle the retry helpers use to re-establish a dropped
    /// connection before spending a retry (Python's `_reconnect_before_retry`).
    pub fn reconnector(&self) -> Reconnector {
        Reconnector {
            client: self.client.clone(),
            handle: self.handle.clone(),
        }
    }

    /// Close the pool and wait for its runner task. Safe to call twice.
    pub async fn close(self) {
        self.handle.quit();
        self.runner.abort();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

impl Drop for TelegramConnection {
    fn drop(&mut self) {
        self.handle.quit();
    }
}

/// A cheap, cloneable reconnect handle for the retry helpers.
///
/// grammers builds connections on demand: once a sender task dies, the pool
/// removes it and the next request opens a fresh one. A probe request is
/// therefore enough to make the next retry use a new connection. If the old
/// sender is registered but wedged, the probe times out and we explicitly drop
/// the home-DC connection so the pool rebuilds it.
#[derive(Clone)]
pub struct Reconnector {
    client: Client,
    handle: SenderPoolFatHandle,
}

impl Reconnector {
    async fn probe(&self) -> std::result::Result<(), InvocationError> {
        tokio::time::timeout(
            RECONNECT_TIMEOUT,
            self.client.invoke(&tl::functions::Ping { ping_id: 0 }),
        )
        .await
        .map_err(|_| InvocationError::Dropped("reconnect probe timed out"))?
        .map(|_| ())
    }

    /// Re-establish the connection before spending a retry. Best effort: never
    /// fails the caller, and a still-down network just fails the next attempt.
    pub async fn reconnect(&self, call_name: &str) -> bool {
        tracing::warn!(
            target: LOG_TARGET,
            "Connection is down — reconnecting before retrying {call_name}"
        );
        let first = self.probe().await;
        if first.is_ok() {
            tracing::info!(
                target: LOG_TARGET,
                "Reconnected to Telegram before retrying {call_name}"
            );
            return true;
        }

        // The sender may still be registered but unable to answer. Drop the
        // home-DC connection so the pool creates a fresh sender on the next
        // request, then probe once more.
        if let Ok(dc_id) = self.handle.session.home_dc_id() {
            let _ = self.handle.thin.disconnect_from_dc(dc_id);
        }
        match self.probe().await {
            Ok(()) => {
                tracing::info!(
                    target: LOG_TARGET,
                    "Reconnected to Telegram before retrying {call_name}"
                );
                true
            }
            Err(error) => {
                tracing::warn!(
                    target: LOG_TARGET,
                    "Reconnect before retrying {call_name} failed: {}",
                    simplify_invocation_error(&error)
                );
                false
            }
        }
    }
}

/// The marked (Bot API-style) id Telegram users recognise: positive for users,
/// negative for basic groups and `-100...` for channels/supergroups.
pub fn marked_id(peer: PeerId) -> Option<i64> {
    peer.bot_api_dialog_id()
}

/// A peer id from a configured marked id (`123`, `-123`, `-100...`).
pub fn peer_id_from_marked(id: i64) -> Option<PeerId> {
    PeerId::from_bot_api_dialog_id(id)
}

/// Resolve a configured marked id to a live `Peer`.
///
/// The session cache supplies the access hash needed by the request. If the
/// hash is not cached yet, an ambient reference is tried; grammers can still
/// resolve users and public entities that way.
pub async fn resolve_marked_peer(
    client: &Client,
    session: &JsonSession,
    marked: i64,
) -> Result<grammers_client::peer::Peer> {
    let peer_id = peer_id_from_marked(marked).ok_or_else(|| {
        Error::Telegram(format!("chat id {marked} is outside Telegram's id ranges"))
    })?;
    let peer_ref = match session.peer_ref(peer_id).await {
        Ok(Some(reference)) => reference,
        Ok(None) => peer_id.to_ambient_ref(),
        Err(e) => return Err(Error::Other(anyhow::anyhow!("session peer lookup: {e}"))),
    };
    client
        .resolve_peer(peer_ref)
        .await
        .map_err(|e| Error::Telegram(format!("resolving chat id {marked}: {e}")))
}

/// A usable `PeerRef` for a peer: the cached reference when the session has
/// one, else the peer's own reference, else the ambient one.
pub async fn peer_ref_for(
    session: &JsonSession,
    peer: &grammers_client::peer::Peer,
) -> Result<PeerRef> {
    if let Ok(Some(reference)) = session.peer_ref(peer.id()).await {
        return Ok(reference);
    }
    match peer.to_ref().await {
        Ok(Some(reference)) => Ok(reference),
        Ok(None) => Ok(peer.id().to_ambient_ref()),
        Err(e) => Err(Error::Other(anyhow::anyhow!("peer reference: {e}"))),
    }
}

/// Cache a peer in the session so later requests can address it.
pub async fn cache_peer(session: &JsonSession, peer: &grammers_client::peer::Peer) -> Result<()> {
    let info = PeerInfo::from(peer);
    session
        .cache_peer(info)
        .await
        .map_err(|e| Error::Other(anyhow::anyhow!("session peer cache: {e}")))
}

/// Convert time parts (seconds since the epoch plus nanoseconds) to the naive
/// UTC form every archive column holds. grammers returns `jiff::Timestamp`
/// values; callers pass its parts in so this module never names jiff.
pub fn naive_from_parts(seconds: i64, nanos: i32) -> Option<chrono::NaiveDateTime> {
    chrono::DateTime::from_timestamp(seconds, u32::try_from(nanos).ok()?)
        .map(|value| value.naive_utc())
}

/// Sleep out a flood wait and retry a one-shot call a bounded number of times.
///
/// `grammers` already auto-sleeps short floods inside the sender pool; this
/// wrapper covers the longer ones and re-reports the rest as a clean error.
///
/// The closure shape cannot borrow captured state across the await, so callers
/// that need a reconnect pass it explicitly (same slot as Python's `client=`).
pub async fn call_with_flood_retry<T, F, Fut>(
    mut call: F,
    reconnect: Option<&Reconnector>,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = std::result::Result<T, InvocationError>>,
{
    let mut retries = 0u32;
    loop {
        match call().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                handle_invocation_error(
                    &error,
                    &mut retries,
                    reconnect,
                    "call",
                    FloodContext::Call("call"),
                    true,
                )
                .await?;
            }
        }
    }
}

/// Seconds Telegram asked us to wait, for FLOOD_WAIT-style RPC errors.
///
/// A flood without an attached integer (grammers leaves `value` empty when the
/// server omits it) still counts as a flood; the exponential backoff supplies
/// the wait.
pub fn flood_wait_seconds(error: &InvocationError) -> Option<u64> {
    match error {
        InvocationError::Rpc(rpc)
            if rpc.code == 420
                || rpc.name.starts_with("FLOOD_WAIT")
                || rpc.name.starts_with("FLOOD_PREMIUM_WAIT") =>
        {
            Some(rpc.value.map(u64::from).unwrap_or(0))
        }
        _ => None,
    }
}

/// A compact, non-PII error description for logs.
pub fn simplify_invocation_error(error: &InvocationError) -> String {
    match error {
        InvocationError::Rpc(rpc) => format!("RPC {} {}", rpc.code, rpc.name),
        other => other.to_string(),
    }
}

/// The first RPC error anywhere in an [`InvocationError`] chain.
///
/// `Client::download_media` wraps a failed download in an `io::Error`, so a
/// `FILE_REFERENCE_EXPIRED` or `LOCATION_*` failure sits one or more `source()`
/// links below the top-level error. Matching only the outer variant would miss
/// exactly the errors the media retry loop has to act on.
pub fn rpc_error_in_chain(error: &InvocationError) -> Option<&RpcError> {
    match error {
        InvocationError::Rpc(rpc) => Some(rpc),
        InvocationError::Io(io) => io
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<InvocationError>())
            .and_then(rpc_error_in_chain),
        _ => None,
    }
}

/// The ambient (hash-less) reference for a configured marked id.
///
/// Requests that carry only message ids (users and basic groups) are fine with
/// it; a channel needs the access hash cached in the session, which this helper
/// cannot supply.
pub fn ambient_peer_ref(marked: i64) -> Option<PeerRef> {
    peer_id_from_marked(marked).map(PeerId::to_ambient_ref)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RetryClass {
    Flood,
    Transient,
    Fatal,
}

/// Telegram errors Python raises immediately (its `call_with_flood_retry`
/// non-retryable tuple) plus the unauthorized/auth-key family. Expired file
/// references are also terminal here: Python raises them so the caller can
/// refresh the media reference instead of burning the retry budget.
fn is_permanent_rpc(rpc: &RpcError) -> bool {
    matches!(
        rpc.name.as_str(),
        "CHANNEL_PRIVATE"
            | "CHAT_FORBIDDEN"
            | "CHANNEL_INVALID"
            | "USER_BANNED_IN_CHANNEL"
            | "CHAT_ID_INVALID"
            | "PEER_ID_INVALID"
            | "FILE_REFERENCE_EXPIRED"
            | "FILE_REFERENCE_INVALID"
            | "SESSION_REVOKED"
            | "SESSION_EXPIRED"
            | "USER_DEACTIVATED"
            | "USER_DEACTIVATED_BAN"
    ) || rpc.code == 401
        || rpc.name.starts_with("AUTH_KEY")
}

/// `rpc_transient` mirrors Python: one-shot calls retry non-permanent RPC
/// errors, while `iter_messages_with_flood_retry` only retries connection-shaped
/// failures and lets RPC errors propagate to the caller.
fn classify_invocation_error(error: &InvocationError, rpc_transient: bool) -> RetryClass {
    if flood_wait_seconds(error).is_some() {
        return RetryClass::Flood;
    }
    match error {
        InvocationError::Rpc(rpc) => {
            if is_permanent_rpc(rpc) || !rpc_transient {
                RetryClass::Fatal
            } else {
                RetryClass::Transient
            }
        }
        // Timeout/connection/OSError-shaped failures. Python retries these and
        // reconnects before the next attempt.
        InvocationError::Io(_) | InvocationError::Transport(_) | InvocationError::Session(_) => {
            RetryClass::Transient
        }
        _ => RetryClass::Fatal,
    }
}

fn transient_kind(error: &InvocationError) -> &'static str {
    match error {
        InvocationError::Session(_) => "Session",
        InvocationError::Rpc(_) => "Rpc",
        InvocationError::Io(_) => "Io",
        InvocationError::Transport(_) => "Transport",
        _ => "Error",
    }
}

async fn handle_invocation_error(
    error: &InvocationError,
    retries: &mut u32,
    reconnect: Option<&Reconnector>,
    call_name: &str,
    context: FloodContext<'_>,
    rpc_transient: bool,
) -> Result<()> {
    match classify_invocation_error(error, rpc_transient) {
        RetryClass::Flood => sleep_for_flood(error, retries, context).await,
        RetryClass::Transient => sleep_for_transient(error, retries, call_name, reconnect).await,
        RetryClass::Fatal => Err(Error::Telegram(simplify_invocation_error(error))),
    }
}

async fn sleep_for_flood(
    error: &InvocationError,
    retries: &mut u32,
    context: FloodContext<'_>,
) -> Result<()> {
    let Some(seconds) = flood_wait_seconds(error) else {
        return Err(Error::Telegram(simplify_invocation_error(error)));
    };
    let settings = flood_settings();
    *retries += 1;
    let retries_now = *retries;

    if flood_retries_exhausted(retries_now, settings.max_flood_retries) {
        tracing::error!(
            target: LOG_TARGET,
            "FloodWait: exceeded {} retries on {}, giving up",
            settings.max_flood_retries,
            context.label()
        );
        return Err(Error::Telegram(format!(
            "FloodWait exceeded {} retries on {}: {error}",
            settings.max_flood_retries,
            context.label()
        )));
    }
    if flood_wait_too_long(seconds, settings.max_flood_wait_seconds) {
        tracing::error!(
            target: LOG_TARGET,
            "FloodWait: required wait {}s exceeds MAX_FLOOD_WAIT_SECONDS={} on {}",
            seconds,
            settings.max_flood_wait_seconds,
            context.label()
        );
        return Err(Error::Telegram(format!(
            "FloodWait of {seconds}s exceeds MAX_FLOOD_WAIT_SECONDS={}",
            settings.max_flood_wait_seconds
        )));
    }

    // Python: backoff = min(max, min * 2 ** (retries - 1));
    //         sleep = max(max(0, e.seconds), backoff) + uniform(0.5, 2.0)
    let backoff = flood_backoff(
        retries_now,
        settings.backoff_min_seconds,
        settings.backoff_max_seconds,
    );
    let jitter = rand::rng().random_range(0.5..2.0);
    let sleep_for = flood_sleep_seconds(
        seconds,
        retries_now,
        settings.backoff_min_seconds,
        settings.backoff_max_seconds,
        jitter,
    );

    match context {
        FloodContext::Call(name) => tracing::warn!(
            target: LOG_TARGET,
            "FloodWait: sleeping {:.2}s (wait={}s, backoff={:.0}s, jitter={:.2}s) \
             before retrying {} (retry={}/{})",
            sleep_for,
            seconds,
            backoff,
            jitter,
            name,
            retries_now,
            settings.max_flood_retries
        ),
        FloodContext::Iterator { label } => {
            // Short routine floods are noisy in a healthy backfill; Python only
            // logs the iterator variant past the configured threshold.
            if should_log_flood(seconds, retries_now, settings.flood_wait_log_threshold) {
                tracing::warn!(
                    target: LOG_TARGET,
                    "FloodWait: sleeping {:.2}s (wait={}s, backoff={:.0}s, jitter={:.2}s) \
                     before resuming {} (retry={}/{})",
                    sleep_for,
                    seconds,
                    backoff,
                    jitter,
                    label,
                    retries_now,
                    settings.max_flood_retries
                );
            }
        }
    }
    tokio::time::sleep(sleep_duration(sleep_for)).await;
    Ok(())
}

async fn sleep_for_transient(
    error: &InvocationError,
    retries: &mut u32,
    call_name: &str,
    reconnect: Option<&Reconnector>,
) -> Result<()> {
    let settings = flood_settings();
    *retries += 1;
    let retries_now = *retries;
    if flood_retries_exhausted(retries_now, settings.max_flood_retries) {
        tracing::error!(
            target: LOG_TARGET,
            "Transient Error: exceeded {} retries on {call_name}, giving up: {error}",
            settings.max_flood_retries
        );
        return Err(Error::Telegram(format!(
            "Transient error exceeded {} retries on {call_name}: {error}",
            settings.max_flood_retries
        )));
    }

    let backoff = flood_backoff(
        retries_now,
        settings.backoff_min_seconds,
        settings.backoff_max_seconds,
    );
    let jitter = rand::rng().random_range(0.5..1.5);
    let sleep_for = backoff + jitter;
    tracing::warn!(
        target: LOG_TARGET,
        "Transient Error ({}): sleeping {:.2}s before retrying {call_name} (retry={}/{}) : {error}",
        transient_kind(error),
        sleep_for,
        retries_now,
        settings.max_flood_retries
    );
    tokio::time::sleep(sleep_duration(sleep_for)).await;

    // Reconnect AFTER the backoff and immediately BEFORE the next attempt,
    // mirroring Python's `_reconnect_before_retry` (#265).
    if let Some(reconnector) = reconnect {
        reconnector.reconnect(call_name).await;
    }
    Ok(())
}

/// Sleep out a FloodWait found anywhere in an error chain, including the
/// `io::Error` wrapper downloads use. `Ok(false)` means the error is not a
/// flood, so the caller keeps its own policy for it.
pub async fn sleep_for_flood_in_chain(error: &InvocationError, retries: &mut u32) -> Result<bool> {
    let Some(rpc) = rpc_error_in_chain(error) else {
        return Ok(false);
    };
    let flat = InvocationError::Rpc(rpc.clone());
    if flood_wait_seconds(&flat).is_none() {
        return Ok(false);
    }
    sleep_for_flood(&flat, retries, FloodContext::Call("media download")).await?;
    Ok(true)
}

/// Invoke a cloneable raw request with bounded flood-wait retries.
pub async fn invoke_with_flood_retry<R>(
    client: &Client,
    reconnect: Option<&Reconnector>,
    request: R,
) -> Result<R::Return>
where
    R: grammers_client::tl::RemoteCall + Clone,
{
    let mut retries = 0u32;
    loop {
        match client.invoke(&request).await {
            Ok(value) => return Ok(value),
            Err(error) => {
                handle_invocation_error(
                    &error,
                    &mut retries,
                    reconnect,
                    "invoke",
                    FloodContext::Call("request"),
                    true,
                )
                .await?;
            }
        }
    }
}

/// Fetch messages by id, sleeping out flood waits. grammers preserves the
/// input positions, so `None` always means the id was not returned.
pub async fn get_messages_by_id_with_retry(
    client: &Client,
    peer: PeerRef,
    ids: &[i32],
    reconnect: Option<&Reconnector>,
) -> Result<Vec<Option<grammers_client::message::Message>>> {
    let mut retries = 0u32;
    loop {
        match client.get_messages_by_id(peer, ids).await {
            Ok(value) => return Ok(value),
            Err(error) => {
                handle_invocation_error(
                    &error,
                    &mut retries,
                    reconnect,
                    "get_messages_by_id",
                    FloodContext::Call("get_messages_by_id"),
                    true,
                )
                .await?;
            }
        }
    }
}

/// Fetch messages by id like [`get_messages_by_id_with_retry`], but every
/// Telegram call is bounded by `timeout`.
///
/// Only the single request is timed: a FloodWait sleep happens between calls,
/// so it is never cancelled (same rule as the Python media refresh). The media
/// caller has no `TelegramConnection`, so transient retries here run without a
/// reconnect attempt (grammers still opens a fresh sender on demand).
pub async fn get_messages_by_id_with_retry_timeout(
    client: &Client,
    peer: PeerRef,
    ids: &[i32],
    timeout: Duration,
) -> Result<Vec<Option<grammers_client::message::Message>>> {
    let mut retries = 0u32;
    loop {
        match tokio::time::timeout(timeout, client.get_messages_by_id(peer, ids)).await {
            Err(_) => {
                return Err(Error::Telegram(format!(
                    "message refresh timed out after {}s",
                    timeout.as_secs()
                )));
            }
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(error)) => {
                handle_invocation_error(
                    &error,
                    &mut retries,
                    None,
                    "get_messages_by_id",
                    FloodContext::Call("get_messages_by_id"),
                    true,
                )
                .await?;
            }
        }
    }
}

/// Pull the next dialog, sleeping out flood waits.
pub async fn next_dialog_with_retry(
    iterator: &mut grammers_client::client::DialogIter,
    reconnect: Option<&Reconnector>,
) -> Result<Option<grammers_client::peer::Dialog>> {
    let mut retries = 0u32;
    loop {
        match iterator.next().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                handle_invocation_error(
                    &error,
                    &mut retries,
                    reconnect,
                    "iter_dialogs",
                    FloodContext::Call("iter_dialogs"),
                    true,
                )
                .await?;
            }
        }
    }
}

/// Pull the next message, sleeping out flood waits.
///
/// The retry budget counts consecutive failures *without progress*. A returned
/// message is progress, so the counter resets for the next item exactly like
/// Python's `iter_messages_with_flood_retry`; every call here owns one item's
/// worth of retries, and returning `Ok` ends that budget.
pub async fn next_message_with_retry(
    iterator: &mut grammers_client::client::MessageIter,
    reconnect: Option<&Reconnector>,
) -> Result<Option<grammers_client::message::Message>> {
    let mut retries = 0u32;
    loop {
        match iterator.next().await {
            Ok(value) => {
                // Progress (including the end-of-iteration `None`): the next
                // item starts a fresh consecutive-flood budget.
                note_progress(&mut retries);
                return Ok(value);
            }
            Err(error) => {
                handle_invocation_error(
                    &error,
                    &mut retries,
                    reconnect,
                    "iter_messages",
                    FloodContext::Iterator { label: "messages" },
                    false,
                )
                .await?;
            }
        }
    }
}

/// Pull the next server search result, sleeping out flood waits.
pub async fn next_search_with_retry(
    iterator: &mut grammers_client::client::SearchIter,
    reconnect: Option<&Reconnector>,
) -> Result<Option<grammers_client::message::Message>> {
    let mut retries = 0u32;
    loop {
        match iterator.next().await {
            Ok(value) => {
                note_progress(&mut retries);
                return Ok(value);
            }
            Err(error) => {
                handle_invocation_error(
                    &error,
                    &mut retries,
                    reconnect,
                    "search_messages",
                    FloodContext::Iterator { label: "search" },
                    false,
                )
                .await?;
            }
        }
    }
}

/// Pull the next real-time update, sleeping out flood waits.
pub async fn next_update_with_retry(
    iterator: &mut grammers_client::client::UpdateStream,
    reconnect: Option<&Reconnector>,
) -> Result<grammers_client::update::Update> {
    let mut retries = 0u32;
    loop {
        match iterator.next().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                handle_invocation_error(
                    &error,
                    &mut retries,
                    reconnect,
                    "next_update",
                    FloodContext::Call("next_update"),
                    true,
                )
                .await?;
            }
        }
    }
}

/// True when the error means the chat can no longer be read by this account.
pub fn is_no_access_error(error: &InvocationError) -> bool {
    match error {
        InvocationError::Rpc(rpc) => matches!(
            rpc.name.as_str(),
            "CHANNEL_PRIVATE"
                | "CHAT_FORBIDDEN"
                | "CHANNEL_INVALID"
                | "USER_BANNED_IN_CHANNEL"
                | "CHAT_ID_INVALID"
                | "PEER_ID_INVALID"
        ),
        _ => false,
    }
}

/// True when the session itself is revoked or unregistered.
pub fn is_unauthorized_error(error: &InvocationError) -> bool {
    match error {
        InvocationError::Rpc(rpc) => {
            rpc.code == 401
                || matches!(
                    rpc.name.as_str(),
                    "AUTH_KEY_UNREGISTERED" | "SESSION_REVOKED" | "USER_DEACTIVATED"
                )
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rpc(code: i32, name: &str, value: Option<u32>) -> RpcError {
        RpcError {
            code,
            name: name.to_string(),
            value,
            caused_by: None,
        }
    }

    #[test]
    fn backoff_follows_python_formula() {
        assert_eq!(flood_backoff(1, 2.0, 300.0), 2.0);
        assert_eq!(flood_backoff(2, 2.0, 300.0), 4.0);
        assert_eq!(flood_backoff(3, 2.0, 300.0), 8.0);
        assert_eq!(flood_backoff(4, 2.0, 300.0), 16.0);
        assert_eq!(flood_backoff(5, 2.0, 300.0), 32.0);
        assert_eq!(flood_backoff(1, 7.5, 300.0), 7.5);
    }

    #[test]
    fn backoff_saturates_at_the_configurable_ceiling() {
        assert_eq!(flood_backoff(9, 2.0, 300.0), 300.0);
        assert_eq!(flood_backoff(100, 2.0, 300.0), 300.0);
        assert_eq!(flood_backoff(4, 1.0, 5.0), 5.0);
    }

    #[test]
    fn sleep_uses_the_server_wait_when_it_beats_the_backoff() {
        let sleep = flood_sleep_seconds(60, 1, 2.0, 300.0, 0.75);
        assert!((sleep - 60.75).abs() < 1e-9);
    }

    #[test]
    fn sleep_uses_the_backoff_floor_for_short_server_waits() {
        // retries=3 -> backoff 8s; the server's 1s wait is below it.
        let sleep = flood_sleep_seconds(1, 3, 2.0, 300.0, 0.5);
        assert!((sleep - 8.5).abs() < 1e-9);
    }

    #[test]
    fn sleep_caps_the_backoff_but_not_the_server_wait() {
        // A 500s server wait exceeds the 300s backoff cap; the wait wins.
        let sleep = flood_sleep_seconds(500, 9, 2.0, 300.0, 1.0);
        assert!((sleep - 501.0).abs() < 1e-9);
    }

    #[test]
    fn iterator_log_threshold_matches_python() {
        assert!(!should_log_flood(9, 1, 10));
        assert!(should_log_flood(10, 1, 10));
        assert!(should_log_flood(11, 1, 10));
        assert!(should_log_flood(5, 2, 10));
        assert!(should_log_flood(0, 1, 0));
        assert!(should_log_flood(0, 1, -1));
    }

    #[test]
    fn abort_thresholds_match_python() {
        assert!(!flood_retries_exhausted(5, 5));
        assert!(flood_retries_exhausted(6, 5));
        assert!(flood_retries_exhausted(1, 0));
        assert!(flood_retries_exhausted(1, -1));
        assert!(!flood_wait_too_long(3600, 3600));
        assert!(flood_wait_too_long(3601, 3600));
        assert!(flood_wait_too_long(1, 0));
        assert!(flood_wait_too_long(1, -1));
    }

    #[test]
    fn defaults_match_the_python_module_constants() {
        let defaults = FloodSettings::default();
        assert_eq!(defaults.max_flood_retries, 5);
        assert_eq!(defaults.max_flood_wait_seconds, 3600);
        assert_eq!(defaults.backoff_min_seconds, 2.0);
        assert_eq!(defaults.backoff_max_seconds, 300.0);
        assert_eq!(defaults.flood_wait_log_threshold, 10);
    }

    #[test]
    fn permanent_rpc_errors_are_not_retried() {
        for name in [
            "CHANNEL_PRIVATE",
            "CHAT_FORBIDDEN",
            "USER_BANNED_IN_CHANNEL",
            "CHAT_ID_INVALID",
            "PEER_ID_INVALID",
            "FILE_REFERENCE_EXPIRED",
            "AUTH_KEY_UNREGISTERED",
            "AUTH_KEY_DUPLICATED",
            "SESSION_REVOKED",
            "USER_DEACTIVATED",
        ] {
            let error = InvocationError::Rpc(rpc(400, name, None));
            assert_eq!(
                classify_invocation_error(&error, true),
                RetryClass::Fatal,
                "{name} must not be retried"
            );
        }
        let unauthorized = InvocationError::Rpc(rpc(401, "SOMETHING_ELSE", None));
        assert_eq!(
            classify_invocation_error(&unauthorized, true),
            RetryClass::Fatal
        );
    }

    #[test]
    fn transient_errors_are_retried_and_floods_are_classified_first() {
        let io = InvocationError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "reset",
        ));
        assert_eq!(classify_invocation_error(&io, false), RetryClass::Transient);
        let flood = InvocationError::Rpc(rpc(420, "FLOOD_WAIT", Some(30)));
        assert_eq!(classify_invocation_error(&flood, false), RetryClass::Flood);
        let other_rpc = InvocationError::Rpc(rpc(500, "INTERNAL", None));
        assert_eq!(
            classify_invocation_error(&other_rpc, true),
            RetryClass::Transient
        );
        // iter_messages only retries connection-shaped failures; RPC errors
        // keep propagating exactly as Python's iterator does.
        assert_eq!(
            classify_invocation_error(&other_rpc, false),
            RetryClass::Fatal
        );
        assert_eq!(flood_wait_seconds(&other_rpc), None);
    }

    #[test]
    fn progress_resets_the_consecutive_retry_budget() {
        let mut retries = 4;
        note_progress(&mut retries);
        assert_eq!(retries, 0);
    }

    #[test]
    fn download_pool_uses_one_real_sender_per_configured_connection() {
        // Disabled means no dedicated sender at all; single-stream stays primary.
        assert_eq!(download_pool_size(false, 4), 0);
        assert_eq!(download_pool_size(false, 0), 0);
        // Enabled uses the configured count, matching Python #183 senders.
        assert_eq!(download_pool_size(true, 2), 2);
        assert_eq!(download_pool_size(true, 4), 4);
        assert_eq!(download_pool_size(true, 8), 8);
        // Defensive clamp: never >8 (Telegram's connection cliff) or <2.
        assert_eq!(download_pool_size(true, 1), 2);
        assert_eq!(download_pool_size(true, 99), 8);
    }
}
