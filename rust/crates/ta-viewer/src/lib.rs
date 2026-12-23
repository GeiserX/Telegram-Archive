//! Public presentation routes and common HTTP policy for Archive-TG.
pub use ta_viewer_export::APP_VERSION;

mod assets;
mod docs;
mod health;
mod policy;

use std::{path::PathBuf, sync::Arc};

use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, Uri, header},
    middleware,
    response::{Html, IntoResponse, Response},
    routing::{any, get},
};
use serde_json::json;
use tower_http::catch_panic::CatchPanicLayer;

mod server;
pub use health::DatabaseProbe;
pub use server::serve;

pub struct ViewerConfig {
    /// Directory containing templates/index.html and static/.
    pub web_dir: PathBuf,
    pub theme: String,
    pub background: String,
    pub open_file: bool,
    pub open_path: bool,
    pub cors_origins: String,
    pub database: Option<DatabaseProbe>,
}

// Wheels place the binary under telegram_archive/_bin. Resolve the bundled
// assets here so the normal environment and --env-file precedence still apply.
fn default_web_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|path| {
            let bin = path.parent()?;
            if bin.file_name()? != "_bin" {
                return None;
            }
            Some(bin.parent()?.join("web"))
        })
        .filter(|root| root.join("templates/index.html").is_file())
        .unwrap_or_else(|| PathBuf::from("telegram_archive/web"))
}

impl ViewerConfig {
    pub fn new(web_dir: impl Into<PathBuf>) -> Self {
        Self {
            web_dir: web_dir.into(),
            theme: String::new(),
            background: String::new(),
            open_file: false,
            open_path: false,
            cors_origins: "*".into(),
            database: None,
        }
    }

    pub fn from_env() -> Result<Self, &'static str> {
        let mut config = Self::new(
            ta_config::environment::var_os("VIEWER_WEB_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(default_web_dir),
        );
        config.theme = ta_config::environment::var("VIEWER_DEFAULT_THEME").unwrap_or_default();
        config.background =
            ta_config::environment::var("VIEWER_CHAT_BACKGROUND").unwrap_or_default();
        config.open_file =
            ta_config::environment::var("MEDIA_OPEN_CMD").is_ok_and(|s| !s.trim().is_empty());
        config.open_path =
            ta_config::environment::var("MEDIA_OPEN_PATH_CMD").is_ok_and(|s| !s.trim().is_empty());
        config.cors_origins =
            ta_config::environment::var("CORS_ORIGINS").unwrap_or_else(|_| "*".into());
        config.database = DatabaseProbe::from_env()?;
        Ok(config)
    }
}

type Shared = Arc<ViewerConfig>;

/// Install application routes before applying the common CORS, error and header layers.
/// The caller is responsible for access control on its own routes.
pub fn router(config: ViewerConfig, routes: Router) -> Router {
    let cors = policy::Cors::new(&config.cors_origins);
    let mut shell = Router::new()
        .route("/", get(index).head(get_only).fallback(get_only))
        .route(
            "/sw.js",
            get(assets::worker).head(get_only).fallback(get_only),
        )
        .route(
            "/api/health",
            get(health::check).head(get_only).fallback(get_only),
        )
        .merge(docs::routes());
    if config.web_dir.join("static").is_dir() {
        shell = shell
            .route("/static", any(redirect))
            .route("/static/", get(not_found).fallback(get_head_only))
            .route("/static/{*path}", get(assets::file).fallback(get_head_only));
    }
    for path in [
        "/api/health/",
        "/sw.js/",
        "/docs/",
        "/docs/oauth2-redirect/",
        "/openapi.json/",
        "/redoc/",
    ] {
        shell = shell.route(path, any(redirect));
    }
    let application = shell
        .with_state(Arc::new(config))
        .merge(routes)
        .route_layer(middleware::from_fn(policy::record_matched_path))
        .fallback(slash_redirect)
        .method_not_allowed_fallback(method_not_allowed);
    // Preflight must run before method dispatch so Axum does not add an Allow header.
    // The v10 shape layer and CatchPanicLayer sit inside CORS so caught panics still
    // receive CORS and security headers.
    ta_viewer_shape::wrap(application)
        .layer(CatchPanicLayer::custom(|_| {
            ViewerError::internal("panic").into_response()
        }))
        .layer(middleware::from_fn_with_state(cors, policy::apply))
}

