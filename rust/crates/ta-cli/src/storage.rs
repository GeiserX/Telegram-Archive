// SPDX-License-Identifier: GPL-3.0-or-later
use std::path::PathBuf;
use ta_command::{Environment, Failure, HandlerResult};
use ta_db::Database;
use url::Url;

// Early maintenance commands must still honor the command's dotenv
// snapshot and --data-dir override, even before full configuration is valid.
pub enum Target {
    File(PathBuf),
    Url(String),
}

impl Target {
    pub fn resolve(env: &Environment) -> HandlerResult<Self> {
        let value = |key| env.get(key).filter(|s| !s.is_empty());
        if let Some(url) = value("DATABASE_URL") {
            return Ok(Self::Url(url.into()));
        }
        if matches!(
            env.get("DB_TYPE")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
            "postgres" | "postgresql"
        ) {
            let invalid = || Failure::failed("Invalid PostgreSQL settings.");
            let mut url = Url::parse("postgresql://localhost").map_err(|_| invalid())?;
            if let Some(host) = env.get("POSTGRES_HOST") {
                if host.starts_with('/') {
                    url.query_pairs_mut().append_pair("host", host);
                } else {
                    url.set_host(Some(host)).map_err(|_| invalid())?;
                }
            }
            let port = env
                .get("POSTGRES_PORT")
                .unwrap_or("5432")
                .parse()
                .map_err(|_| invalid())?;
            url.set_port(Some(port)).map_err(|_| invalid())?;
            url.set_username(env.get("POSTGRES_USER").unwrap_or("telegram"))
                .map_err(|_| invalid())?;
            url.set_password(env.get("POSTGRES_PASSWORD"))
                .map_err(|_| invalid())?;
            url.path_segments_mut()
                .map_err(|_| invalid())?
                .push(env.get("POSTGRES_DB").unwrap_or("telegram_backup"));
            return Ok(Self::Url(url.into()));
        }
        const FILE: &str = "telegram_backup.db";
        let Some(file) = value("DATABASE_PATH")
            .map(PathBuf::from)
            .or_else(|| value("DATABASE_DIR").map(|d| PathBuf::from(d).join(FILE)))
            .or_else(|| value("DB_PATH").map(PathBuf::from))
        else {
            let root = ta_config::backup_path(env.get("BACKUP_PATH"))
                .map_err(|_| Failure::failed("Invalid BACKUP_PATH."))?;
            return Ok(Self::File(root.join(FILE)));
        };
        Ok(Self::File(std::path::absolute(file)?))
    }

    pub fn merge_location(self) -> HandlerResult<String> {
        match self {
            Self::File(file) => file
                .into_os_string()
                .into_string()
                .map_err(|_| Failure::failed("Invalid archive path.")),
            // ta-merge accepts raw filenames and strips SQLite query strings.
            // Decode the same filename as ta-db and never drop a read-only flag.
            Self::Url(url) => match url.split_once(':') {
                Some(("sqlite" | "sqlite+aiosqlite", rest)) => {
                    let target = rest
                        .strip_prefix("///")
                        .or_else(|| rest.strip_prefix("//"))
                        .unwrap_or(rest);
                    let (path, query) = target.split_once('?').unwrap_or((target, ""));
                    if path.is_empty()
                        || path == ":memory:"
                        || url::form_urlencoded::parse(query.as_bytes())
                            .any(|(k, v)| k != "mode" || !matches!(v.as_ref(), "rw" | "rwc"))
                    {
                        return Err(Failure::failed(
                            "Merge requires a writable SQLite file without additional URL options.",
                        ));
                    }
                    let opts = path
                        .parse::<sqlx::sqlite::SqliteConnectOptions>()
                        .map_err(|_| Failure::failed("Invalid SQLite target."))?;
                    Self::File(std::path::absolute(opts.get_filename())?).merge_location()
                }
                Some((
                    "postgres" | "postgresql" | "postgresql+asyncpg" | "postgres+asyncpg",
                    rest,
                )) if rest.starts_with("//") => Ok(url),
                _ => Err(Failure::failed("Invalid merge target URL.")),
            },
        }
    }

