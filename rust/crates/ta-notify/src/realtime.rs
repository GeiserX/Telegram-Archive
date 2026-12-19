//! Viewer updates over PostgreSQL LISTEN/NOTIFY or the SQLite HTTP push route.

use std::{
    future::{Future, poll_fn},
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::Poll,
    time::Duration,
};

use reqwest::{
    Method, StatusCode,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue},
};
use serde_json::Value;
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgListener, PgPoolOptions},
};
use tokio::{
    task::JoinSet,
    time::{sleep, timeout},
};

use crate::{ConfigError, http::Endpoint};
pub use crate::{
    payload::{Notification, NotificationType},
    secret::resolve_internal_push_secret,
};

pub const CHANNEL: &str = "telegram_updates";
pub const MAX_CALLBACK_TASKS: usize = 200;
/// Bound for one `pg_notify` call, from pool checkout to the server's answer.
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound for a listener's connect, startup, authentication and LISTEN. 9.x
/// leaves this to asyncpg's 60 s connect timeout; 30 s keeps a slow but
/// healthy server working and still ends a stalled handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY_DELAY: Duration = Duration::from_secs(5);
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(5);

pub fn uses_postgres(database_url: &str, db_type: &str) -> bool {
    if database_url.is_empty() {
        return matches!(
            db_type.to_ascii_lowercase().as_str(),
            "postgres" | "postgresql"
        );
    }
    database_url.split_once("://").is_some_and(|(scheme, _)| {
        matches!(
            scheme.to_ascii_lowercase().as_str(),
            "postgres" | "postgresql" | "postgresql+asyncpg" | "postgres+asyncpg"
        )
    })
}

pub struct RealtimeConfig {
    pub database_url: String,
    pub db_type: String,
    pub viewer_host: String,
    pub viewer_port: u16,
    pub push_secret: Option<String>,
}

impl Default for RealtimeConfig {
    fn default() -> Self {
        Self {
            database_url: String::new(),
            db_type: "sqlite".into(),
            viewer_host: "localhost".into(),
            viewer_port: 8080,
            push_secret: None,
        }
    }
}

impl RealtimeConfig {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_vars(|key| ta_config::environment::var(key).ok())
    }

    fn from_vars(var: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let mut config = Self {
            database_url: var("DATABASE_URL").unwrap_or_default(),
            db_type: var("DB_TYPE").unwrap_or_default(),
            ..Self::default()
        };
        if !uses_postgres(&config.database_url, &config.db_type) {
            if let Some(host) = var("VIEWER_HOST") {
                config.viewer_host = host;
            }
            if let Some(port) = var("VIEWER_PORT") {
                config.viewer_port = port.trim().parse().map_err(|_| ConfigError::HttpEndpoint)?;
            }
            config.push_secret = var("INTERNAL_PUSH_SECRET");
        }
        Ok(config)
    }
}

enum Backend {
    Disabled,
    Postgres(PgPool),
    Http {
        endpoint: Endpoint,
        failing: AtomicBool,
    },
}

pub struct RealtimeNotifier {
    backend: Backend,
}

impl RealtimeNotifier {
    /// Keep archive processing independent of an unavailable optional notifier.
    pub fn disabled() -> Self {
        Self {
            backend: Backend::Disabled,
        }
    }

    /// Construct at startup inside Tokio. SQLite token resolution may touch disk.
    /// With DB_TYPE alone, supply a pool via [Self::postgres] for PostgreSQL.
    pub fn new(config: RealtimeConfig) -> Result<Self, ConfigError> {
        if uses_postgres(&config.database_url, &config.db_type) {
            let (_, rest) = config
                .database_url
                .split_once("://")
                .ok_or(ConfigError::Database)?;
            // Share the archive's URL parser, which also accepts SQLAlchemy's
            // Unix-socket form with an empty host (`user@/db?host=/dir`).
            let options = ta_db::postgres_options(&format!("postgresql://{rest}"))
                .map_err(|_| ConfigError::Database)?;
            let pool = PgPoolOptions::new()
                .acquire_timeout(NOTIFY_TIMEOUT)
                .connect_lazy_with(options);
            return Ok(Self::postgres(pool));
        }
        let host = config.viewer_host;
        if host.is_empty()
            || host.contains(['/', '\\', '@', '?', '#'])
            || host.chars().any(char::is_whitespace)
        {
            return Err(ConfigError::HttpEndpoint);
        }
        let host = match host.parse::<std::net::Ipv6Addr>() {
            Ok(ip) => format!("[{ip}]"),
            Err(_) => host,
        };
        let url = format!("http://{host}:{}/internal/push", config.viewer_port);
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(secret) =
            resolve_internal_push_secret(&config.database_url, config.push_secret.as_deref())
        {
            let mut auth = HeaderValue::try_from(format!("Bearer {secret}"))
                .map_err(|_| ConfigError::Header)?;
            auth.set_sensitive(true);
            headers.insert(AUTHORIZATION, auth);
        }
        let endpoint = Endpoint::new(Method::POST, &url, headers)?;
        Ok(Self {
            backend: Backend::Http {
                endpoint,
                failing: AtomicBool::new(false),
            },
        })
    }

