// SPDX-License-Identifier: GPL-3.0-or-later
//! A logger belongs to one process, so the test runs itself again as a child.
use std::process::Command;
use ta_db::Database;

const VALUE: &str = "qkzvxj known text";
const INSERT: &str = "INSERT INTO echo VALUES($1)";

macro_rules! statements {
    ($pool:expr) => {
        let run = |sql| sqlx::query(sql).bind(VALUE).execute($pool);
        sqlx::query("CREATE TABLE echo(note TEXT UNIQUE)")
            .execute($pool)
            .await
            .unwrap();
        run(INSERT).await.unwrap();
        // This one fails because of the value, the next before it gets one.
        run(INSERT).await.unwrap_err();
        run("INSERT INTO missing_table VALUES($1)")
            .await
            .unwrap_err();
        let found: String = sqlx::query_scalar("SELECT note FROM echo WHERE note=$1")
            .bind(VALUE)
            .fetch_one($pool)
            .await
            .unwrap();
        assert_eq!(found, VALUE);
        sqlx::query("DROP TABLE echo").execute($pool).await.unwrap();
    };
}

async fn check(name: &str, url: &str) {
    const LEVEL: &str = "TA_TEST_ECHO_LEVEL";
    if let Ok(level) = std::env::var(LEVEL) {
        match level.as_str() {
            "viewer" => ta_say::log_viewer(),
            level => ta_say::log_archive(level),
        }
        let db = Database::connect(url).await.unwrap();
        match &db {
            Database::Sqlite(pool) => {
                statements!(pool);
            }
            Database::Postgres(pool) => {
                statements!(pool);
            }
        }
        db.close().await;
        return;
    }
    let run = |level: &str, echo: &str| {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--include-ignored", "--nocapture"])
            .env(LEVEL, level)
            .env("DB_ECHO", echo)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = [output.stdout, output.stderr].concat();
        let text = String::from_utf8(text).unwrap();
        assert!(!text.contains("qkzvxj"), "{level}: {text}");
        text
    };
    for level in ["DEBUG", "INFO", "WARNING", "ERROR", "viewer"] {
        let text = run(level, "TRUE");
        let lines: Vec<_> = text.lines().filter(|l| l.contains(INSERT)).collect();
        assert_eq!(lines.len(), 2, "{level}: {text}");
        let form = " - telegram_archive.db.base - INFO - ";
        assert!(lines.iter().all(|l| l.contains(form)), "{level}: {text}");
        for echo in ["", "false", "1"] {
            assert!(!run(level, echo).contains("INSERT INTO"), "{level} {echo}");
        }
    }
    // Here 9.x still prints them.
    assert!(!run("CRITICAL", "true").contains("INSERT INTO"));
}

#[tokio::test]
async fn db_echo_logs_statements_and_never_a_value() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("echo.db");
    let url = ta_db::sqlite_url(&file).unwrap();
    check("db_echo_logs_statements_and_never_a_value", &url).await;
}

#[tokio::test]
#[ignore = "requires an empty disposable PostgreSQL database on TA_DB_TEST_SOCKET"]
async fn db_echo_logs_statements_and_never_a_value_on_postgres() {
    let socket = std::env::var("TA_DB_TEST_SOCKET").unwrap();
    let url = format!("postgresql:///postgres?host={socket}&user=fixture");
    check(
        "db_echo_logs_statements_and_never_a_value_on_postgres",
        &url,
    )
    .await;
}
