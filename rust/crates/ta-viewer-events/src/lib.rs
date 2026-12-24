//! Viewer live updates and Web Push. Mount once, inside the viewer's Tokio runtime.
//! Authentication populates the Principal extension on protected routes.
use std::{collections::HashSet, sync::Arc, time::Duration};

use axum::{
    Router,
    routing::{get, post},
};
use ta_db::Database;
use tokio::sync::{OnceCell, Semaphore};

// The archive uses the same column types on both engines. Keep each statement
// in one place and let SQLx type-check its binds/row decoders for both.
macro_rules! query {
    ($db:expr, $method:ident, $ty:ty, $sql:expr $(, $arg:expr)* $(,)?) => {{
        match $db {
            ta_db::Database::Sqlite(pool) => sqlx::query_as::<_, $ty>($sql)$(.bind($arg))*.$method(pool).await,
            ta_db::Database::Postgres(pool) => sqlx::query_as::<_, $ty>($sql)$(.bind($arg))*.$method(pool).await,
        }
    }};
}

mod access;
mod bridge;
pub mod clean_stop;
mod edits;
mod feed;
mod log;
mod push;
mod socket;
#[cfg(test)]
mod tests;
mod vapid;

struct Settings {
    mode: String,
    contact: String,
    keys: Option<(String, String)>,
    configured: HashSet<String>,
    // None shows every chat; Some(ids) only those, and Some([]) none.
    display: Option<Vec<i64>>,
    origins: HashSet<String>,
    proxy_header: String,
    lifetime: Duration,
    connections: usize,
    subscriptions: usize,
}

impl Settings {
    fn from_env() -> Self {
        let var = |key| {
            ta_config::environment::var(key)
                .unwrap_or_default()
                .trim()
                .to_owned()
        };
        let list = |key| {
            var(key)
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect::<HashSet<_>>()
        };
        // The same set, with the same gates, the login code admits as
        // configured.
        let configured = ta_scope::configured_principals(|key| {
            ta_config::environment::var(key).unwrap_or_default()
        });
        let keys = (var("VAPID_PRIVATE_KEY"), var("VAPID_PUBLIC_KEY"));
        Self {
            mode: match var("PUSH_NOTIFICATIONS").to_lowercase().as_str() {
                "full" => "full",
                "off" => "off",
                _ => "basic",
            }
            .into(),
            contact: ta_config::environment::var("VAPID_CONTACT")
                .unwrap_or_else(|_| "mailto:admin@example.com".into()),
            keys: (!keys.0.is_empty() && !keys.1.is_empty()).then_some(keys),
            configured,
            display: display_ids(&var("DISPLAY_CHAT_IDS")),
            origins: list("CORS_ORIGINS"),
            proxy_header: var("AUTH_PROXY_HEADER"),
            lifetime: Duration::from_secs(
                var("AUTH_SESSION_DAYS")
                    .parse::<u64>()
                    .unwrap_or(30)
                    .saturating_mul(86400),
            ),
            connections: var("MAX_WS_CONNECTIONS").parse().unwrap_or(200),
            subscriptions: var("MAX_WS_SUBSCRIPTIONS_PER_CONNECTION")
                .parse()
                .unwrap_or(16),
        }
    }
}

// The configured DISPLAY_CHAT_IDS in order, as the access layer reads them,
// so both share one normalized filter. An unset or empty list shows every
// chat. A malformed list such as `7,typo` shows no chat until it is
// corrected: 9.x and the startup check refuse it, and treating it as unset
// would show every chat.
fn display_ids(raw: &str) -> Option<Vec<i64>> {
    let ids: Option<Vec<i64>> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().ok())
        .collect();
    match ids {
        Some(ids) if ids.is_empty() => None,
        Some(ids) => Some(ids),
        None => Some(Vec::new()),
    }
}

struct App {
    db: Database,
    settings: Settings,
    connections: Semaphore,
    feeds: feed::Feeds,
    push: push::Queue,
    signing: OnceCell<Option<vapid::Keys>>,
    // One outage meets every socket.
    check_failed: log::Seldom,
    read_failed: log::Seldom,
}

