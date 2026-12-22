//! Viewer-wide message and tag search. Authentication supplies the principal.

mod avatars;
mod global;
mod sql;
mod tags;
#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use chrono::{NaiveDateTime, Timelike};
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf};
use ta_db::Database;

pub fn router(db: Database) -> Router {
    let backup =
        ta_config::environment::var_os("BACKUP_PATH").unwrap_or_else(|| "/data/backups".into());
    routes(db, PathBuf::from(backup).join("media/avatars"))
}

/// Use the same media retry cap as the capture worker.
pub fn configured_router(db: Database, settings: &ta_config::Config) -> Router {
    routes(db, settings.media_path.join("avatars")).layer(axum::Extension(tags::AttemptCap(
        settings.media.max_media_download_attempts,
    )))
}

fn routes(db: Database, root: PathBuf) -> Router {
    Router::new()
        .route(
            "/api/search/messages",
            get(global::search)
                .head(no_head)
                .layer(axum::Extension(avatars::Avatars::new(root))),
        )
        .route("/api/tags/{tag}", get(tags::search).head(no_head))
        .with_state(db)
}

type Params = HashMap<String, String>;
type Reply = Result<Json<Value>, Error>;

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

    fn detail(status: StatusCode, detail: &'static str) -> Self {
        Self::new(status, json!(detail))
    }

    fn unauthorized() -> Self {
        Self::detail(StatusCode::UNAUTHORIZED, "Unauthorized")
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
    fn from(error: sqlx::Error) -> Self {
        let cause = Some(ta_db::describe_sqlx_error(&error));
        if ta_db::is_unavailable_sqlx_error(&error) {
            Self {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail: json!("Database temporarily unavailable"),
                cause,
            }
        } else {
            Self {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                detail: json!("Internal server error"),
                cause,
            }
        }
    }
}

struct Page {
    limit: usize,
    offset: usize,
}

impl Page {
    fn parse(
        params: &Params,
        default_limit: i64,
        max_limit: i64,
        max_offset: Option<i64>,
        mut errors: Vec<Value>,
    ) -> Result<Self, Error> {
        use ta_scope::query::number;
        let limit =
            number(params, "limit", Some(1), Some(max_limit), &mut errors).unwrap_or(default_limit);
        let offset = number(params, "offset", Some(0), max_offset, &mut errors).unwrap_or(0);
        if !errors.is_empty() {
            return Err(Error::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                Value::Array(errors),
            ));
        }
        Ok(Self {
            limit: limit as usize,
            offset: usize::try_from(offset).unwrap_or(usize::MAX),
        })
    }
}

async fn no_head() -> impl IntoResponse {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(axum::http::header::ALLOW, "GET")],
        Json(json!({"detail":"Method Not Allowed"})),
    )
}

// Python datetime.isoformat() emits all six fractional digits or none.
fn date(value: NaiveDateTime) -> String {
    let format = if value.nanosecond() == 0 {
        "%Y-%m-%dT%H:%M:%S"
    } else {
        "%Y-%m-%dT%H:%M:%S%.6f"
    };
    value.format(format).to_string()
}
