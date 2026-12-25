//! Viewer transcript endpoints. Mount [router] behind the viewer's principal
//! middleware and [public_router] independently. Neither contacts a provider.
//!
//! Protected requests require an `Extension<ta_scope::Principal>`. The reserved
//! anonymous viewer is identified by username `anonymous` and role `viewer`.
//! Supply `ConnectInfo<SocketAddr>` to distinguish anonymous clients and
//! [VerifiedSession] to distinguish a user's validated login sessions. With
//! just a principal, authenticated requests share the username's quota.

mod callback;
mod db;
mod queue;
mod record;

use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use std::sync::Arc;
use ta_db::Database;
use ta_scope::Principal;
use tokio::sync::Mutex;

pub use callback::TranscriptChange;
pub use queue::VerifiedSession;

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
struct Error {
    status: StatusCode,
    detail: String,
    retry_after: Option<u64>,
    cause: Option<String>,
}

impl Error {
    fn new(status: StatusCode, detail: &str) -> Self {
        Self {
            status,
            detail: detail.to_owned(),
            retry_after: None,
            cause: None,
        }
    }

    fn with_retry(status: StatusCode, detail: String, retry_after: Option<u64>) -> Self {
        Self {
            status,
            detail,
            retry_after,
            cause: None,
        }
    }

    fn file() -> Self {
        Self::new(StatusCode::NOT_FOUND, "File not found")
    }
}

impl From<sqlx::Error> for Error {
    fn from(err: sqlx::Error) -> Self {
        let cause = Some(ta_db::describe_sqlx_error(&err));
        if ta_db::is_unavailable_sqlx_error(&err) {
            Self {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail: "Database temporarily unavailable".into(),
                retry_after: None,
                cause,
            }
        } else {
            Self {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                detail: "Internal server error".into(),
                retry_after: None,
                cause,
            }
        }
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let mut response = (self.status, Json(json!({"detail": self.detail}))).into_response();
        if let Some(seconds) = self.retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, seconds.into());
        }
        if let Some(cause) = self.cause {
            response.extensions_mut().insert(ta_db::ErrorCause(cause));
        }
        response
    }
}

struct Settings {
    enabled: bool,
    configured: bool,
    max_open: i64,
    rate_limit: usize,
    trust_proxy: bool,
}

fn setting(key: &str) -> String {
    ta_config::environment::var(key)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

// Python int() syntax: an optional sign, digits, single underscores
// between digits, surrounding whitespace.
fn integer(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    let bytes = raw.as_bytes();
    let grouped = raw.match_indices('_').all(|(i, _)| {
        i > 0 && bytes[i - 1].is_ascii_digit() && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)
    });
    grouped.then(|| raw.replace('_', "").parse().ok())?
}

impl Settings {
    /// When the raw TRANSCRIPTION_ENABLED flag is on, a limit that is not an
    /// integer stops startup, as in 9.x, even if a bad URL turns
    /// transcription off later. Unset or blank keeps the default.
    fn read(get: impl Fn(&str) -> String) -> std::result::Result<Self, String> {
        let url = get("TRANSCRIPTION_URL");
        let valid_url = url::Url::parse(&url)
            .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some());
        let flag = matches!(
            get("TRANSCRIPTION_ENABLED").to_ascii_lowercase().as_str(),
            "" | "true" | "1" | "on" | "yes"
        );
        let enabled = flag && (url.is_empty() || valid_url);
        let limit = |key: &str, default: i64| -> std::result::Result<i64, String> {
            let raw = get(key);
            if !flag || raw.trim().is_empty() {
                return Ok(default);
            }
            integer(&raw)
                .map(|v| v.max(0))
                .ok_or_else(|| format!("{key} must be an integer"))
        };
        Ok(Self {
            enabled,
            configured: enabled && valid_url,
            max_open: limit("TRANSCRIPTION_ASK_MAX_OPEN", 50)?,
            rate_limit: limit("TRANSCRIPTION_ASK_RATE_LIMIT", 30)? as usize,
            trust_proxy: get("TRUST_PROXY_HEADERS").eq_ignore_ascii_case("true"),
        })
    }
}

