use std::{path::PathBuf, time::Duration};

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;
use sqlx::{
    PgPool, SqlitePool,
    postgres::{PgConnectOptions, PgPoolOptions},
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
};

use crate::Shared;

const TIMEOUT: Duration = Duration::from_secs(5);
const COUNT: &str = "SELECT COUNT(id) FROM chats";

/// Reuse an archive pool, or open a lazy pool solely for the public health probe.
pub enum DatabaseProbe {
    Sqlite(SqlitePool),
    Postgres(PgPool),
}

impl DatabaseProbe {
    fn from_sqlite(options: SqliteConnectOptions) -> Self {
        Self::Sqlite(
            SqlitePoolOptions::new()
                .max_connections(1)
                .acquire_timeout(TIMEOUT)
                .connect_lazy_with(options.create_if_missing(false).read_only(true)),
        )
    }

    pub fn sqlite(path: impl Into<PathBuf>) -> Self {
        Self::from_sqlite(SqliteConnectOptions::new().filename(path.into()))
    }

    fn postgres(options: PgConnectOptions) -> Self {
        Self::Postgres(
            PgPoolOptions::new()
                .max_connections(1)
                .acquire_timeout(TIMEOUT)
                .connect_lazy_with(options),
        )
    }

    /// Accept SQLAlchemy URLs, where three slashes precede a relative SQLite path.
    pub fn from_url(url: &str) -> Result<Self, &'static str> {
        const INVALID: &str = "Invalid DATABASE_URL (percent-encode @ / ? # in the password)";
        if let Some((scheme, rest)) = url.split_once(':')
            && matches!(scheme, "sqlite" | "sqlite+aiosqlite")
        {
            let target = rest
                .strip_prefix("///")
                .or_else(|| rest.strip_prefix("//"))
                .unwrap_or(rest);
            if target.is_empty() {
                return Err(INVALID);
            }
            let options = format!("sqlite://{target}").parse().map_err(|_| INVALID)?;
            return Ok(Self::from_sqlite(options));
        }
        ta_db::postgres_options(url)
            .map(Self::postgres)
            .map_err(|_| INVALID)
    }

    pub(crate) fn from_env() -> Result<Option<Self>, &'static str> {
        if let Ok(url) = ta_config::environment::var("DATABASE_URL")
            && !url.trim().is_empty()
        {
            return Self::from_url(url.trim()).map(Some);
        }
        let setting = |key, default: &str| {
            ta_config::environment::var(key).unwrap_or_else(|_| default.into())
        };
        let backend = setting("DB_TYPE", "").to_lowercase();
        if matches!(backend.as_str(), "postgres" | "postgresql") {
            let port = setting("POSTGRES_PORT", "5432")
                .parse()
                .map_err(|_| "Invalid POSTGRES_PORT")?;
            let options = PgConnectOptions::new()
                .host(&setting("POSTGRES_HOST", "localhost"))
                .port(port)
                .username(&setting("POSTGRES_USER", "telegram"))
                .password(&setting("POSTGRES_PASSWORD", ""))
                .database(&setting("POSTGRES_DB", "telegram_backup"))
                .extra_float_digits(None);
            return Ok(Some(Self::postgres(options)));
        }
        let path = |key| {
            ta_config::environment::var_os(key)
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
        };
        let in_dir = |dir: PathBuf| dir.join("telegram_backup.db");
        let file = path("DATABASE_PATH")
            .or_else(|| path("DATABASE_DIR").map(in_dir))
            .or_else(|| path("DB_PATH"))
            .or_else(|| path("BACKUP_PATH").map(in_dir));
        Ok(file.map(Self::sqlite))
    }

    async fn count(&self) -> sqlx::Result<i64> {
        match self {
            Self::Sqlite(pool) => sqlx::query_scalar(COUNT).fetch_one(pool).await,
            Self::Postgres(pool) => sqlx::query_scalar(COUNT).fetch_one(pool).await,
        }
    }
}

pub(super) async fn check(State(config): State<Shared>) -> Response {
    let Some(probe) = &config.database else {
        return Json(json!({"status":"ok"})).into_response();
    };
    match tokio::time::timeout(TIMEOUT, probe.count()).await {
        Ok(Ok(_)) => Json(json!({"status":"ok","database":"connected"})).into_response(),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status":"degraded","database":"unreachable"})),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_database_url_includes_percent_encode_advice() {
        assert_eq!(
            DatabaseProbe::from_url("not-a-url").err(),
            Some("Invalid DATABASE_URL (percent-encode @ / ? # in the password)")
        );
    }
}
