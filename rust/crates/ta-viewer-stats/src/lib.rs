//! Viewer-wide statistics and change feed. The host resolves authentication
//! into a Principal extension. Notification settings also support public access.
use axum::{
    Extension, Json, Router,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, NaiveDate, NaiveDateTime};
use serde_json::{Value, json};
use std::sync::Arc;
use ta_db::Database;
use ta_scope::{ChatScope, Principal};

// Keep the SQL and binds together, compiling the query for both drivers.
macro_rules! with_pool {
    ($db:expr, |$pool:ident| $query:expr) => {
        match $db {
            ta_db::Database::Sqlite($pool) => $query,
            ta_db::Database::Postgres($pool) => $query,
        }
    };
}

mod changes;
mod cursor;
mod settings;
mod stats;
mod status;

pub use stats::calculate_and_store_statistics;

/// Compute the first cache only. A populated archive may have a very large
/// media tree and must not be walked on every viewer restart. Both entries
/// must be present: a marker left without its cache (a cleanup or a partial
/// restore) would otherwise keep every total at zero until the daily job.
pub async fn initialize(db: &Database, storage: std::path::PathBuf) -> ta_db::Result<()> {
    let present: i64 = with_pool!(db, |pool| sqlx::query_scalar(
        "SELECT COUNT(*) FROM metadata WHERE key IN ('stats_calculated_at','cached_stats')
         AND value IS NOT NULL AND value<>''"
    )
    .fetch_one(pool)
    .await)?;
    if present < 2 {
        calculate_and_store_statistics(db, Some(storage)).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;

struct Viewer {
    db: Database,
    config: settings::Config,
    bytes: stats::SizeCache,
    cursor_key: tokio::sync::OnceCell<ring::aead::LessSafeKey>,
}

type Shared = Arc<Viewer>;
type User = Option<Extension<Principal>>;
type Result<T> = std::result::Result<T, Error>;

/// Mount after middleware that provides a resolved `Principal` on protected
/// routes. Allow anonymous requests through to `/api/notifications/settings`.
pub fn router(db: Database) -> Router {
    routes(
        db,
        settings::Config::load(|key| ta_config::environment::var(key).ok()),
    )
}

fn routes(db: Database, config: settings::Config) -> Router {
    Router::new()
        .route("/api/stats", get(stats::read))
        .route("/api/stats/refresh", post(stats::refresh))
        .route("/api/status", get(status::read))
        .route("/api/changes", get(changes::read))
        .route("/api/notifications/settings", get(settings::notifications))
        .with_state(Arc::new(Viewer {
            db,
            config,
            bytes: Default::default(),
            cursor_key: Default::default(),
        }))
}

/// The host can supply this extension when its Web Push manager is running.
#[derive(Clone, Copy)]
pub struct PushEnabled(pub bool);

fn user(principal: User) -> Result<Principal> {
    principal
        .map(|Extension(p)| p)
        .ok_or(Error(StatusCode::UNAUTHORIZED, "Unauthorized"))
}

fn master(principal: User, headers: &HeaderMap) -> Result<()> {
    if user(principal)?.role != "master"
        || headers
            .get_all("x-viewer-only")
            .iter()
            .any(|v| v.as_bytes().eq_ignore_ascii_case(b"true"))
    {
        return Err(Error(StatusCode::FORBIDDEN, "Admin access required"));
    }
    Ok(())
}

struct Error(StatusCode, &'static str);

const INTERNAL: Error = Error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        use sqlx::Error::*;
        match error {
            PoolClosed | PoolTimedOut | Io(_) | Tls(_) | WorkerCrashed => Self(
                StatusCode::SERVICE_UNAVAILABLE,
                "Database temporarily unavailable",
            ),
            _ => INTERNAL,
        }
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"detail": self.1}))).into_response()
    }
}

fn private(body: Value) -> Response {
    ([(header::CACHE_CONTROL, "private, no-store")], Json(body)).into_response()
}

fn parse_date(s: &str) -> Option<NaiveDateTime> {
    let s = s.replace(' ', "T");
    if let Ok(dt) = DateTime::parse_from_rfc3339(&s) {
        return Some(dt.naive_utc());
    }
    for format in ["%FT%H:%M%:z", "%FT%T%.f%z", "%FT%H:%M%z"] {
        if let Ok(dt) = DateTime::parse_from_str(&s, format) {
            return Some(dt.naive_utc());
        }
    }
    let s = s.strip_suffix('Z').unwrap_or(&s);
    NaiveDateTime::parse_from_str(s, "%FT%T%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%FT%H:%M"))
        .or_else(|_| NaiveDate::parse_from_str(s, "%F").map(|date| date.into()))
        .ok()
}

fn iso(date: NaiveDateTime) -> String {
    date.format(if date.and_utc().timestamp_subsec_micros() == 0 {
        "%FT%T"
    } else {
        "%FT%T%.6f"
    })
    .to_string()
}

// A null grant means unrestricted, an empty array selects nothing. Binding
// each grant once avoids driver parameter limits on large chat lists.
struct Grants([Option<String>; 3]);

impl Grants {
    fn new(scope: &ChatScope) -> Self {
        Self([
            scope.display_ids().map(|v| json!(v).to_string()),
            scope.allowed_accounts().map(|v| json!(v).to_string()),
            scope.allowed_chat_refs().map(|v| json!(v).to_string()),
        ])
    }
}

fn visible_sql(db: &Database) -> &'static str {
    match db {
        Database::Sqlite(_) => "SELECT * FROM chats
            WHERE ($1 IS NULL OR id IN (SELECT value FROM json_each($1)))
              AND ($2 IS NULL OR account_id IN (SELECT value FROM json_each($2)))
              AND ($3 IS NULL OR ref IN (SELECT value FROM json_each($3)))",
        Database::Postgres(_) => "SELECT * FROM chats
            WHERE ($1::text IS NULL OR id IN (SELECT json_array_elements_text($1::text::json)::bigint))
              AND ($2::text IS NULL OR account_id IN (SELECT json_array_elements_text($2::text::json)::bigint))
              AND ($3::text IS NULL OR ref IN (SELECT json_array_elements_text($3::text::json)))",
    }
}