    /// A listener opens its own connection from the pool's connect options,
    /// so a stalled LISTEN socket never holds one of the pool's connections.
    pub fn postgres(pool: PgPool) -> Self {
        Self {
            backend: Backend::Postgres(pool),
        }
    }

    /// Report delivery without exposing transport errors or interrupting the archive write.
    pub async fn notify(
        &self,
        kind: NotificationType,
        chat_id: i64,
        account_id: Option<i64>,
        data: Value,
    ) -> bool {
        let body = Notification::new(kind, chat_id, account_id, data).to_json();
        match &self.backend {
            Backend::Disabled => false,
            Backend::Postgres(pool) => {
                // One auto-committed statement. Keep even dollar tokens out of the SQL.
                let sent = body.len() < 8000
                    && matches!(
                        timeout(
                            NOTIFY_TIMEOUT,
                            sqlx::query("SELECT pg_notify($1, $2)")
                                .bind(CHANNEL)
                                .bind(body)
                                .execute(pool),
                        )
                        .await,
                        Ok(Ok(_))
                    );
                if !sent {
                    log::warn!("PostgreSQL notification failed");
                }
                sent
            }
            Backend::Http { endpoint, failing } => {
                let sent = matches!(endpoint.send(&body).await, Ok(StatusCode::OK));
                match (sent, failing.swap(!sent, Ordering::Relaxed)) {
                    (false, false) => log::warn!("Viewer push failed"),
                    (false, true) => log::debug!("Viewer push failed"),
                    (true, true) => log::info!("Viewer push recovered"),
                    (true, false) => (),
                }
                sent
            }
        }
    }

    /// In SQLite mode the authenticated viewer route calls
    /// [RealtimeListener::handle_http_push] directly.
    ///
    /// Each PostgreSQL notification runs in its own task, so callbacks may
    /// finish out of order. Use [Self::listen_ordered] to keep commit order.
    pub fn listen<F, Fut>(&self, callback: F) -> RealtimeListener
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.start(callback, Delivery::Concurrent)
    }

    /// Like [Self::listen], but each PostgreSQL callback finishes before the
    /// next notification is read, so callbacks see NOTIFY commit order, also
    /// across reconnects. Nothing is queued or dropped here: a slow callback
    /// holds the rest in the socket and in the server's notification queue,
    /// so the callback should bound its own work. A panicking callback is
    /// logged and skipped. [RealtimeListener::stop] cancels a running callback.
    pub fn listen_ordered<F, Fut>(&self, callback: F) -> RealtimeListener
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        self.start(callback, Delivery::Ordered)
    }

    fn start<F, Fut>(&self, callback: F, delivery: Delivery) -> RealtimeListener
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let callback: Callback = Arc::new(move |value| Box::pin(callback(value)));
        let mut listener = RealtimeListener {
            callback,
            task: JoinSet::new(),
            dropped: Arc::new(AtomicU64::new(0)),
            attempts: None,
        };
        if let Backend::Postgres(pool) = &self.backend {
            let attempts = Arc::new(Attempts {
                options: (*pool.connect_options()).clone(),
                current: Mutex::new(None),
                stopped: AtomicBool::new(false),
            });
            listener.attempts = Some(attempts.clone());
            listener.task.spawn(listen_loop(
                attempts,
                listener.callback.clone(),
                listener.dropped.clone(),
                delivery,
            ));
        }
        listener
    }
}

#[derive(Clone, Copy)]
enum Delivery {
    Concurrent,
    Ordered,
}

type Callback = Arc<dyn Fn(Value) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

pub struct RealtimeListener {
    callback: Callback,
    task: JoinSet<()>,
    dropped: Arc<AtomicU64>,
    attempts: Option<Arc<Attempts>>,
}

/// The listener's connection attempts. Dropping a PgListener spawns an
/// UNLISTEN with no deadline that keeps its connection checked out. Each
/// attempt therefore gets its own one-connection pool: the caller's pool
/// never waits on a stalled socket, and a handshake that stalls during
/// LISTEN pins only the pool of that failed attempt, never the next one.
struct Attempts {
    options: PgConnectOptions,
    /// The pool of the running attempt, for stop() to close.
    current: Mutex<Option<PgPool>>,
    stopped: AtomicBool,
}

impl Attempts {
    /// A fresh pool for the next attempt, or `None` once stop() ran.
    fn next(&self) -> Option<PgPool> {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        if self.stopped.load(Ordering::Acquire) {
            return None;
        }
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(HANDSHAKE_TIMEOUT)
            .max_lifetime(None)
            .idle_timeout(None)
            .connect_lazy_with(self.options.clone());
        *current = Some(pool.clone());
        Some(pool)
    }

    /// Mark the listener stopped and hand over the running attempt's pool.
    fn stop(&self) -> Option<PgPool> {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        self.stopped.store(true, Ordering::Release);
        current.take()
    }
}

