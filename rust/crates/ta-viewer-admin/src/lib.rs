//! Master-only administration for an archive viewer. The outer authentication
//! layer resolves the principal. Processes with a session cache or WebSockets
//! should also install an `Extension<Arc<dyn LiveSessions>>`.

use std::{collections::HashMap, net::SocketAddr, sync::Arc};

use axum::{
    Json, Router,
    extract::{ConnectInfo, FromRequestParts, Request},
    http::{StatusCode, request::Parts},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use chrono::{NaiveDateTime, SubsecRound};
use serde_json::{Value, json};
use ta_db::Database;
use ta_scope::Principal;

pub use sessions::{LiveSessions, Revocation};

// Both drivers accept $N placeholders. Dispatch at the pool so that a whole
// transaction stays on one connection and SQLx checks both sets of bind types.
macro_rules! with_pool {
    ($db:expr, $pool:ident, $body:expr) => {
        match &$db {
            Database::Sqlite($pool) => $body,
            Database::Postgres($pool) => $body,
        }
    };
}

// The audit insert, for either driver. Run it on a pool or inside the
// transaction whose change it records.
macro_rules! audit {
    ($admin:expr, $action:expr, $endpoint:expr) => {{
        fn clamp(s: &str, width: usize) -> String {
            s.chars().filter(|&c| c != '\0').take(width).collect()
        }
        sqlx::query(
            "INSERT INTO viewer_audit_log
            (username, role, action, endpoint, ip_address, created_at)
            VALUES ($1, 'master', $2, $3, $4, $5)",
        )
        .bind(clamp(&$admin.username, 255))
        .bind(clamp($action, 100))
        .bind(clamp($endpoint, 255))
        .bind($admin.ip.clone())
        .bind(ta_db::Stamp(now()))
    }};
}

mod grants;
mod overview;
mod sessions;
mod tokens;
mod viewers;

pub fn router(db: Database) -> Router {
    management_routes(db.clone()).merge(
        Router::new()
            .route("/api/admin/sessions/end-all", post(sessions::end_all))
            .route_layer(middleware::from_fn(require_master))
            .with_state(db),
    )
}

/// Use with the access router when it owns global session revocation.
pub fn management_routes(db: Database) -> Router {
    Router::new()
        .route(
            "/api/admin/viewers",
            get(viewers::list).post(viewers::create),
        )
        .route(
            "/api/admin/viewers/{viewer_id}",
            put(viewers::update).delete(viewers::delete),
        )
        .route("/api/admin/tokens", get(tokens::list).post(tokens::create))
        .route(
            "/api/admin/tokens/{token_id}",
            put(tokens::update).delete(tokens::delete),
        )
        .route("/api/admin/audit", get(overview::audit))
        .route("/api/admin/settings", get(overview::settings))
        .route("/api/admin/settings/{key}", put(overview::set_setting))
        .route("/api/admin/chats", get(overview::chats))
        .route_layer(middleware::from_fn(require_master))
        .with_state(db)
}

async fn require_master(req: Request, next: Next) -> Result<Response> {
    let user = req
        .extensions()
        .get::<Principal>()
        .ok_or_else(|| Error(StatusCode::UNAUTHORIZED, json!("Unauthorized")))?;
    if user.role != "master"
        || req
            .headers()
            .get_all("x-viewer-only")
            .iter()
            .any(|h| h.as_bytes().eq_ignore_ascii_case(b"true"))
    {
        return Err(forbidden());
    }
    Ok(next.run(req).await)
}

fn forbidden() -> Error {
    Error(StatusCode::FORBIDDEN, json!("Admin access required"))
}

// Only the picker can be filtered by account and ref. A principal with a
// restricted grant cannot administer archive-wide credentials or settings.
struct Admin {
    db: Database,
    username: String,
    ip: Option<String>,
    live: Option<Arc<dyn LiveSessions>>,
}

impl FromRequestParts<Database> for Admin {
    type Rejection = Error;
    async fn from_request_parts(parts: &mut Parts, db: &Database) -> Result<Self> {
        let user = parts.extensions.get::<Principal>().ok_or_else(forbidden)?;
        if user.scope.allowed_accounts().is_some() || user.scope.allowed_chat_refs().is_some() {
            return Err(forbidden());
        }
        Ok(Self {
            db: db.clone(),
            username: user.username.clone(),
            ip: parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0.ip().to_string()),
            live: parts.extensions.get::<Arc<dyn LiveSessions>>().cloned(),
        })
    }
}

impl Admin {
    async fn record(&self, action: &str, endpoint: &str) -> Result<()> {
        with_pool!(self.db, pool, {
            audit!(self, action, endpoint).execute(pool).await?;
        });
        Ok(())
    }
}

type Result<T = Json<Value>> = std::result::Result<T, Error>;
type Params = HashMap<String, String>;

struct Error(StatusCode, Value);

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"detail": self.1}))).into_response()
    }
}

impl From<sqlx::Error> for Error {
    fn from(err: sqlx::Error) -> Self {
        match err {
            sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed => Error(
                StatusCode::SERVICE_UNAVAILABLE,
                json!("Database temporarily unavailable"),
            ),
            _ => internal(),
        }
    }
}

fn internal() -> Error {
    Error(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!("Internal server error"),
    )
}

fn bad(detail: &str) -> Error {
    Error(StatusCode::BAD_REQUEST, json!(detail))
}

fn invalid(location: &str, name: &str, kind: &str, msg: &str) -> Error {
    Error(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!([{"loc":[location, name], "type":kind, "msg":msg}]),
    )
}

fn integer(raw: &str, location: &str, name: &str) -> Result<i64> {
    raw.trim().parse().map_err(|_| {
        Error(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!([{
                "type": "int_parsing",
                "loc": [location, name],
                "msg": "Input should be a valid integer, unable to parse string as an integer",
                "input": raw
            }]),
        )
    })
}

fn object(body: &[u8]) -> Result<Value> {
    serde_json::from_slice::<Value>(body)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| bad("Invalid JSON"))
}

fn now() -> NaiveDateTime {
    ta_clock::now().naive_utc().trunc_subsecs(6)
}

fn timestamp(dt: NaiveDateTime) -> String {
    let fmt = if dt.and_utc().timestamp_subsec_micros() == 0 {
        "%FT%T"
    } else {
        "%FT%T%.6f"
    };
    dt.format(fmt).to_string()
}
