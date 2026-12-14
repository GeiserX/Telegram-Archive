//! Public presentation routes and common HTTP policy for Telegram Archive.
mod assets;
mod docs;
mod health;
mod policy;

use std::{path::PathBuf, sync::Arc};

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, Uri, header, uri::Authority},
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
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed);
    // Preflight must run before method dispatch so Axum does not add an Allow header.
    // The v10 shape layer sits inside CORS so it sees the handler's own response.
    Router::new()
        .fallback_service(application)
        .layer(middleware::from_fn(ta_viewer_shape::layer))
        .layer(middleware::from_fn_with_state(cors, policy::apply))
        .layer(CatchPanicLayer::custom(|_| {
            ViewerError::Internal.into_response()
        }))
}

async fn redirect(uri: Uri, headers: HeaderMap) -> Response {
    let path = uri.path().strip_suffix('/').unwrap_or("/static/");
    let mut location = String::new();
    if let Some(host) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<Authority>().ok())
        .filter(|v| !v.as_str().contains('@'))
    {
        location = format!("{}://{host}", uri.scheme_str().unwrap_or("http"));
    }
    location.push_str(path);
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
        .map_err(|_| ViewerError::Internal)?;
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

fn background_css(value: &str) -> String {
    let name = value.trim();
    if name.len() > 128
        || !name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return String::new();
    }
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
    DatabaseUnavailable,
}

impl IntoResponse for ViewerError {
    fn into_response(self) -> Response {
        match self {
            Self::Internal => detail(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"),
            Self::DatabaseUnavailable => detail(
                StatusCode::SERVICE_UNAVAILABLE,
                "Database temporarily unavailable",
            ),
        }
    }
}