impl RealtimeListener {
    pub fn callbacks_dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// The caller must authenticate the HTTP request before passing its JSON here.
    pub async fn handle_http_push(&self, payload: Value) {
        (self.callback)(payload).await;
    }

    /// Cancel the receive loop, even during connect, retry or a stalled socket
    /// read, then close the listener's connection. Both steps share one 5 s
    /// deadline; a connection that does not close in time is abandoned.
    ///
    /// Known limit: dropping a PgListener always sends UNLISTEN on a detached
    /// sqlx task, and sqlx gives no way to force that socket closed. A server
    /// that stalls after LISTEN keeps one socket and this listener's private
    /// pool alive until it answers or the OS breaks the connection. It never
    /// holds a connection of the caller's pool.
    pub async fn stop(&mut self) {
        let pool = self.attempts.take().and_then(|attempts| attempts.stop());
        let _ = timeout(TEARDOWN_TIMEOUT, async {
            if let Some(pool) = &pool {
                // Marks the pool closed at once, which also wakes the receive loop.
                let close = pool.close();
                self.task.shutdown().await;
                close.await;
            } else {
                self.task.shutdown().await;
            }
        })
        .await;
    }
}

async fn listen_loop(
    attempts: Arc<Attempts>,
    callback: Callback,
    dropped: Arc<AtomicU64>,
    delivery: Delivery,
) {
    let mut tasks = JoinSet::new();
    while let Some(pool) = attempts.next() {
        let _ = receive(&pool, &callback, &dropped, &mut tasks, delivery).await;
        if pool.is_closed() {
            break;
        }
        // Give up this attempt's pool: a connection still stuck in its
        // UNLISTEN closes when that ends, and the next attempt never waits on it.
        drop(pool.close());
        log::warn!("PostgreSQL listener disconnected, retrying");
        sleep(RETRY_DELAY).await;
    }
}

async fn receive(
    pool: &PgPool,
    callback: &Callback,
    dropped: &AtomicU64,
    tasks: &mut JoinSet<()>,
    delivery: Delivery,
) -> Result<(), sqlx::Error> {
    let mut listener = timeout(HANDSHAKE_TIMEOUT, async {
        let mut listener = PgListener::connect_with(pool).await?;
        listener.eager_reconnect(false);
        listener.listen(CHANNEL).await?;
        Ok::<_, sqlx::Error>(listener)
    })
    .await
    .map_err(|_| sqlx::Error::PoolTimedOut)??;
    while let Some(message) = listener.try_recv().await? {
        if message.channel() != CHANNEL {
            continue;
        }
        match delivery {
            Delivery::Concurrent => dispatch(message.payload(), callback, dropped, tasks),
            Delivery::Ordered => deliver_inline(message.payload(), callback).await,
        }
    }
    Ok(())
}

fn dispatch(payload: &str, callback: &Callback, dropped: &AtomicU64, tasks: &mut JoinSet<()>) {
    while let Some(result) = tasks.try_join_next() {
        if result.is_err() {
            log::warn!("Realtime callback failed");
        }
    }
    // Discard newest before paying for JSON decoding when the viewer is saturated.
    if tasks.len() >= MAX_CALLBACK_TASKS {
        dropped.fetch_add(1, Ordering::Relaxed);
        return;
    }
    match serde_json::from_str(payload) {
        Ok(value) => {
            let callback = callback.clone();
            tasks.spawn(async move { callback(value).await });
        }
        Err(_) => log::warn!("Invalid JSON in realtime notification"),
    }
}

/// Run one callback to completion on the receive task. Shutdown aborts the
/// receive task and drops the callback future with it.
async fn deliver_inline(payload: &str, callback: &Callback) {
    let Ok(value) = serde_json::from_str(payload) else {
        log::warn!("Invalid JSON in realtime notification");
        return;
    };
    // Isolate panics as the per-task path does, without a task: a panic must
    // not end the receive loop. The future is never polled after a panic.
    let Ok(mut future) = catch_unwind(AssertUnwindSafe(|| callback(value))) else {
        log::warn!("Realtime callback failed");
        return;
    };
    let finished =
        poll_fn(
            |cx| match catch_unwind(AssertUnwindSafe(|| future.as_mut().poll(cx))) {
                Ok(Poll::Pending) => Poll::Pending,
                Ok(Poll::Ready(())) => Poll::Ready(true),
                Err(_) => Poll::Ready(false),
            },
        )
        .await;
    if !finished {
        log::warn!("Realtime callback failed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_viewer_port_is_trimmed_as_the_config_check_trims_it() {
        let with = |port: &'static str| {
            RealtimeConfig::from_vars(move |key| (key == "VIEWER_PORT").then(|| port.to_owned()))
        };
        assert_eq!(with(" 8000 ").unwrap().viewer_port, 8000);
        assert_eq!(with("8001").unwrap().viewer_port, 8001);
        assert!(with("80x").is_err());
    }
}