/// As in 9.x, a documented path with slashes at its end leads to the path
/// without them, for every method and before the login check. Any other path
/// stays 404: `//other.host/` must never become a Location.
async fn slash_redirect(uri: Uri) -> Response {
    let path = uri.path().trim_end_matches('/');
    let known = docs::paths().iter().any(|known| {
        known.split('/').count() == path.split('/').count()
            && known
                .split('/')
                .zip(path.split('/'))
                .all(|(known, part)| known == part || known.starts_with('{') && !part.is_empty())
    });
    if path == uri.path() || !known {
        return not_found().await;
    }
    let query = uri.query().map_or(String::new(), |q| format!("?{q}"));
    (
        StatusCode::TEMPORARY_REDIRECT,
        [(header::LOCATION, format!("{path}{query}"))],
    )
        .into_response()
}

async fn redirect(uri: Uri) -> Response {
    let mut location = uri
        .path()
        .strip_suffix('/')
        .unwrap_or("/static/")
        .to_owned();
    if let Some(query) = uri.query() {
        location.push('?');
        location.push_str(query);
    }
    (
        StatusCode::TEMPORARY_REDIRECT,
        [(header::LOCATION, location)],
    )
        .into_response()
}

async fn index(State(config): State<Shared>) -> Result<Response, ViewerError> {
    let template = tokio::fs::read_to_string(config.web_dir.join("templates/index.html"))
        .await
        .map_err(|err| ViewerError::internal(format!("IoError ({:?})", err.kind())))?;
    let theme = config.theme.trim().to_lowercase();
    let theme = if (3..=16).contains(&theme.len()) && theme.bytes().all(|b| b.is_ascii_lowercase())
    {
        &theme
    } else {
        ""
    };
    let capabilities = format!(
        r#"{{"file": {}, "path": {}}}"#,
        config.open_file, config.open_path
    );
    let html = template
        .replace("__VIEWER_DEFAULT_THEME__", theme)
        .replace(
            "__VIEWER_CHAT_BACKGROUND__",
            &background_css(&config.background),
        )
        .replace("__VIEWER_MEDIA_OPEN__", &capabilities);
    Ok((
        [(header::CACHE_CONTROL, "no-store, no-cache, must-revalidate")],
        Html(html),
    )
        .into_response())
}

/// The file name of the chat background, if the value is a plain name.
fn background_name(value: &str) -> Option<&str> {
    let name = value.trim();
    let plain = name.len() <= 128
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    plain.then_some(name)
}

/// Say at the start why the chat background will not show.
fn check_background(config: &ViewerConfig) {
    if config.background.trim().is_empty() {
        return;
    }
    let Some(name) = background_name(&config.background) else {
        ta_db::viewer_log::warn("VIEWER_CHAT_BACKGROUND is not a plain file name and was ignored");
        return;
    };
    if !config.web_dir.join("static").join(name).is_file() {
        ta_db::viewer_log::warn(
            "VIEWER_CHAT_BACKGROUND names a file the viewer cannot see; mount it into the container's static directory (see docker-compose.yml)",
        );
    }
}

/// Say at the start which DISPLAY_CHAT_IDS the archive does not hold as written.
async fn check_display_ids(db: &ta_db::Database, ids: &[i64]) {
    let [channels, groups, missing] = match ta_db::check_display_chat_ids(db, ids).await {
        Ok(counts) => counts,
        Err(e) => {
            ta_db::viewer_log::warn(format_args!(
                "DISPLAY_CHAT_IDS could not be checked ({})",
                ta_db::describe_sqlx_error(&e)
            ));
            return;
        }
    };
    // 9.x counts a basic group as not found. This viewer finds it, so the line
    // names the form that the archive has.
    for (corrected, form) in [
        (channels, "marked (channel/supergroup)"),
        (groups, "negative (basic group)"),
    ] {
        if corrected > 0 {
            let entries = if corrected == 1 { "entry" } else { "entries" };
            ta_db::viewer_log::warn(format_args!(
                "DISPLAY_CHAT_IDS: auto-corrected {corrected} positive {entries} to {form} format"
            ));
        }
    }
    if missing > 0 {
        ta_db::viewer_log::warn(format_args!(
            "DISPLAY_CHAT_IDS: {missing} configured chat(s) not found in the database; verify the DISPLAY_CHAT_IDS setting"
        ));
    }
}

fn background_css(value: &str) -> String {
    let Some(name) = background_name(value) else {
        return String::new();
    };
    format!(
        "--viewer-chat-background: url('/static/{name}'); \
        --viewer-chat-tint: linear-gradient(rgb(var(--tg-n950) / 0.55), rgb(var(--tg-n950) / 0.55)); \
        --tg-wall-pattern: none; --tg-wall-gradient: none; \
        --tg-service-bg: rgb(var(--tg-sidebar)); --tg-service-fg: rgb(var(--tg-text)); \
        --tg-float-pill-bg: rgb(var(--tg-sidebar));"
    )
}

fn detail(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"detail": message}))).into_response()
}

