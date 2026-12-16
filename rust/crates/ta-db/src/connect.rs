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
    let timeout = ta_config::environment::var("DATABASE_TIMEOUT").unwrap_or_default();
    with_timeout(url, timeout.trim().parse().unwrap_or(60.0)).await
}

/// What [`with_timeout`] would open, parsed without opening anything.
pub(crate) enum Target<'a> {
    Sqlite(&'a str, Box<SqliteConnectOptions>),
    Postgres(Box<PgConnectOptions>),
}

pub(crate) fn target(url: &str) -> Result<Target<'_>> {
    let (scheme, rest) = url.split_once(':').ok_or(Error::InvalidUrl)?;
    match scheme {
        "sqlite" | "sqlite+aiosqlite" => {
            let target = sqlite_target(rest);
            let path = target.split_once('?').map_or(target, |(path, _)| path);
            if path.is_empty() {
                return Err(Error::InvalidUrl);
            }
            let options = SqliteConnectOptions::from_str(target).map_err(|_| Error::InvalidUrl)?;
            Ok(Target::Sqlite(target, Box::new(options)))
        }
        "postgres" | "postgresql" | "postgresql+asyncpg" | "postgres+asyncpg"
            if rest.starts_with("//") =>
        {
            Ok(Target::Postgres(Box::new(postgres_options(url)?)))
        }
        _ => Err(Error::InvalidUrl),
    }
}

