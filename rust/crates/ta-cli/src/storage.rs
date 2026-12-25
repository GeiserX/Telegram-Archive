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
        let raw_db_type = env.get("DB_TYPE").unwrap_or_default();
        let db_type = raw_db_type.to_ascii_lowercase();
        if matches!(db_type.as_str(), "postgres" | "postgresql") {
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
        if !matches!(db_type.as_str(), "" | "sqlite") {
            return Err(Failure::Failed(format!(
                "Unsupported DB_TYPE '{raw_db_type}'. Set DB_TYPE to sqlite or postgresql, or set DATABASE_URL."
            )));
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

    pub fn safe_location(&self) -> String {
        match self {
            Self::File(file) => file
                .display()
                .to_string()
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect(),
            Self::Url(url) => ta_db::safe_database_location(url),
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
    let target = Target::resolve(env)?;
    let location = target.safe_location();
    let db = target.open(timeout).await.map_err(on_error)?;
    // ta_command raises LOG_LEVEL for a migration whose command names it again.
    if env.get("LOG_LEVEL") != Some("WARNING") {
        ta_say::say!(Info, "db.base", "Database: {location}");
    }
    let result = f(&db).await;
    // A stop drops a running backup. Its flag is cleared before the close. If
    // that hangs, the close would hang with it. The process can end without
    // the close: all other work is over, and what it committed is saved.
    if ta_backup::resets().await {
        db.close().await;
    }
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

    const STUCK: &str = "TA_STUCK_RESET_CHILD";

    /// What `schedule` does on a stop: it drops a running backup, closes the
    /// database and ends. Another connection holds the archive locked.
    /// With `goes_on` the process runs until the reset has failed.
    fn stop_while_locked(url: &str, goes_on: bool) {
        use std::time::{Duration, Instant};
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_secs(40));
            println!("the child hangs");
            std::process::exit(1);
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let timeout = if goes_on { "7" } else { "20" };
        let env = Environment::from_map([("DATABASE_URL", url), ("DATABASE_TIMEOUT", timeout)]);
        let root = tempfile::tempdir().unwrap();
        let (mut lite, mut postgres, mut stopped) = (None, None, None);
        let closed = runtime.block_on(with_db(&env, async |db| {
            db.migrate().await.unwrap();
            let archive =
                ta_backup::Archive::open(db.clone(), root.path().into(), 33, 1, "Synthetic");
            let now = chrono::Utc::now().naive_utc();
            let running = archive.await.unwrap().begin(now).await.unwrap();
            // Taken out of the pool, so that its close does not wait for them.
            match db {
                Database::Sqlite(pool) => {
                    let mut other = pool.acquire().await.unwrap().detach();
                    let begin = sqlx::query("BEGIN IMMEDIATE");
                    begin.execute(&mut other).await.unwrap();
                    lite = Some(other);
                }
                Database::Postgres(pool) => {
                    let mut other = pool.acquire().await.unwrap().detach();
                    let lock = sqlx::raw_sql("BEGIN; SELECT id FROM accounts FOR UPDATE");
                    lock.execute(&mut other).await.unwrap();
                    postgres = Some(other);
                }
            }
            ta_db::STOPPING.store(true, std::sync::atomic::Ordering::Relaxed);
            stopped = Some(Instant::now());
            drop(running);
            Ok(())
        }));
        assert!(closed.is_ok());
        let stopped = stopped.unwrap();
        println!("closed after {:.1}", stopped.elapsed().as_secs_f64());
        if goes_on {
            let begun = Instant::now();
            let next = runtime.block_on(with_db(&env, async |_| Ok(())));
            assert!(next.is_ok());
            assert!(begun.elapsed() < Duration::from_millis(2900));
            let failed = Duration::from_secs(9).saturating_sub(stopped.elapsed());
            runtime.block_on(async { tokio::time::sleep(failed).await });
            // From then on a command closes its database again.
            let last = runtime.block_on(with_db(&env, async |db| Ok(db.clone())));
            assert!(matches!(last, Ok(Database::Sqlite(pool)) if pool.is_closed()));
        }
        drop(runtime);
        println!("\nended after {:.1}", stopped.elapsed().as_secs_f64());
    }

    /// The seconds until the child ended, and its output.
    fn stuck(test: &str, url: &str, goes_on: bool) -> (f64, String) {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([&format!("storage::tests::{test}"), "--exact"])
            .args(["--nocapture", "--include-ignored"])
            .env(STUCK, format!("{} {url}", u8::from(goes_on)))
            .output()
            .unwrap();
        let said = [child.stdout, child.stderr].concat();
        let said = String::from_utf8(said).unwrap();
        assert!(child.status.success(), "{said}");
        let end = said.lines().find_map(|l| l.strip_prefix("ended after "));
        (end.unwrap().parse().unwrap(), said)
    }

    /// True in the child of `stuck`, after its work.
    fn is_child() -> bool {
        let Ok(child) = std::env::var(STUCK) else {
            return false;
        };
        let (goes_on, url) = child.split_once(' ').unwrap();
        stop_while_locked(url, goes_on == "1");
        true
    }

    const FAILED: &str = "Failed to clear backup_in_progress flag: ";

    /// Docker kills a container 10 seconds after a stop.
    #[test]
    fn a_stop_waits_three_seconds_for_a_locked_archive_and_says_so_once() {
        if is_child() {
            return;
        }
        let test = "a_stop_waits_three_seconds_for_a_locked_archive_and_says_so_once";
        let run = |goes_on| {
            let dir = tempfile::tempdir().unwrap();
            let url = format!("sqlite:///{}", dir.path().join("archive.db").display());
            stuck(test, &url, goes_on)
        };
        let ((seconds, ended), (_, went_on)) = std::thread::scope(|s| {
            let ended = s.spawn(|| run(false));
            let went_on = run(true);
            (ended.join().unwrap(), went_on)
        });
        assert!((2.9..10.0).contains(&seconds), "{ended}");
        assert_eq!(ended.matches(FAILED).count(), 1, "{ended}");
        // Neither the late failure nor the next command says it again.
        assert_eq!(went_on.matches(FAILED).count(), 1, "{went_on}");
    }

    #[test]
    #[ignore = "requires PostgreSQL"]
    fn a_stop_waits_three_seconds_for_a_locked_postgres_archive() {
        if is_child() {
            return;
        }
        let test = "a_stop_waits_three_seconds_for_a_locked_postgres_archive";
        let socket = std::env::var("TA_CLI_IDENTITY_TEST_SOCKET").unwrap();
        let url = |name| format!("postgresql://fixture@localhost/{name}?host={socket}");
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let pool = sqlx::PgPool::connect(&url("postgres")).await.unwrap();
            let create = sqlx::query("CREATE DATABASE stuck_reset");
            create.execute(&pool).await.unwrap();
        });
        let (seconds, said) = stuck(test, &url("stuck_reset"), false);
        assert!((2.9..10.0).contains(&seconds), "{said}");
        assert_eq!(said.matches(FAILED).count(), 1, "{said}");
    }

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
        if let Ok(db) = opened {
            db.close().await;
        }
        std::fs::remove_dir_all(&root).unwrap();
        assert!(
            created,
            "SQLite did not create BACKUP_PATH/telegram_backup.db"
        );
    }

    #[test]
    fn safe_location_redacts_postgres_password() {
        let pg = Target::Url(
            "postgresql://alice:s3cr3t@db.internal:5432/archive?sslmode=require&password=qpass"
                .into(),
        );
        let safe = pg.safe_location();
        assert!(
            safe.contains("postgresql://alice:***@db.internal:5432/archive"),
            "unexpected safe location: {safe}"
        );
        assert!(!safe.contains("s3cr3t"), "leaked password: {safe}");
        assert!(!safe.contains("qpass"), "leaked query password: {safe}");

        let sqlite = Target::File(PathBuf::from("/data/backups/telegram_backup.db"));
        assert_eq!(sqlite.safe_location(), "/data/backups/telegram_backup.db");
    }

    #[test]
    fn redact_database_url_handles_at_in_password_and_unparseable_strings() {
        let with_at = Target::Url("postgresql://alice:p@ssword@db.internal:badport/archive".into())
            .safe_location();
        assert_eq!(with_at, "<database URL hidden>");
        assert!(
            !with_at.contains("ssword"),
            "leaked password tail: {with_at}"
        );

        let no_scheme = Target::Url("host=db.internal password=topsecret".into()).safe_location();
        assert_eq!(no_scheme, "<database URL hidden>");

        let no_at =
            Target::Url("postgresql://bad[host/archive?password=leak".into()).safe_location();
        assert_eq!(no_at, "<database URL hidden>");
    }

    #[test]
    fn safe_location_never_leaks_derived_passwords_or_query_secrets() {
        // Numeric triples can also occur in a port or the fixture API id.
        let tag = "zvxqj";
        let mut secrets = Vec::new();
        let make_secret = |label: &str, sep: &str| format!("sec{tag}{label}{sep}tail{tag}");
        let mut cases = Vec::new();
        for (label, raw_sep, enc_sep) in [
            ("sl", "/", "%2F"),
            ("at", "@", "%40"),
            ("co", ":", "%3A"),
            ("qm", "?", "%3F"),
            ("hs", "#", "%23"),
            ("pc", "%", "%25"),
            ("sp", " ", "%20"),
        ] {
            let raw_pw = make_secret(label, raw_sep);
            let enc_pw = format!("sec{tag}{label}{enc_sep}tail{tag}");
            secrets.push(raw_pw.clone());
            secrets.push(format!("sec{tag}{label}"));
            secrets.push(format!("tail{tag}"));
            cases.push(format!(
                "postgresql://alice:{raw_pw}@db.invalid:5433/archive"
            ));
            cases.push(format!(
                "postgresql://alice:{enc_pw}@db.invalid:5433/archive"
            ));
        }
        // Specific CodeRabbit repro: numeric prefix + `/` before `@`
        let tail = format!("abc{tag}");
        let slash_pw = format!("1234/{tail}");
        cases.push(format!("postgresql://alice:{slash_pw}@db.invalid/archive"));
        secrets.push(tail);

        // Query secrets: password, sslpassword, options, passfile
        for key in ["password", "sslpassword", "options", "passfile"] {
            let val = format!("q{key}{tag}val");
            secrets.push(val.clone());
            cases.push(format!("postgresql://alice@db.invalid/archive?{key}={val}"));
        }

        // No password, Unix socket, IPv6, unparseable
        cases.push("postgresql://alice@db.invalid:5432/archive".to_owned());
        cases.push("postgresql+asyncpg://alice@/archive?host=%2Ftmp%2Fpg".to_owned());
        cases.push(format!("postgresql://alice:ipvpw{tag}@[::1]:5433/archive"));
        secrets.push(format!("ipvpw{tag}"));
        let bad_pw = format!("unparse{tag}secret");
        secrets.push(bad_pw.clone());
        cases.push(format!("host=db.invalid password={bad_pw}"));

        for url in cases {
            let shown = Target::Url(url.clone()).safe_location();
            assert!(!shown.contains("?"), "query leaked in {shown} for {url}");
            for secret in &secrets {
                let bytes = secret.as_bytes();
                for start in 0..bytes.len().saturating_sub(2) {
                    let piece = &secret[start..start + 3];
                    if piece.chars().all(|c| c.is_ascii_alphanumeric())
                        && ![
                            "sec", "tai", "ail", "abc", "val", "opt", "ion", "pas", "ass", "swo",
                            "wor", "ord", "ssl", "fil", "ile",
                        ]
                        .contains(&piece)
                    {
                        assert!(
                            !shown.contains(piece),
                            "secret fragment {piece:?} from {secret:?} leaked in {shown:?} for {url:?}"
                        );
                    }
                }
            }
        }
        // Verify exact normalized shapes
        assert_eq!(
            Target::Url(format!("postgresql://alice:{slash_pw}@db.invalid/archive"))
                .safe_location(),
            "postgresql://alice:***@db.invalid:5432/archive"
        );
        assert_eq!(
            Target::Url("postgresql+asyncpg://alice@/archive?host=%2Ftmp%2Fpg".into())
                .safe_location(),
            "postgresql://alice:***@/tmp/pg:5432/archive"
        );
        assert_eq!(
            Target::Url(format!("postgresql://alice:ipvpw{tag}@[::1]:5433/archive"))
                .safe_location(),
            "postgresql://alice:***@[::1]:5433/archive"
        );
        let sq_shown = Target::Url("sqlite:///my_archive.db?mode=rw".into()).safe_location();
        assert!(
            sq_shown.ends_with("my_archive.db") && !sq_shown.contains("?"),
            "unexpected sqlite location: {sq_shown}"
        );
        assert_eq!(
            Target::Url("sqlite:///x.db?mode=memory".into()).safe_location(),
            ":memory:"
        );
        let ctrl_shown =
            Target::Url("postgresql://al%0Aice:pw@db.invalid/arch%1Bive".into()).safe_location();
        assert_eq!(
            ctrl_shown,
            "postgresql://al ice:***@db.invalid:5432/arch ive"
        );
        for bad_at in [
            format!("postgresql:///alice:sk{tag}a@db.invalid/db"),
            format!("postgresql://al/ice:sk{tag}b@db.invalid/db"),
            format!("postgresql://alice:p@sk{tag}c/rt{tag}@db.invalid/db"),
            format!("postgresql://alice:p@sk{tag}d?rt{tag}@db.invalid/db"),
            format!("postgresql://alice:p@sk{tag}e?host=rt{tag}@db.invalid/db"),
            format!("postgresql://alice:p@sk{tag}f?user=rt{tag}@db.invalid/db"),
        ] {
            assert_eq!(
                Target::Url(bad_at.clone()).safe_location(),
                "<database URL hidden>",
                "must refuse {bad_at}"
            );
        }
        // Split POSTGRES_* settings
        let split_pw = format!("splitpw{tag}xyz");
        let env = Environment::from_map([
            ("DB_TYPE", "postgresql"),
            ("POSTGRES_HOST", "db.invalid"),
            ("POSTGRES_PORT", "5434"),
            ("POSTGRES_USER", "bob"),
            ("POSTGRES_PASSWORD", split_pw.as_str()),
            ("POSTGRES_DB", "tg"),
        ]);
        let split_shown = Target::resolve(&env).unwrap().safe_location();
        assert_eq!(split_shown, "postgresql://bob:***@db.invalid:5434/tg");
        assert!(!split_shown.contains(&split_pw));
    }

    #[test]
    fn padded_db_type_is_rejected_without_trimming() {
        let env = Environment::from_map([("DB_TYPE", " postgresql")]);
        let err = Target::resolve(&env)
            .err()
            .expect("padded DB_TYPE must fail");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("Unsupported DB_TYPE ' postgresql'"),
            "unexpected error: {msg}"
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

    #[test]
    fn postgres_db_with_at_and_file_control_chars_are_safe() {
        let env = Environment::from_map([
            ("DB_TYPE", "postgresql"),
            ("POSTGRES_HOST", "db.invalid"),
            ("POSTGRES_USER", "alice"),
            ("POSTGRES_PASSWORD", "secret"),
            ("POSTGRES_DB", "d@b"),
        ]);
        let target = Target::resolve(&env).unwrap();
        assert_eq!(target.safe_location(), "<database URL hidden>");
        let url = target.database_url().unwrap();
        assert!(
            ta_db::postgres_options(&url).is_ok(),
            "POSTGRES_DB=d@b must parse: {url}"
        );

        let ctrl_file = Target::File(PathBuf::from("/tmp/bad\n\x1barchive.db"));
        let loc = ctrl_file.safe_location();
        assert!(
            !loc.chars().any(char::is_control),
            "control char in {loc:?}"
        );
    }
}