    pub fn database_url(self) -> ta_db::Result<String> {
        match self {
            Self::Url(url) => Ok(url),
            Self::File(file) => ta_db::sqlite_url(&file),
        }
    }
    async fn open(self, timeout: f64) -> ta_db::Result<Database> {
        Database::connect_with_timeout(&self.database_url()?, timeout).await
    }
}

pub fn db_error(e: ta_db::Error) -> Failure {
    Failure::Failed(format!("Database error: {e}"))
}

pub async fn with_db<T>(
    env: &Environment,
    f: impl AsyncFnOnce(&Database) -> HandlerResult<T>,
) -> HandlerResult<T> {
    with_open_error(env, db_error, f).await
}

pub async fn with_open_error<T>(
    env: &Environment,
    on_error: fn(ta_db::Error) -> Failure,
    f: impl AsyncFnOnce(&Database) -> HandlerResult<T>,
) -> HandlerResult<T> {
    let timeout = env
        .get("DATABASE_TIMEOUT")
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(60.0);
    let db = Target::resolve(env)?
        .open(timeout)
        .await
        .map_err(on_error)?;
    let result = f(&db).await;
    db.close().await;
    result
}

// SQLx needs a concrete backend for each query. Keep SQL and bindings shared.
macro_rules! rows {
    ($db:expr, $method:ident, $sql:expr $(, $arg:expr)* $(,)?) => {
        match $db {
            ta_db::Database::Sqlite(pool) => sqlx::query_as($sql)$(.bind($arg))*.$method(pool).await,
            ta_db::Database::Postgres(pool) => sqlx::query_as($sql)$(.bind($arg))*.$method(pool).await,
        }
    };
}
pub(crate) use rows;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_preserves_sqlite_filename_and_rejects_read_only_target() {
        let target = Target::Url("sqlite+aiosqlite:///test%20archive.db?mode=rw".into());
        assert_eq!(
            PathBuf::from(target.merge_location().unwrap()),
            std::path::absolute("test archive.db").unwrap()
        );
        assert!(
            Target::Url("sqlite:///archive.db?mode=ro".into())
                .merge_location()
                .is_err()
        );
    }

    /// The archive file named by BACKUP_PATH must be the file SQLite opens.
    /// A file: URL turns C:\a into /C:/a, which Windows opens as C:\C:\a.
    /// The temporary directory is on a drive there, so this fails on Windows
    /// if database_url routes through Url::from_file_path.
    #[tokio::test]
    async fn sqlite_url_backup_path_opens_the_named_file() {
        let root = tempfile::tempdir().unwrap();
        let backup = root.path().join("data dir");
        std::fs::create_dir_all(&backup).unwrap();
        #[cfg(windows)]
        assert!(
            matches!(
                backup.components().next(),
                Some(std::path::Component::Prefix(_))
            ),
            "expected a Windows drive or prefix in {}",
            backup.display()
        );
        let env = Environment::from_map([("BACKUP_PATH", backup.to_str().unwrap())]);
        let db = Target::resolve(&env).unwrap().open(5.0).await.unwrap();
        let created = backup.join("telegram_backup.db").is_file();
        db.close().await;
        assert!(
            created,
            "SQLite did not create BACKUP_PATH/telegram_backup.db"
        );
    }

    #[test]
    fn postgres_settings_encode_components_and_unix_socket() {
        let env = Environment::from_map([
            ("DB_TYPE", "PostgreSQL"),
            ("POSTGRES_HOST", "/socket"),
            ("POSTGRES_USER", "a@b"),
            ("POSTGRES_PASSWORD", "a/b?c"),
            ("POSTGRES_DB", "name/part"),
        ]);
        let Target::Url(value) = Target::resolve(&env).unwrap() else {
            panic!()
        };
        let url = Url::parse(&value).unwrap();
        assert_eq!(url.username(), "a%40b");
        assert_eq!(url.password(), Some("a%2Fb%3Fc"));
        assert_eq!(url.path(), "/name%2Fpart");
        assert_eq!(url.query_pairs().next().unwrap().1, "/socket");
    }
}