pub(crate) async fn with_timeout(url: &str, timeout: f64) -> Result<Database> {
    let db = match target(url)? {
        Target::Sqlite(target, options) => sqlite(target, *options, timeout).await,
        Target::Postgres(opts) => {
            let opts = opts.disable_statement_logging();
            PgPoolOptions::new()
                .max_connections(15)
                .after_connect(|conn, _| {
                    Box::pin(async move {
                        sqlx::query("SET TIME ZONE 'UTC'").execute(conn).await?;
                        Ok(())
                    })
                })
                .connect_with(opts)
                .await
                .map(Database::Postgres)
                .map_err(|_| Error::Open)
        }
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

async fn sqlite(target: &str, options: SqliteConnectOptions, timeout: f64) -> Result<Database> {
    let (path, params) = target.split_once('?').unwrap_or((target, ""));
    let mut options = options
        .disable_statement_logging()
        .busy_timeout(busy_timeout(timeout))
        .synchronous(SqliteSynchronous::Normal)
        .pragma("cache_size", "-64000");
    let file = sqlite_file(&options)?;
    let memory = file.is_none();
    // SQLx already implements explicit modes. Never override mode=rw/ro
    // with CREATE, even when the path or parameters are percent-encoded.
    let mut create = true;
    for (key, value) in url::form_urlencoded::parse(params.as_bytes()) {
        match key.as_ref() {
            "mode" => create &= value == "rwc",
            "immutable" if matches!(value.as_ref(), "1" | "true") => create = false,
            _ => {}
        }
    }
    if let Some(file) = file {
        options = options.filename(file);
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
        .map_err(|error| Error::sqlite_error(error, Error::Open))
}

pub(crate) fn sqlite_target(rest: &str) -> &str {
    rest.strip_prefix("///")
        .or_else(|| rest.strip_prefix("//"))
        .unwrap_or(rest)
}

/// The file a SQLite target opens, as SQLx parsed it, or `None` for a memory
/// database. SQLx reads only a raw `:memory:` or `mode=memory` as memory and
/// percent-decodes any other name to a file, which `connect` makes absolute.
/// The `memdb` VFS keeps the data in memory whatever file it names.
pub(crate) fn sqlite_file(opts: &SqliteConnectOptions) -> Result<Option<std::path::PathBuf>> {
    // Render without the name: SQLx cannot render every file name as a URL.
    let memory = opts
        .clone()
        .filename("x")
        .to_url_lossy()
        .query_pairs()
        .any(|(key, value)| {
            (key == "mode" && value == "memory") || (key == "vfs" && value == "memdb")
        });
    if memory {
        return Ok(None);
    }
    std::path::absolute(opts.get_filename())
        .map(Some)
        .map_err(|_| Error::Open)
}

/// Report the Alembic stamp without creating a database or running the
/// startup migration. Never infer a stamp from an unstamped schema.
pub async fn read_stamp(url: &str) -> Result<Option<String>> {
    let seconds = ta_config::environment::var("DATABASE_TIMEOUT").unwrap_or_default();
    let limit = busy_timeout(seconds.trim().parse().unwrap_or(60.0));
    tokio::time::timeout(limit, read_stamp_inner(url, limit))
        .await
        .map_err(|_| Error::Open)?
}

async fn read_stamp_inner(url: &str, limit: Duration) -> Result<Option<String>> {
    match url.split_once(':') {
        Some(("sqlite" | "sqlite+aiosqlite", rest)) => {
            let opts = SqliteConnectOptions::from_str(sqlite_target(rest))
                .map_err(|_| Error::InvalidUrl)?;
            // A memory database has no stamp: never report its emptiness as
            // the state of the file it names. Read the file `connect` opens.
            let Some(file) = sqlite_file(&opts)? else {
                return Err(Error::InvalidUrl);
            };
            let opts = opts
                .filename(file)
                .disable_statement_logging()
                .busy_timeout(limit)
                .read_only(true)
                .create_if_missing(false);
            let target = opts.get_filename().display().to_string();
            let failed = |cause: String| Error::OpenAt {
                target: target.clone(),
                cause,
            };
            if !opts.get_filename().is_file() {
                return Err(failed("no such file".into()));
            }
            let mut conn = opts.connect().await.map_err(|e| failed(e.to_string()))?;
            // Read the header now, so a file that is not a database names
            // itself instead of failing later as an anonymous query error.
            sqlx::query("SELECT count(*) FROM main.sqlite_schema")
                .execute(&mut conn)
                .await
                .map_err(|e| failed(e.to_string()))?;
            Session::Sqlite(&mut conn).stamp().await
        }
        Some(("postgres" | "postgresql" | "postgresql+asyncpg" | "postgres+asyncpg", _)) => {
            let opts = postgres_options(url)?.disable_statement_logging();
            let failed = |e: sqlx::Error| Error::OpenAt {
                target: postgres_target(&opts),
                cause: e.to_string(),
            };
            let mut conn = opts.connect().await.map_err(failed)?;
            sqlx::query("SET default_transaction_read_only = on")
                .execute(&mut conn)
                .await
                .map_err(failed)?;
            Session::Postgres(&mut conn).stamp().await
        }
        _ => Err(Error::InvalidUrl),
    }
}

/// `user@host:port/db`, the parts of a PostgreSQL URL that are safe to show.
fn postgres_target(opts: &PgConnectOptions) -> String {
    format!(
        "{}@{}:{}/{}",
        opts.get_username(),
        opts.get_host(),
        opts.get_port(),
        opts.get_database().unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn distinguish_invalid_sqlite_from_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        let url = format!("sqlite:///{}?mode=rw", path.display());
        assert_eq!(connect(&url).await.unwrap_err(), Error::Open);
        std::fs::write(&path, b"invalid SQLite fixture").unwrap();
        assert_eq!(connect(&url).await.unwrap_err(), Error::NotDatabase);
        assert_eq!(std::fs::read(path).unwrap(), b"invalid SQLite fixture");
    }

    #[test]
    fn timeout_is_positive_and_fits_sqlite() {
        for raw in [f64::NAN, f64::INFINITY, 0.0, -1.0] {
            assert_eq!(busy_timeout(raw), Duration::from_secs(60));
        }
        assert_eq!(busy_timeout(0.0001).as_millis(), 1);
        assert_eq!(busy_timeout(1e300).as_millis(), i32::MAX as u128);
    }

    #[tokio::test]
    async fn read_stamp_reports_without_creating_or_guessing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("archive.db");
        let url = format!("sqlite:///{}", file.display());
        let Err(Error::OpenAt { target, cause }) = read_stamp(&url).await else {
            panic!("a missing file must name itself");
        };
        assert_eq!(
            (target.as_str(), cause.as_str()),
            (file.to_str().unwrap(), "no such file")
        );
        assert!(!file.exists(), "a status read must not create the database");
        assert!(matches!(
            read_stamp("mysql://example/db").await,
            Err(Error::InvalidUrl)
        ));
        let mut conn = SqliteConnectOptions::new()
            .filename(&file)
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        sqlx::query("CREATE TABLE chats (id INTEGER)")
            .execute(&mut conn)
            .await
            .unwrap();
        assert_eq!(read_stamp(&url).await.unwrap(), None);
        sqlx::query("CREATE TABLE alembic_version (version_num TEXT)")
            .execute(&mut conn)
            .await
            .unwrap();
        assert_eq!(read_stamp(&url).await.unwrap(), None);
        sqlx::query("INSERT INTO alembic_version VALUES ('001')")
            .execute(&mut conn)
            .await
            .unwrap();
        assert_eq!(read_stamp(&url).await.unwrap().as_deref(), Some("001"));
        assert_eq!(
            read_stamp(&format!("sqlite+aiosqlite:///{}", file.display()))
                .await
                .unwrap()
                .as_deref(),
            Some("001")
        );
        // A memory database would read as unstamped, whatever file it names.
        for memory in ["?mode=memory", "?cache=private&mode=memory", "?vfs=memdb"] {
            assert!(matches!(
                read_stamp(&format!("{url}{memory}")).await,
                Err(Error::InvalidUrl)
            ));
        }
        // SQLx reads only a raw `:memory:` as memory. An encoded one, or a
        // name that only starts with it, is a file in the working folder,
        // which the live connection opens: read that file.
        for (name, file) in [
            ("%3Amemory%3A", ":memory:"),
            (":memory:&x.db", ":memory:&x.db"),
        ] {
            let result = read_stamp(&format!("sqlite:///{name}")).await;
            assert!(
                matches!(&result, Err(Error::OpenAt { target, .. })
                    if std::path::Path::new(target).is_absolute() && target.ends_with(file)),
                "{name}: {result:?}"
            );
        }
        // Control: a file that only ends in `:memory:` is still a file.
        if cfg!(unix) {
            let named = dir.path().join(":memory:");
            assert!(matches!(
                read_stamp(&format!("sqlite:///{}", named.display())).await,
                Err(Error::OpenAt { .. })
            ));
        }
        // Control: an ordinary read-only file URL still reads the stamp.
        assert_eq!(
            read_stamp(&format!("{url}?mode=ro"))
                .await
                .unwrap()
                .as_deref(),
            Some("001")
        );
        assert!(matches!(
            read_stamp("sqlite::memory:").await,
            Err(Error::InvalidUrl)
        ));
        sqlx::query("INSERT INTO alembic_version VALUES ('002')")
            .execute(&mut conn)
            .await
            .unwrap();
        assert!(matches!(
            read_stamp(&url).await,
            Err(Error::UnknownRevision)
        ));
    }

    #[tokio::test]
    async fn read_stamp_names_the_file_and_the_driver_cause() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not-an-archive.db");
        std::fs::write(&file, vec![b'x'; 4096]).unwrap();
        let error = read_stamp(&format!("sqlite:///{}", file.display()))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(file.to_str().unwrap()), "{error}");
        assert!(error.contains("file is not a database"), "{error}");
    }

    #[tokio::test]
    async fn read_stamp_never_shows_a_postgres_password() {
        // Port 1 refuses at once, so the connect error is real and fast.
        let url = "postgresql://archive:pw-not-real@127.0.0.1:1/telegram";
        let error = read_stamp(url).await.unwrap_err();
        let text = format!("{error} {error:?}");
        assert!(!text.contains("pw-not-real"), "{text}");
        assert!(text.contains("archive@127.0.0.1:1/telegram"), "{text}");
    }
}