async fn not_found() -> Response {
    detail(StatusCode::NOT_FOUND, "Not Found")
}

async fn method_not_allowed() -> Response {
    detail(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed")
}

async fn get_only() -> Response {
    ([(header::ALLOW, "GET")], method_not_allowed().await).into_response()
}

async fn get_head_only() -> Response {
    ([(header::ALLOW, "GET, HEAD")], method_not_allowed().await).into_response()
}

/// Errors safe to return from integrated handlers. Keep concrete URLs and causes private.
#[derive(Debug)]
pub enum ViewerError {
    Internal,
    InternalWithCause(String),
    DatabaseUnavailable,
}

impl ViewerError {
    /// Construct an internal server error with a redacted cause for server logs.
    pub fn internal(cause: impl Into<String>) -> Self {
        Self::InternalWithCause(cause.into())
    }
}

impl IntoResponse for ViewerError {
    fn into_response(self) -> Response {
        match self {
            Self::Internal => detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"),
            Self::InternalWithCause(cause) => {
                let mut resp = detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
                resp.extensions_mut().insert(ta_db::ErrorCause(cause));
                resp
            }
            Self::DatabaseUnavailable => detail(
                StatusCode::SERVICE_UNAVAILABLE,
                "Database temporarily unavailable",
            ),
        }
    }
}

#[cfg(test)]
mod start_tests {
    use super::*;
    use ta_db::viewer_log::capture;

    /// web/main.py: the background is checked at the start, not on a page.
    #[tokio::test]
    async fn an_unusable_chat_background_is_one_line_without_its_name() {
        let web = tempfile::tempdir().unwrap();
        std::fs::create_dir(web.path().join("static")).unwrap();
        std::fs::write(web.path().join("static/room.jpg"), b"").unwrap();
        let mut config = ViewerConfig::new(web.path());
        for (value, expected) in [
            ("", None),
            (" ", None),
            ("room.jpg", None),
            (
                "../secret.jpg",
                Some("WARNING - VIEWER_CHAT_BACKGROUND is not a plain file name and was ignored"),
            ),
            (
                "secret.jpg",
                Some(
                    "WARNING - VIEWER_CHAT_BACKGROUND names a file the viewer cannot see; mount it into the container's static directory (see docker-compose.yml)",
                ),
            ),
        ] {
            config.background = value.into();
            let lines = capture(|| async { check_background(&config) }).await;
            assert_eq!(lines, Vec::from_iter(expected), "{value}");
        }
    }

    /// web/main.py: how many ids were corrected and how many are missing.
    #[tokio::test]
    async fn display_ids_that_the_archive_lacks_are_counted_and_not_named() {
        let db = ta_db::Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let ta_db::Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::raw_sql(
            "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
             VALUES(1,7,'one','private',0),(1,-1000000000009,'two','channel',0),(1,-912,'three','group',0),(1,-913,'four','group',0)",
        )
        .execute(pool)
        .await
        .unwrap();
        let check = async |ids: &[i64]| capture(|| check_display_ids(&db, ids)).await;
        assert_eq!(check(&[7, -1000000000009]).await, Vec::<String>::new());
        assert_eq!(
            check(&[7, 9, 12345, 12346]).await,
            [
                "WARNING - DISPLAY_CHAT_IDS: auto-corrected 1 positive entry to marked (channel/supergroup) format",
                "WARNING - DISPLAY_CHAT_IDS: 2 configured chat(s) not found in the database; verify the DISPLAY_CHAT_IDS setting",
            ]
        );
        // A basic group is no channel, and the viewer does find it.
        assert_eq!(
            check(&[912]).await,
            [
                "WARNING - DISPLAY_CHAT_IDS: auto-corrected 1 positive entry to negative (basic group) format"
            ]
        );
        assert_eq!(
            check(&[912, 913, 9]).await,
            [
                "WARNING - DISPLAY_CHAT_IDS: auto-corrected 1 positive entry to marked (channel/supergroup) format",
                "WARNING - DISPLAY_CHAT_IDS: auto-corrected 2 positive entries to negative (basic group) format",
            ]
        );
        // A channel that lacks only its minus sign is still a channel.
        assert_eq!(
            check(&[1000000000009]).await,
            [
                "WARNING - DISPLAY_CHAT_IDS: auto-corrected 1 positive entry to marked (channel/supergroup) format"
            ]
        );
        db.close().await;
        // No setting: the database is not asked.
        assert_eq!(check(&[]).await, Vec::<String>::new());
        let lines = check(&[7]).await;
        assert_eq!(lines.len(), 1, "{lines:?}");
        let start = "WARNING - DISPLAY_CHAT_IDS could not be checked (";
        assert!(lines[0].starts_with(start), "{lines:?}");
    }
}