impl App {
    fn new(db: Database, settings: Settings) -> Arc<Self> {
        Arc::new(Self {
            db,
            connections: Semaphore::new(settings.connections.min(Semaphore::MAX_PERMITS)),
            settings,
            feeds: Default::default(),
            push: Default::default(),
            signing: OnceCell::new(),
            check_failed: Default::default(),
            read_failed: Default::default(),
        })
    }

    /// Say at the start which notifications the viewer sends.
    fn log_mode(&self) {
        match self.settings.mode.as_str() {
            "full" => ta_db::viewer_log::PUSH
                .info("Initializing Web Push notifications (PUSH_NOTIFICATIONS=full)"),
            mode => log::info(format_args!("Push notifications mode: {mode}")),
        }
    }
}

/// Construct the three push endpoints and the updates socket. Only push
/// configuration is public. In full mode the router starts a background
/// delivery task on the current Tokio runtime. Dropping the router and its
/// active connections releases the task.
///
/// Web Push is sent only for live `new_message` notifications. This router
/// has no notification receiver, so it stores subscriptions but sends no
/// pushes; `split_routes` connects the receiver.
///
/// Each chat feed watches the latest 256 messages and advances in pages
/// during bursts. Changes to older rows and intermediate states between
/// polls are outside the live window.
pub fn router(db: Database) -> axum::Router {
    let app = App::new(db, Settings::from_env());
    if app.settings.mode == "full" {
        push::start(&app);
    }
    routes(app)
}

fn routes(app: Arc<App>) -> Router {
    Router::new()
        .route("/api/push/config", get(push::config))
        .route("/api/push/subscribe", post(push::subscribe))
        .route("/api/push/unsubscribe", post(push::unsubscribe))
        .route("/ws/updates", get(socket::upgrade))
        .with_state(app)
}

/// Resolve the last fallible settings before consuming the clean-stop record.
pub struct Prepared {
    app: Arc<App>,
    enabled: bool,
}

pub async fn prepare(db: Database) -> Result<Prepared, String> {
    let app = App::new(db, Settings::from_env());
    app.log_mode();
    let enabled = ta_db::optional_viewer_startup("Viewer push keys unavailable", || app.try_keys())
        .await?
        .flatten()
        .is_some();
    Ok(Prepared { app, enabled })
}

/// Share one subscription registry with the authenticated socket routes and
/// the independently authenticated SQLite notification receiver. In full
/// mode each live `new_message` notification also queues one Web Push.
pub fn split_routes(
    Prepared { app, enabled }: Prepared,
    file: &std::path::Path,
) -> (Router, Router, bool, Updates, Delivery) {
    let task = if app.settings.mode == "full" {
        push::start(&app)
    } else {
        None
    };
    let updates = Updates(Arc::downgrade(&app));
    let delivery = Delivery {
        app: Arc::downgrade(&app),
        task,
    };
    (
        routes(app.clone()),
        bridge::routes(app, file),
        enabled,
        updates,
        delivery,
    )
}

/// The push delivery task of [split_routes], so that a clean stop can end it
/// before [clean_stop::record] runs.
pub struct Delivery {
    app: std::sync::Weak<App>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Delivery {
    /// Take no more notices, let the deliveries in flight finish, and wait
    /// for the task up to `within`. Returns whether it has ended.
    pub async fn stop(self, within: Duration) -> bool {
        if let Some(app) = self.app.upgrade() {
            app.push.stop.send_replace(true);
        }
        match self.task {
            None => true,
            Some(task) => matches!(tokio::time::timeout(within, task).await, Ok(Ok(()))),
        }
    }
}

/// Share the same scoped delivery path with local transcript callbacks.
pub struct Updates(std::sync::Weak<App>);

impl Updates {
    pub async fn transcript(
        &self,
        account: i64,
        chat: i64,
        message: Option<i64>,
        transcript: i64,
        status: &str,
    ) -> sqlx::Result<()> {
        let Some(app) = self.0.upgrade() else {
            return Ok(());
        };
        bridge::deliver(
            &app,
            serde_json::json!({
                "type":"transcript", "account_id":account, "chat_id":chat,
                "data":{"message_id":message, "transcript_id":transcript, "status":status}
            }),
        )
        .await
    }
}
