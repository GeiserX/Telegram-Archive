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
        .ok_or_else(|| Error::new(StatusCode::UNAUTHORIZED, json!("Unauthorized")))?;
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
    Error::new(StatusCode::FORBIDDEN, json!("Admin access required"))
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

struct Error {
    status: StatusCode,
    detail: Value,
    cause: Option<String>,
}

impl Error {
    fn new(status: StatusCode, detail: Value) -> Self {
        Self {
            status,
            detail,
            cause: None,
        }
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let mut resp = (self.status, Json(json!({"detail": self.detail}))).into_response();
        if let Some(cause) = self.cause {
            resp.extensions_mut().insert(ta_db::ErrorCause(cause));
        }
        resp
    }
}

impl From<sqlx::Error> for Error {
    fn from(err: sqlx::Error) -> Self {
        let cause = Some(ta_db::describe_sqlx_error(&err));
        if ta_db::is_unavailable_sqlx_error(&err) {
            Error {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail: json!("Database temporarily unavailable"),
                cause,
            }
        } else {
            Error {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                detail: json!("Internal server error"),
                cause,
            }
        }
    }
}

fn internal() -> Error {
    Error::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        json!("Internal server error"),
    )
}

fn bad(detail: &str) -> Error {
    Error::new(StatusCode::BAD_REQUEST, json!(detail))
}

fn invalid(location: &str, name: &str, kind: &str, msg: &str) -> Error {
    Error::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!([{"loc":[location, name], "type":kind, "msg":msg}]),
    )
}

fn integer(raw: &str, location: &str, name: &str) -> Result<i64> {
    raw.trim().parse().map_err(|_| {
        Error::new(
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
