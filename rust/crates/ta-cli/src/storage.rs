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
        // The same file the viewer and 9.x open: a SQLite filename stays literal.
        if let Some(url) = value("DATABASE_URL") {
            return Ok(Self::Url(ta_db::literal_sqlite_name(url.into())));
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
        let url = match self {
            Self::Url(url) => url,
            Self::File(file) => ta_db::sqlite_url(&file)?,
        };
        Ok(url)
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

/// Backfills update the chat row. Other commands can still use data from a
/// legacy archive written with foreign keys off.
#[derive(Clone, Copy)]
pub enum ChatScope {
    Metadata,
    Media,
    Archive,
}

impl ChatScope {
    pub fn query(self) -> &'static str {
        // The chats primary key starts with account_id. Seek to each next
        // owner in that index, then probe the complete key. Even the accounts
        // table can be incomplete in a legacy archive.
        macro_rules! lookup {
            ($extra:literal) => {
                concat!(
                    "WITH RECURSIVE owners(owner) AS (
                         SELECT MIN(account_id) FROM chats
                         UNION ALL
                         SELECT (SELECT MIN(account_id) FROM chats WHERE account_id > owner)
                         FROM owners WHERE owner IS NOT NULL
                     )
                     SELECT CAST(1 AS BIGINT) AS found WHERE EXISTS (
                         SELECT 1 FROM owners WHERE (
                             SELECT 1 FROM chats WHERE account_id=owner AND id=$1
                         ) IS NOT NULL
                     )",
                    $extra
                )
            };
        }
        match self {
            Self::Metadata => lookup!(""),
            Self::Media => lookup!(" OR EXISTS (SELECT 1 FROM media WHERE chat_id=$1)"),
            Self::Archive => lookup!(
                " OR EXISTS (SELECT 1 FROM messages WHERE chat_id=$1)
                  OR EXISTS (SELECT 1 FROM media WHERE chat_id=$1)"
            ),
        }
    }
}

pub async fn chat_exists(db: &Database, id: i64, scope: ChatScope) -> HandlerResult<bool> {
    let query = scope.query();
    let found: Option<(i64,)> = rows!(db, fetch_optional, query, id)
        .map_err(|_| Failure::failed("Cannot look up chat."))?;
    Ok(found.is_some())
}

pub async fn require_chat(db: &Database, chat: Option<i64>, scope: ChatScope) -> HandlerResult {
    if let Some(id) = chat
        && !chat_exists(db, id, scope).await?
    {
        return Err(Failure::failed("Chat not found."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn retained_chat_probes_use_indexes_even_without_an_account_row() {
        use sqlx::{AssertSqlSafe, Row};
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(
            "CREATE TABLE chats(account_id INTEGER, id BIGINT, PRIMARY KEY(account_id,id));
             CREATE TABLE messages(chat_id BIGINT, id BIGINT);
             CREATE INDEX by_chat ON messages(chat_id,id);
             CREATE TABLE media(chat_id BIGINT, type TEXT);
             CREATE INDEX by_type ON media(chat_id,type);
             INSERT INTO chats VALUES (1,1),(9,7);",
        )
        .execute(&pool)
        .await
        .unwrap();
        let query = ChatScope::Archive.query();
        let plan = sqlx::query(AssertSqlSafe(format!("EXPLAIN QUERY PLAN {query}")))
            .bind(7_i64)
            .fetch_all(&pool)
            .await
            .unwrap();
        for row in plan {
            let detail: String = row.get("detail");
            for table in ["chats", "messages", "media"] {
                assert!(!detail.contains(&format!("SCAN {table}")), "{detail}");
            }
        }
        let db = Database::Sqlite(pool);
        assert!(chat_exists(&db, 7, ChatScope::Archive).await.unwrap());
        assert!(!chat_exists(&db, 8, ChatScope::Archive).await.unwrap());
    }

    /// 9.x read DATABASE_URL with SQLAlchemy, which keeps `%20` in a SQLite
    /// filename. The viewer does the same, so every command opens that file.
    #[test]
    fn merge_preserves_sqlite_filename_and_rejects_read_only_target() {
        let env = Environment::from_map([(
            "DATABASE_URL",
            "sqlite+aiosqlite:///test%20archive.db?mode=rw",
        )]);
        assert_eq!(
            PathBuf::from(Target::resolve(&env).unwrap().merge_location().unwrap()),
            std::path::absolute("test%20archive.db").unwrap()
        );
        let url = Target::resolve(&env).unwrap().database_url().unwrap();
        let opts = url
            .split_once(':')
            .unwrap()
            .1
            .trim_start_matches("///")
            .split_once('?')
            .unwrap()
            .0
            .parse::<sqlx::sqlite::SqliteConnectOptions>()
            .unwrap();
        assert_eq!(
            opts.get_filename(),
            std::path::Path::new("test%20archive.db")
        );
        assert!(
            Target::Url("sqlite:///archive.db?mode=ro".into())
                .merge_location()
                .is_err()
        );
    }

    /// The archive file named by BACKUP_PATH must be the file SQLite opens.
    /// A file: URL turns C:\a into /C:/a, which Windows opens as C:\C:\a.
    /// The temporary directory is on a drive there, so this fails on Windows.
    #[tokio::test]
    async fn sqlite_url_backup_path_opens_the_named_file() {
        let root = std::env::temp_dir().join(format!("ta-cli-path-{}", std::process::id()));
        let backup = root.join("data dir");
        std::fs::create_dir_all(&backup).unwrap();
        let env = Environment::from_map([("BACKUP_PATH", backup.to_str().unwrap())]);
        let opened = Target::resolve(&env).unwrap().open(5.0).await;
        let created = backup.join("telegram_backup.db").is_file();
        drop(opened);
        std::fs::remove_dir_all(&root).unwrap();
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
