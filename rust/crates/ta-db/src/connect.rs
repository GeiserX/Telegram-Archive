use crate::{Database, Error, Result, schema::Session};
use sqlx::{
    ConnectOptions,
    postgres::{PgConnectOptions, PgPoolOptions},
    sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteSynchronous},
};
use std::{str::FromStr, time::Duration};

fn busy_timeout(seconds: f64) -> Duration {
    let secs = if seconds.is_finite() && seconds > 0.0 {
        seconds
    } else {
        60.0
    };
    Duration::from_millis((secs * 1000.0).clamp(1.0, i32::MAX as f64) as u64)
}

/// Accept Python database URLs, including async driver names. In particular
/// sqlite:///name is relative and sqlite:////dir/name is absolute. For a
/// viewer that must never create a file, specify ?mode=ro.
pub async fn connect(url: &str) -> Result<Database> {
    let timeout = std::env::var("DATABASE_TIMEOUT").unwrap_or_default();
    with_timeout(url, timeout.trim().parse().unwrap_or(60.0)).await
}

pub(crate) async fn with_timeout(url: &str, timeout: f64) -> Result<Database> {
    let (scheme, rest) = url.split_once(':').ok_or(Error::InvalidUrl)?;
    let db = match scheme {
        "sqlite" | "sqlite+aiosqlite" => sqlite(rest, timeout).await,
        "postgres" | "postgresql" | "postgresql+asyncpg" | "postgres+asyncpg"
            if rest.starts_with("//") =>
        {
            let opts = PgConnectOptions::from_str(&format!("postgresql:{rest}"))
                .map_err(|_| Error::InvalidUrl)?
                .disable_statement_logging();
            PgPoolOptions::new()
                .max_connections(15)
                .connect_with(opts)
                .await
                .map(Database::Postgres)
                .map_err(|_| Error::Open)
        }
        _ => Err(Error::InvalidUrl),
    }?;
    match &db {
        Database::Sqlite(pool) => {
            Session::Sqlite(&mut *pool.acquire().await?)
                .check_revision()
                .await?
        }
        Database::Postgres(pool) => {
            Session::Postgres(&mut *pool.acquire().await?)
                .check_revision()
                .await?
        }
    }
    Ok(db)
}

async fn sqlite(rest: &str, timeout: f64) -> Result<Database> {
    let target = rest
        .strip_prefix("///")
        .or_else(|| rest.strip_prefix("//"))
        .unwrap_or(rest);
    let (path, params) = target.split_once('?').unwrap_or((target, ""));
    if path.is_empty() {
        return Err(Error::InvalidUrl);
    }
    let mut options = SqliteConnectOptions::from_str(target)
        .map_err(|_| Error::InvalidUrl)?
        .disable_statement_logging()
        .busy_timeout(busy_timeout(timeout))
        .synchronous(SqliteSynchronous::Normal)
        .pragma("cache_size", "-64000");
    // SQLx already implements explicit modes. Never override mode=rw/ro
    // with CREATE, even when the path or parameters are percent-encoded.
    let mut memory = path == ":memory:";
    let mut create = true;
    for (key, value) in url::form_urlencoded::parse(params.as_bytes()) {
        match key.as_ref() {
            "mode" => {
                memory |= value == "memory";
                create &= value == "rwc";
            }
            "immutable" if matches!(value.as_ref(), "1" | "true") => create = false,
            _ => {}
        }
    }
    if !memory {
        let filename = std::path::absolute(options.get_filename()).map_err(|_| Error::Open)?;
        options = options.filename(filename);
    }
    if !memory && create {
        if let Some(parent) = options.get_filename().parent() {
            std::fs::create_dir_all(parent).map_err(|_| Error::Open)?;
        }
        options = options.create_if_missing(true);
    }
    // Do not issue a persistent journal_mode change on an existing archive.
    let mut pool = SqlitePoolOptions::new();
    if memory {
        pool = pool
            .max_connections(1)
            .idle_timeout(None)
            .max_lifetime(None);
    }
    pool.connect_with(options)
        .await
        .map(Database::Sqlite)
        .map_err(|_| Error::Open)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_is_positive_and_fits_sqlite() {
        for raw in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
            assert_eq!(busy_timeout(raw), Duration::from_secs(60));
        }
        assert_eq!(busy_timeout(0.0001).as_millis(), 1);
        assert_eq!(busy_timeout(1e300).as_millis(), i32::MAX as u128);
    }
}
