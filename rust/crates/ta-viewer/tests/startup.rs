// SPDX-License-Identifier: GPL-3.0-or-later
use std::{path::Path, process::Stdio, time::Duration};
use ta_db::Database;
use tokio::{
    io::{AsyncBufReadExt, BufReader, Lines},
    process::{Child, ChildStderr, Command},
    time::timeout,
};

struct Viewer {
    child: Child,
    log: Lines<BufReader<ChildStderr>>,
}

fn viewer_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_telegram-archive-viewer"));
    command.env_clear();
    // Keep the test isolated from archive settings, but let Windows initialize
    // Winsock and find its system and temporary directories.
    for key in ["SystemRoot", "SYSTEMROOT", "WINDIR", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
}

impl Viewer {
    fn start(root: &Path, url: &str) -> Self {
        Self::with_timeout(root, url, "0.05")
    }

    fn with_timeout(root: &Path, url: &str, seconds: &str) -> Self {
        let mut child = viewer_command()
            .env("PYTHON_DOTENV_DISABLED", "1")
            .env("VIEWER_PORT", "0")
            .env("BACKUP_PATH", root)
            .env("DATABASE_URL", url)
            .env("DATABASE_TIMEOUT", seconds)
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let log = BufReader::new(child.stderr.take().unwrap()).lines();
        Self { child, log }
    }

    async fn until(&mut self, expected: &str) -> String {
        let mut output = String::new();
        let found = timeout(Duration::from_secs(10), async {
            while let Some(line) = self.log.next_line().await.unwrap() {
                output.push_str(&line);
                output.push('\n');
                if line.contains(expected) {
                    return true;
                }
            }
            false
        })
        .await;
        assert!(
            matches!(found, Ok(true)),
            "expected {expected}, got {output}"
        );
        output
    }

    async fn waiting(&mut self, code: &str) {
        let output = self
            .until("Waiting for the backup to finish the database migration…")
            .await;
        assert!(output.contains(code), "{output}");
        assert!(
            !output.contains("permissions") && !output.contains("Viewer listening"),
            "{output}"
        );
    }

    async fn ready(mut self) {
        self.until("Viewer listening on").await;
        self.child.kill().await.unwrap();
    }
}

#[tokio::test]
async fn sqlite_writer_outlasts_busy_timeout() {
    let root = tempfile::tempdir().unwrap();
    let url = ta_db::sqlite_url(&root.path().join("archive.db")).unwrap();
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = db else {
        unreachable!()
    };
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::query("INSERT INTO metadata(key,value) VALUES ('migration','running')")
        .execute(&mut *tx)
        .await
        .unwrap();
    let mut viewer = Viewer::start(root.path(), &url);
    viewer.waiting("SQLITE_BUSY").await;
    tx.commit().await.unwrap();
    viewer.ready().await;
}

