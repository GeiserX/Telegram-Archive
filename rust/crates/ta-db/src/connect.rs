use crate::{Database, Error, Result, schema::Session};
use sqlx::{
    ConnectOptions, Connection,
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

/// Parse SQLAlchemy PostgreSQL URLs for both health probes and archive access.
pub fn postgres_options(url: &str) -> Result<PgConnectOptions> {
    let (scheme, rest) = url.split_once("://").ok_or(Error::InvalidUrl)?;
    if !matches!(
        scheme,
        "postgres" | "postgresql" | "postgresql+asyncpg" | "postgres+asyncpg"
    ) {
        return Err(Error::InvalidUrl);
    }
    // The URL crate rejects userinfo without a hostname. SQLAlchemy allows
    // this for Unix sockets. Only fill that syntactic gap if SQLx really
    // selected a socket, so a bad path cannot silently fall back to TCP.
    if let Some((authority, path)) = rest.split_once('/')
        && authority.ends_with('@')
        && !authority.contains(['?', '#'])
    {
        let opts = PgConnectOptions::from_str(&format!("postgresql://{authority}localhost/{path}"))
            .map_err(|_| Error::InvalidUrl)?;
        if opts.get_socket().is_none() {
            return Err(Error::InvalidUrl);
        }
        return Ok(opts);
    }
    PgConnectOptions::from_str(&format!("postgresql://{rest}")).map_err(|_| Error::InvalidUrl)
}

#[test]
fn sqlalchemy_socket_url_preserves_role_and_socket() {
    let opts =
        postgres_options("postgresql+asyncpg://test%20role@/archive?host=%2Ftmp%2Fpg").unwrap();
    assert_eq!(opts.get_username(), "test role");
    assert_eq!(opts.get_database(), Some("archive"));
    assert_eq!(opts.get_socket().unwrap(), std::path::Path::new("/tmp/pg"));
    assert!(postgres_options("postgresql://test@/archive").is_err());
    let opts = postgres_options("postgres://test@db.invalid:5433/other").unwrap();
    assert_eq!(opts.get_host(), "db.invalid");
    assert_eq!(opts.get_port(), 5433);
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
            let opts = postgres_options(url)?.disable_statement_logging();
            let target = postgres_target(&opts);
            let pool = PgPoolOptions::new()
                .max_connections(15)
                .after_connect(|conn, _| {
                    Box::pin(async move {
                        sqlx::query("SET TIME ZONE 'UTC'").execute(conn).await?;
                        Ok(())
                    })
                })
                .connect_with(opts.clone())
                .await
                .map(Database::Postgres);
            match pool {
                Ok(db) => Ok(db),
                // The pool retries a failed connection until its acquire
                // timeout and then reports only the timeout. One direct
                // attempt names the real cause: refused, wrong password, TLS.
                Err(sqlx::Error::PoolTimedOut) => {
                    let cause = match opts.connect().await {
                        Ok(conn) => {
                            let _ = conn.close().await;
                            sqlx_cause(&sqlx::Error::PoolTimedOut)
                        }
                        Err(error) => sqlx_cause(&error),
                    };
                    Err(open_failed(target, cause))
                }
                Err(error) => Err(open_failed(target, sqlx_cause(&error))),
            }
        }
        _ => Err(Error::InvalidUrl),
    }?;
    match &db {
        Database::Sqlite(pool) => {
            let mut conn = pool.acquire().await?;
            Session::Sqlite(&mut conn).check_revision().await?;
            // SQLx normally returns a dropped connection in a background task.
            // An immediate legacy upgrade could open a second connection and
            // contend with the revision reader for the exclusive WAL lock.
            conn.return_to_pool().await;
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
    let target = sqlite_target(rest);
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
        let filename = std::path::absolute(options.get_filename())
            .map_err(|error| open_failed(options.get_filename().display(), error))?;
        options = options.filename(filename);
    }
    if !memory && create {
        if let Some(parent) = options.get_filename().parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| open_failed(options.get_filename().display(), error))?;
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
    let target = options.get_filename().display().to_string();
    pool.connect_with(options)
        .await
        .map(Database::Sqlite)
        .map_err(|error| open_failed(target, sqlx_cause(&error)))
}

fn open_failed(target: impl ToString, cause: impl ToString) -> Error {
    Error::Open {
        target: target.to_string(),
        cause: cause.to_string(),
    }
}

/// The driver's own words. A database error keeps only its message, so no
/// error wrapper can echo connection details.
fn sqlx_cause(error: &sqlx::Error) -> String {
    match error {
        sqlx::Error::Database(e) => e.message().to_owned(),
        e => e.to_string(),
    }
}

/// Name a server without its password or query string.
fn postgres_target(opts: &PgConnectOptions) -> String {
    let host = match opts.get_socket() {
        Some(socket) => socket.display().to_string(),
        None => opts.get_host().to_owned(),
    };
    format!(
        "{}@{host}:{}/{}",
        opts.get_username(),
        opts.get_port(),
        opts.get_database().unwrap_or_default()
    )
}

pub(crate) fn sqlite_target(rest: &str) -> &str {
    rest.strip_prefix("///")
        .or_else(|| rest.strip_prefix("//"))
        .unwrap_or(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_sqlite_open_error_names_the_path_and_the_cause() {
        let dir = tempfile::tempdir().unwrap();
        // A directory cannot be opened as a database file.
        let path = dir.path().join("archive dir");
        std::fs::create_dir(&path).unwrap();
        let url = format!("{}?mode=rw", crate::sqlite_url(&path).unwrap());
        let message = connect(&url).await.unwrap_err().to_string();
        let shown = std::path::absolute(&path).unwrap();
        assert!(message.contains(&shown.display().to_string()), "{message}");
        assert!(
            message.contains("unable to open database file"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn a_postgres_open_error_never_shows_the_password() {
        // Port 1 refuses the connection without any server.
        let (user, secret, host) = ("archive", "pw-not-real", "127.0.0.1:1");
        let url = format!("postgresql://{user}:{secret}@{host}/archive?password={secret}");
        let message = connect(&url).await.unwrap_err().to_string();
        assert!(
            message.contains("archive@127.0.0.1:1/archive:"),
            "{message}"
        );
        assert!(!message.contains(secret), "{message}");
        assert!(message.contains("Connection refused"), "{message}");
    }

    #[test]
    fn timeout_is_positive_and_fits_sqlite() {
        for raw in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
            assert_eq!(busy_timeout(raw), Duration::from_secs(60));
        }
        assert_eq!(busy_timeout(0.0001).as_millis(), 1);
        assert_eq!(busy_timeout(1e300).as_millis(), i32::MAX as u128);
    }
}