struct Viewer {
    db: Database,
    settings: Settings,
    asks: Mutex<queue::Presses>,
}

/// All five protected operations share one rate limiter.
/// Fails when a transcription setting is invalid; the caller must not start.
pub fn router(db: Database) -> std::result::Result<Router, String> {
    Ok(protected(db, Settings::read(setting)?))
}

fn protected(db: Database, settings: Settings) -> Router {
    Router::new()
        .route("/api/transcription/status", get(status))
        .route(
            "/api/media/{media_id}/transcripts",
            get(storage).post(storage),
        )
        .route(
            "/api/chats/{chat_ref}/media/{media_key}/transcripts",
            get(chat).post(chat),
        )
        .with_state(Arc::new(Viewer {
            db,
            settings,
            asks: Mutex::default(),
        }))
}

/// Only mounts the callback when enabled and a verification key is configured.
/// Attach a broadcast sender of [TranscriptChange] as an Axum extension to
/// forward committed changes to the viewer's realtime dispatcher.
pub fn public_router(db: Database) -> std::result::Result<Router, String> {
    Ok(callback::routes(
        db,
        Settings::read(setting)?.enabled,
        &setting("TRANSCRIPTION_WEBHOOK_SECRET"),
    ))
}

fn principal(request: &Request) -> Result<&Principal> {
    request
        .extensions()
        .get()
        .ok_or_else(|| Error::new(StatusCode::UNAUTHORIZED, "Unauthorized"))
}

fn check_access(viewer: &Viewer, user: &Principal, ask: bool) -> Result<()> {
    if user.no_download {
        return Err(Error::new(
            StatusCode::FORBIDDEN,
            "Downloads disabled for this account",
        ));
    }
    if ask && !viewer.settings.enabled {
        return Err(Error::new(StatusCode::CONFLICT, "Transcription is off"));
    }
    Ok(())
}

async fn status(State(viewer): State<Arc<Viewer>>, request: Request) -> Result<Json<Value>> {
    principal(&request)?;
    let configured = viewer.settings.configured;
    let server = if configured {
        db::server(&viewer.db).await.unwrap_or_default()
    } else {
        db::Server::default()
    };
    Ok(Json(json!({
        "enabled": viewer.settings.enabled, "configured": configured,
        "server_name": server.name, "server_version": server.version
    })))
}

async fn storage(
    State(viewer): State<Arc<Viewer>>,
    Path(id): Path<String>,
    request: Request,
) -> Result<Json<Value>> {
    let user = principal(&request)?;
    let ask = request.method() == Method::POST;
    check_access(&viewer, user, ask)?;
    let visible = db::visible_media(&viewer.db, &id, &user.scope).await?;
    let first = visible
        .first()
        .ok_or_else(|| Error::new(StatusCode::NOT_FOUND, "Media not found"))?;
    if ask {
        let client = queue::Client::resolve(&request, user, viewer.settings.trust_proxy);
        return Ok(Json(viewer.ask(first, user, client).await?.payload(false)));
    }
    let mut rows = Vec::new();
    for media in visible {
        rows.extend(db::records(&viewer.db, &media, false).await?);
    }
    rows.sort_unstable_by_key(|row| std::cmp::Reverse(row.id));
    Ok(Json(Value::Array(
        rows.into_iter().map(|r| r.payload(false)).collect(),
    )))
}

async fn chat(
    State(viewer): State<Arc<Viewer>>,
    Path((reference, key)): Path<(String, String)>,
    request: Request,
) -> Result<Json<Value>> {
    let user = principal(&request)?;
    let ask = request.method() == Method::POST;
    let (account, chat) = db::resolve_chat(&viewer.db, &reference, &user.scope).await?;
    check_access(&viewer, user, ask)?;
    let media = db::chat_media(&viewer.db, account, chat, &key, ask).await?;
    if ask {
        let client = queue::Client::resolve(&request, user, viewer.settings.trust_proxy);
        return Ok(Json(viewer.ask(&media, user, client).await?.payload(true)));
    }
    let rows = db::records(&viewer.db, &media, true).await?;
    Ok(Json(Value::Array(
        rows.into_iter().map(|r| r.payload(true)).collect(),
    )))
}

#[cfg(test)]
mod tests;