#[tokio::test]
async fn sqlite_read_only_exits_with_permissions_and_code() {
    let root = tempfile::tempdir().unwrap();
    let url = ta_db::sqlite_url(&root.path().join("archive.db")).unwrap();
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    db.close().await;
    let mut viewer = Viewer::start(root.path(), &format!("{url}?mode=ro"));
    let output = viewer.until("permissions").await;
    assert!(
        output.contains("SQLITE_READONLY") && !output.contains("Waiting"),
        "{output}"
    );
    let status = timeout(Duration::from_secs(5), viewer.child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(!status.success());
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL cluster from ci/integration.sh"]
async fn postgres_startup_waits_for_table_locks() {
    let root = tempfile::tempdir().unwrap();
    let socket = std::env::var("TA_VIEWER_START_TEST_SOCKET").unwrap();
    let url = format!("postgresql://fixture@localhost/viewer_start_test?host={socket}");
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    let Database::Postgres(pool) = db else {
        unreachable!()
    };
    sqlx::query("ALTER DATABASE viewer_start_test SET lock_timeout = '100ms'")
        .execute(&pool)
        .await
        .unwrap();
    for lock in [
        "LOCK TABLE alembic_version IN ACCESS EXCLUSIVE MODE",
        "LOCK TABLE viewer_sessions IN ACCESS EXCLUSIVE MODE",
        "LOCK TABLE push_subscriptions IN ACCESS EXCLUSIVE MODE",
    ] {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(lock).execute(&mut *tx).await.unwrap();
        let mut viewer = Viewer::start(root.path(), &url);
        viewer.waiting("55P03").await;
        tx.rollback().await.unwrap();
        viewer.ready().await;
    }

    // A role that can read the revision but cannot lock viewer_sessions
    // needs a permissions error immediately, even with a lock timeout.
    sqlx::raw_sql(
        "CREATE ROLE viewer_start_limited LOGIN;
        GRANT USAGE ON SCHEMA public TO viewer_start_limited;
        GRANT SELECT ON alembic_version TO viewer_start_limited;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut denied = Viewer::start(
        root.path(),
        &url.replace("fixture@", "viewer_start_limited@"),
    );
    let output = denied.until("permissions").await;
    assert!(
        output.contains("42501") && !output.contains("Waiting"),
        "{output}"
    );
    assert!(
        !timeout(Duration::from_secs(5), denied.child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    sqlx::raw_sql("DROP OWNED BY viewer_start_limited; DROP ROLE viewer_start_limited;")
        .execute(&pool)
        .await
        .unwrap();

    // Force the initial statistics query to exceed statement_timeout on
    // every attempt. Keep the lock until this same viewer starts serving.
    sqlx::query("ALTER DATABASE viewer_start_test RESET lock_timeout")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER DATABASE viewer_start_test SET statement_timeout = '250ms'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM metadata WHERE key='cached_stats'")
        .execute(&pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE messages IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .unwrap();
    let mut viewer = Viewer::start(root.path(), &url);
    let output = viewer.until("Viewer listening on").await;
    assert!(
        output.contains("WARNING - Initial statistics unavailable (PostgreSQL 57014)")
            && !output.contains("Waiting for the backup"),
        "{output}"
    );
    viewer.child.kill().await.unwrap();
    tx.rollback().await.unwrap();
}

#[tokio::test]
async fn unconfigured_viewer_logs_missing_authentication_before_listening() {
    let root = tempfile::tempdir().unwrap();
    let url = ta_db::sqlite_url(&root.path().join("archive.db")).unwrap();
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    db.close().await;
    let mut viewer = Viewer::start(root.path(), &url);
    let output = viewer.until("Viewer listening on").await;
    viewer.child.kill().await.unwrap();
    assert!(
        output.contains("Viewer authentication is not configured"),
        "expected unconfigured auth log before listening, got:\n{output}"
    );
    // The form of 9.x, with milliseconds.
    let name = " - telegram_archive.web.main - ERROR - Viewer authentication is not configured";
    assert_eq!(output.matches(name).count(), 1, "{output}");
    for line in output.lines() {
        let time = line.split_once(" - telegram_archive.web.main - ");
        assert_eq!(
            time.map(|(time, _)| time.len()),
            Some("2026-01-01 00:00:00,000".len()),
            "{output}"
        );
    }
}

#[cfg(windows)]
#[tokio::test]
async fn windows_ctrl_break_records_clean_stop() {
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CTRL_BREAK_EVENT: u32 = 1;

    unsafe extern "system" {
        fn GenerateConsoleCtrlEvent(dw_ctrl_event: u32, dw_process_group_id: u32) -> i32;
    }

    let root = tempfile::tempdir().unwrap();
    let url = ta_db::sqlite_url(&root.path().join("archive.db")).unwrap();
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    db.close().await;

    let mut command = viewer_command();
    command
        .env("PYTHON_DOTENV_DISABLED", "1")
        .env("VIEWER_PORT", "0")
        .env("BACKUP_PATH", root.path())
        .env("DATABASE_URL", &url)
        .env("ALLOW_ANONYMOUS_VIEWER", "true")
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .creation_flags(CREATE_NEW_PROCESS_GROUP);
    let mut child = command.spawn().unwrap();
    let pid = child.id().expect("viewer child pid");
    let stderr = child.stderr.take().unwrap();
    let mut lines = BufReader::new(stderr).lines();
    let mut output = String::new();
    timeout(Duration::from_secs(10), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            output.push_str(&line);
            output.push('\n');
            if line.contains("Viewer listening on") {
                return;
            }
        }
        panic!("viewer exited before listening:\n{output}");
    })
    .await
    .unwrap();

    // Send CTRL_BREAK_EVENT to the child process group.
    let ok = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) };
    assert_ne!(ok, 0, "GenerateConsoleCtrlEvent failed");

    let status = timeout(Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(
        status.success(),
        "expected exit code 0 after CTRL_BREAK_EVENT, got {status:?}"
    );

    let db = Database::connect(&url).await.unwrap();
    let Database::Sqlite(pool) = db else {
        unreachable!()
    };
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM metadata WHERE key = 'viewer_clean_stop'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        count, 1,
        "expected viewer_clean_stop metadata row after CTRL_BREAK_EVENT"
    );
}

#[tokio::test]
async fn first_heartbeat_is_progress_before_the_busy_timeout() {
    let root = tempfile::tempdir().unwrap();
    let url = ta_db::sqlite_url(&root.path().join("archive.db")).unwrap();
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = db else {
        unreachable!()
    };
    let tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let mut viewer = Viewer::with_timeout(root.path(), &url, "60");
    let line = timeout(Duration::from_secs(20), async {
        loop {
            let line = viewer
                .log
                .next_line()
                .await
                .unwrap()
                .expect("viewer exited");
            if line.contains("elapsed") {
                break line;
            }
        }
    })
    .await
    .expect("missing viewer heartbeat");
    tx.rollback().await.unwrap();
    viewer.ready().await;
    assert!(
        line.contains(" - telegram_archive.web.main - INFO - Viewer startup pending")
            && line.ends_with("s elapsed, database operation in progress)"),
        "{line}"
    );
    let guide = include_str!("../../../../docs/operations/upgrading.md");
    assert!(guide.contains("Viewer startup pending") && guide.contains("15 seconds"));
}

/// 9.x gives the viewer's times milliseconds and ignores LOG_LEVEL there.
#[tokio::test]
async fn viewer_log_lines_do_not_print_parts_of_the_database_url() {
    let mut viewer = viewer_command()
        .env("PYTHON_DOTENV_DISABLED", "1")
        .env("VIEWER_PORT", "0")
        .env("LOG_LEVEL", "ERROR")
        .env("DATABASE_TIMEOUT", "0.05")
        .env("DATABASE_URL", "postgresql://a@127.0.0.1:1/a?sfxqkx=sfxqkx")
        .kill_on_drop(true)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(viewer.stderr.take().unwrap()).lines();
    let line = timeout(Duration::from_secs(10), lines.next_line());
    let line = line.await.unwrap().unwrap().unwrap();
    let text = " - telegram_archive.db.connect - WARNING - \
        ignoring an archive database URL option: it has no effect here";
    let time = line.strip_suffix(text).unwrap_or_else(|| panic!("{line}"));
    assert_eq!(time.len(), "2026-01-01 00:00:00,000".len(), "{time}");
}
