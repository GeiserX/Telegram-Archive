// SPDX-License-Identifier: GPL-3.0-or-later
//! Every command runs with a clean environment, temporary paths and no login.
use serde_json::Value;
#[cfg(unix)]
use std::path::PathBuf;
use std::{
    fs,
    path::Path,
    process::Command,
    time::{Duration, SystemTime},
};
use ta_db::Database;
use tempfile::TempDir;

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }
    fn base_command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_telegram-archive"));
        cmd.env_clear()
            .current_dir(self.0.path())
            .env("PYTHON_DOTENV_DISABLED", "1")
            .env("TZ", "UTC")
            .env("HEARTBEAT_FILE", self.0.path().join("beat"));
        cmd
    }
    fn command(&self) -> Command {
        let mut cmd = self.base_command();
        cmd.args(["--data-dir", "."]);
        cmd
    }
    fn run(&self, args: &[&str], code: i32) -> String {
        invoke(self.command().args(args), code).0
    }
    fn migrate(&self) {
        assert!(self.run(&["migrate"], 0).contains("up to date"));
    }
    async fn db(&self) -> sqlx::SqlitePool {
        let url = format!(
            "sqlite:///{}/backups/telegram_backup.db?mode=rw",
            self.0.path().display()
        );
        let Database::Sqlite(pool) = Database::connect(&url).await.unwrap() else {
            panic!()
        };
        pool
    }
}

fn invoke(cmd: &mut Command, code: i32) -> (String, String) {
    let output = cmd.output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(code), "{stdout}\n{stderr}");
    (stdout, stderr)
}

// The viewer's startup check reads the marker against its own settings.
fn viewer_check(settings: &[(&str, &str)]) -> Option<bool> {
    let config = ta_config::Config::from_map(settings.iter().copied()).unwrap();
    Database::configured_backup_matches(&config).unwrap()
}

#[tokio::test]
async fn a_migrated_archive_is_verified_before_the_first_backup() {
    let f = Fixture::new();
    f.migrate();
    let backups = f.0.path().join("backups");
    let backups = backups.to_str().unwrap();
    // Without file IDs (neither unix nor Windows) the marker cannot prove identity.
    let verified = if cfg!(any(unix, windows)) {
        Some(true)
    } else {
        None
    };
    assert_eq!(viewer_check(&[("BACKUP_PATH", backups)]), verified);
    // Control: a viewer set to another database still gets the mismatch.
    let other = f.0.path().join("other.db");
    let other = other.to_str().unwrap();
    assert_eq!(
        viewer_check(&[("BACKUP_PATH", backups), ("DB_PATH", other)]),
        Some(false)
    );
}

#[test]
fn migration_creates_a_missing_backup_root_for_the_marker() {
    let f = Fixture::new();
    let backups = f.0.path().join("missing/backups");
    let db = f.0.path().join("elsewhere.db");
    let (_, err) = invoke(
        f.base_command()
            .env("BACKUP_PATH", &backups)
            .env("DB_PATH", &db)
            .arg("migrate"),
        0,
    );
    assert!(!err.contains("Cannot record"), "{err}");
    assert_eq!(
        viewer_check(&[
            ("BACKUP_PATH", backups.to_str().unwrap()),
            ("DB_PATH", db.to_str().unwrap()),
        ]),
        cfg!(any(unix, windows)).then_some(true)
    );
}

#[cfg(any(unix, windows))]
#[test]
fn migrating_another_database_keeps_the_backup_record() {
    let f = Fixture::new();
    f.migrate();
    let backups = f.0.path().join("backups");
    let backups = backups.to_str().unwrap();
    let other = f.0.path().join("other.db");
    let other = other.to_str().unwrap();
    invoke(
        f.base_command()
            .env("BACKUP_PATH", backups)
            .env("DB_PATH", other)
            .arg("migrate"),
        0,
    );
    assert_eq!(viewer_check(&[("BACKUP_PATH", backups)]), Some(true));
    assert_eq!(
        viewer_check(&[("BACKUP_PATH", backups), ("DB_PATH", other)]),
        Some(false)
    );
}

#[cfg(unix)]
#[test]
fn migration_normalizes_the_marker_root_like_the_viewer() {
    let f = Fixture::new();
    let root = f.0.path();
    fs::create_dir_all(root.join("target/child")).unwrap();
    std::os::unix::fs::symlink("target/child", root.join("link")).unwrap();
    invoke(
        f.base_command()
            .env("BACKUP_PATH", "link/../backups")
            .arg("migrate"),
        0,
    );
    let backups = root.join("backups");
    assert_eq!(
        viewer_check(&[("BACKUP_PATH", backups.to_str().unwrap())]),
        Some(true)
    );
    assert!(backups.join("telegram_backup.db").is_file());
    assert!(!root.join("target/backups").exists());
}

#[tokio::test]
#[ignore = "requires the PostgreSQL cluster from ci/integration.sh"]
async fn a_migrated_postgres_archive_is_verified_before_the_first_backup() {
    let socket = std::env::var("TA_CLI_IDENTITY_TEST_SOCKET").unwrap();
    let url = format!("postgresql://fixture@localhost/identity_test?host={socket}");
    let root = tempfile::tempdir().unwrap();
    let backups = root.path().to_str().unwrap();
    let f = Fixture::new();
    let (out, err) = invoke(
        f.base_command()
            .env("DATABASE_URL", &url)
            .env("BACKUP_PATH", backups)
            .arg("migrate"),
        0,
    );
    assert!(out.contains("up to date"), "{out}");
    assert!(
        err.contains(&format!(
            "Database: postgresql://fixture:***@{socket}:5432/identity_test"
        )),
        "migrate stderr did not log PostgreSQL database location: {err}"
    );
    let settings = [("BACKUP_PATH", backups), ("DATABASE_URL", url.as_str())];
    // The offline check cannot read the schema without connecting, so it
    // never confirms a PostgreSQL marker.
    assert_eq!(viewer_check(&settings), None);
    // Control: another database on the same server still mismatches.
    let other = format!("postgresql://fixture@localhost/postgres?host={socket}");
    let settings = [("BACKUP_PATH", backups), ("DATABASE_URL", other.as_str())];
    assert_eq!(viewer_check(&settings), Some(false));
    // Live PostgreSQL identity includes current_schema(), so another schema in
    // the same database mismatches.
    let marker: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(root.path().join(".telegram-archive-database.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(marker["schema"], "public");
    let primary = Database::connect(&url).await.unwrap();
    assert_eq!(
        primary.backup_database_matches(root.path()).await.unwrap(),
        Some(true)
    );
    primary.close().await;
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::query("CREATE SCHEMA IF NOT EXISTS alt_identity")
        .execute(&admin)
        .await
        .unwrap();
    sqlx::query("CREATE ROLE alt_identity LOGIN SUPERUSER")
        .execute(&admin)
        .await
        .unwrap();
    sqlx::query("ALTER ROLE alt_identity SET search_path = alt_identity")
        .execute(&admin)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE alt_identity.alembic_version (version_num VARCHAR(32) PRIMARY KEY)")
        .execute(&admin)
        .await
        .unwrap();
    sqlx::query("INSERT INTO alt_identity.alembic_version (version_num) VALUES ($1)")
        .bind(ta_db::HEAD)
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
    let alt_url = format!("postgresql://alt_identity@localhost/identity_test?host={socket}");
    let alt = Database::connect(&alt_url).await.unwrap();
    assert_eq!(
        alt.backup_database_matches(root.path()).await.unwrap(),
        Some(false)
    );
    let alt_root = tempfile::tempdir().unwrap();
    alt.record_backup_database(alt_root.path()).await.unwrap();
    let alt_marker: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(alt_root.path().join(".telegram-archive-database.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(alt_marker["schema"], "alt_identity");
    assert_eq!(
        alt.backup_database_matches(alt_root.path()).await.unwrap(),
        Some(true)
    );
    alt.close().await;
    // The schema is the one that holds alembic_version, not the first schema
    // on the search path.
    let admin = sqlx::PgPool::connect(&url).await.unwrap();
    for statement in [
        "CREATE SCHEMA IF NOT EXISTS split_scratch",
        "CREATE ROLE split_identity LOGIN SUPERUSER",
        "ALTER ROLE split_identity SET search_path = split_scratch, public",
    ] {
        sqlx::query(statement).execute(&admin).await.unwrap();
    }
    admin.close().await;
    let split_url = format!("postgresql://split_identity@localhost/identity_test?host={socket}");
    let split = Database::connect(&split_url).await.unwrap();
    assert_eq!(
        split.backup_database_matches(root.path()).await.unwrap(),
        Some(true)
    );
    let split_root = tempfile::tempdir().unwrap();
    split
        .record_backup_database(split_root.path())
        .await
        .unwrap();
    let split_marker: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(split_root.path().join(".telegram-archive-database.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(split_marker["schema"], "public");
    split.close().await;

    // A reachable PostgreSQL server would quote the parsed database name in
    // its error text when a raw `@` remains after userinfo. Assert nothing of
    // the secret appears in stdout or stderr.
    let leak_secret = "qkzvxj";
    let ambig_url =
        format!("postgresql:///fixture:{leak_secret}@localhost/identity_test?host={socket}");
    let out = f
        .base_command()
        .env("DATABASE_URL", &ambig_url)
        .env("BACKUP_PATH", backups)
        .arg("stats")
        .output()
        .unwrap();
    assert!(!out.status.success(), "ambiguous PG URL must fail");
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("<database URL hidden>")
            && combined.contains("percent-encode @ / ? # in the password"),
        "expected hidden target + advice: {combined}"
    );
    for start in 0..leak_secret.len() - 2 {
        let piece = &leak_secret[start..start + 3];
        assert!(
            !combined.contains(piece),
            "reachable PG leaked {piece:?}: {combined}"
        );
    }
    // A marker written before markers had a schema names only the
    // database, which may hold several schemas. `migrate` updates its
    // revision and adds no schema, so it stays unverified until a backup
    // records the schema it opened.
    let marker_path = root.path().join(".telegram-archive-database.json");
    let mut legacy = marker.clone();
    legacy.as_object_mut().unwrap().remove("schema");
    let mut stale = legacy.clone();
    stale["revision"] = "001".into();
    fs::write(&marker_path, stale.to_string()).unwrap();
    invoke(
        f.base_command()
            .env("DATABASE_URL", &url)
            .env("BACKUP_PATH", backups)
            .arg("migrate"),
        0,
    );
    let updated: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&marker_path).unwrap()).unwrap();
    assert_eq!(updated, legacy);
    let primary = Database::connect(&url).await.unwrap();
    assert_eq!(
        primary.backup_database_matches(root.path()).await.unwrap(),
        None
    );
    primary.record_backup_database(root.path()).await.unwrap();
    let recorded: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&marker_path).unwrap()).unwrap();
    assert_eq!(recorded, marker);
    assert_eq!(
        primary.backup_database_matches(root.path()).await.unwrap(),
        Some(true)
    );
    primary.close().await;
}

#[test]
fn migration_uses_dotenv_and_ignores_unrelated_configuration() {
    let f = Fixture::new();
    // Windows forbids `?` in a file name; the `%3F` escape is still checked.
    let name = if cfg!(windows) {
        "file %3F.db"
    } else {
        "file %3F?.db"
    };
    fs::write(
        f.0.path().join(".env"),
        format!("DATABASE_PATH='{name}'\nTELEGRAM_API_ID=invalid\n"),
    )
    .unwrap();
    invoke(
        f.command()
            .env_remove("PYTHON_DOTENV_DISABLED")
            .arg("migrate"),
        0,
    );
    assert!(f.0.path().join(name).is_file());
    assert!(!f.0.path().join("backups/telegram_backup.db").exists());
    let (_, err) = invoke(
        f.command()
            .env("DATABASE_URL", "invalid://private-value")
            .arg("migrate"),
        1,
    );
    assert!(!err.contains("private-value"));
}

/// The archive's Alembic stamp, if the archive and its version table exist.
async fn stamp(f: &Fixture) -> Option<String> {
    if !f.0.path().join("backups/telegram_backup.db").is_file() {
        return None;
    }
    let db = f.db().await;
    let stamp = sqlx::query_scalar("SELECT version_num FROM alembic_version")
        .fetch_optional(&db)
        .await
        .ok()
        .flatten();
    db.close().await;
    stamp
}

#[test]
fn schedule_logs_capture_mode() {
    let f = Fixture::new();
    // No session store, so startup fails before connecting to Telegram.
    let (_, err) = invoke(
        f.command()
            .env("TA_CONTAINER_MIGRATE", "1")
            .env("TELEGRAM_API_ID", "1")
            .env("TELEGRAM_API_HASH", "test-value")
            .env("TELEGRAM_PHONE", "00001")
            .env("SCHEDULE", "0 * * * *")
            .env("ENABLE_LISTENER", "true")
            .arg("schedule"),
        1,
    );
    let (_, after_schema) = err
        .split_once("Database schema is up to date.")
        .unwrap_or_else(|| panic!("missing schema message: {err}"));
    assert!(
        after_schema.contains("Capture mode: real time; full pass on SCHEDULE (0 * * * *)"),
        "{err}"
    );
    assert!(
        after_schema.contains("SCHEDULE runs a full pass 24 times a day"),
        "{err}"
    );
}

#[tokio::test]
async fn container_migrates_only_the_selected_archive_and_preserves_json() {
    for prefix in [
        &["--data", "."][..],
        &["--data-dir=first", "--data-dir", "."],
        &["--data-dir", "first", "--d=."],
    ] {
        let f = Fixture::new();
        let container = || {
            let mut cmd = f.base_command();
            cmd.env("TA_CONTAINER_MIGRATE", "1")
                .env("BACKUP_PATH", "default")
                .args(prefix);
            cmd
        };
        // Every command migrates the selected archive first in the
        // container, a read included, as 9.14.2's entrypoint does.
        let (out, err) = invoke(container().args(["status", "--json"]), 1);
        let report: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(report["healthy"], false);
        assert!(err.contains("Database schema is up to date."), "{err}");
        assert_eq!(stamp(&f).await.as_deref(), Some(ta_db::HEAD));
        fs::create_dir(f.0.path().join("export")).unwrap();
        fs::write(
            f.0.path().join("export/result.json"),
            r#"{"id":4,"name":"Synthetic","type":"personal_chat",
            "messages":[{"id":1,"date_unixtime":"0","text":"sample"}]}"#,
        )
        .unwrap();
        let (out, err) = invoke(
            container().args(["import", "-p", "export", "--skip-media"]),
            0,
        );
        assert!(out.contains("Import complete:"), "{out}");
        assert!(err.contains("Database schema is up to date."), "{err}");
        assert_eq!(stamp(&f).await.as_deref(), Some(ta_db::HEAD));
        let db = f.db().await;
        sqlx::query(
            "INSERT INTO chats(id,ref,type,last_synced_message_id) VALUES (8,'demo','private',0)",
        )
        .execute(&db)
        .await
        .unwrap();
        db.close().await;
        let (out, _) = invoke(
            container().args(["export-chat", "--chat", "demo", "-o", "-"]),
            0,
        );
        let export: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(export["chat"]["ref"], "demo");
        // The archives the other flags name are never created or stamped.
        assert!(!f.0.path().join("default").exists());
        assert!(!f.0.path().join("first").exists());
    }
}

/// 9.14.2's entrypoint creates a fresh SQLite archive with Alembic, so it is
/// at head with alembic_version written (scripts/entrypoint.sh:378-382).
/// A 9.x image rolled back onto the volume reads that stamp.
#[tokio::test]
async fn a_read_in_the_container_creates_a_fresh_archive_at_head() {
    for args in [&["stats"][..], &["list-chats"], &["status", "--json"]] {
        let f = Fixture::new();
        let mut cmd = f.command();
        cmd.env("TA_CONTAINER_MIGRATE", "1").args(args);
        let status = cmd.output().unwrap();
        let err = String::from_utf8_lossy(&status.stderr);
        assert_eq!(
            stamp(&f).await.as_deref(),
            Some(ta_db::HEAD),
            "{args:?}: {err}"
        );
        assert!(err.contains("Database schema is up to date."), "{args:?}");
    }
}

#[test]
fn container_skips_help_auth_and_errors_and_stops_on_failed_migration() {
    let f = Fixture::new();
    for (args, code) in [
        (&["backup", "--help"][..], 0),
        (&["--data=unused", "run", "--help"], 0),
        (&["--data", "unused", "scheduler", "-h"], 0),
        (&["auth", "--help"], 0),
        (&["auth"], 1),
        (&["typo"], 2),
        (&["status", "--bad-flag"], 2),
        (&["export-chat"], 2),
        (&["check-media", "--chat-id", "bad"], 2),
        (&["check-health", "--bad-flag"], 2),
        (&["--unknown", "check-health"], 2),
    ] {
        invoke(
            f.command().env("TA_CONTAINER_MIGRATE", "1").args(args),
            code,
        );
        assert!(
            !f.0.path().join("backups/telegram_backup.db").exists(),
            "{args:?}"
        );
    }
    let (out, err) = invoke(
        f.command()
            .env("TA_CONTAINER_MIGRATE", "1")
            .env("DATABASE_URL", "invalid://synthetic")
            .args(["status", "--json"]),
        1,
    );
    assert!(out.is_empty());
    assert!(err.contains("Database error:"));
    assert!(!err.contains("synthetic"));
}

#[tokio::test]
async fn status_reports_health_and_distinguishes_retry_states() {
    let f = Fixture::new();
    f.migrate();
    f.migrate();
    let report: Value = serde_json::from_str(&f.run(&["status", "--json"], 1)).unwrap();
    assert_eq!(report["healthy"], false);
    assert_eq!(report["problems"][0], "no backup has run yet");
    assert_eq!(report["database"]["backend"], "sqlite");
    assert!(report["database"]["size_bytes"].as_u64().unwrap() > 0);
    let db = f.db().await;
    sqlx::raw_sql(
        "INSERT INTO media(id,type,downloaded,download_attempts,skip_reason) VALUES
        ('a','photo',1,0,NULL),('b','document',0,1,NULL),('c','document',0,2,NULL),
        ('d','video',0,3,'size'),('e','poll',0,0,NULL);
        INSERT INTO metadata(key,value) VALUES
        ('last_backup_time',CURRENT_TIMESTAMP),('stats_calculated_at',CURRENT_TIMESTAMP),
        ('listener_active_since',CURRENT_TIMESTAMP),('listener_heartbeat',CURRENT_TIMESTAMP);",
    )
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    let (out, _) = invoke(
        f.command()
            .env("MEDIA_MAX_DOWNLOAD_ATTEMPTS", "2")
            .args(["status", "--json"]),
        0,
    );
    let report: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["healthy"], true);
    assert_eq!(
        report["media"],
        serde_json::json!({"downloaded":1,"pending":1,"exhausted":1,"skipped":1})
    );
    assert!(f.run(&["status"], 0).contains("Archive status: healthy"));
}

// 9.x reads SCHEDULE only in the scheduler and in status (status.py:176), after
// the settings have created the folders. Other commands never read it, and
// `config check` reports it up front.
#[test]
fn a_bad_schedule_fails_status_like_9x_and_leaves_other_commands_alone() {
    let f = Fixture::new();
    f.migrate();
    let root = f.0.path();
    for dir in ["session", "backups/media"] {
        let _ = fs::remove_dir_all(root.join(dir));
    }
    let with_schedule = |args: &[&str]| {
        let mut cmd = f.base_command();
        cmd.env("BACKUP_PATH", root.join("backups"))
            .env("SESSION_DIR", root.join("session"))
            .env("SCHEDULE", "invalid")
            .args(args);
        cmd
    };
    let (out, err) = invoke(&mut with_schedule(&["status"]), 1);
    assert_eq!(out, "");
    // The startup summary comes first, as in 9.x; then status fails at its own parse.
    assert_eq!(
        err.lines().last(),
        Some("Status failed: Wrong number of fields; got 1, expected 5"),
        "{err}"
    );
    assert!(!err.contains("error:"), "{err}");
    for dir in ["session", "backups/media"] {
        assert!(root.join(dir).is_dir(), "{dir}");
    }
    invoke(&mut with_schedule(&["stats"]), 0);
    let (out, err) = invoke(&mut with_schedule(&["config", "check"]), 1);
    assert!(
        format!("{out}{err}").contains("SCHEDULE: Wrong number of fields; got 1, expected 5."),
        "{out}{err}"
    );
}

#[test]
fn probe_reads_mtime_without_creating_an_archive() {
    let f = Fixture::new();
    f.run(&["check-health"], 1);
    let beat = fs::File::create(f.0.path().join("beat")).unwrap();
    f.run(&["check-health"], 0);
    for prefix in [
        &["--data-dir=unused"][..],
        &["--data", "check-health", "--d=unused"],
        &["--data-dir", "unused", "--data-di", "also-unused"],
    ] {
        invoke(
            f.base_command()
                .env("TA_CONTAINER_MIGRATE", "1")
                .env("DATABASE_URL", "invalid://synthetic")
                .env("TELEGRAM_API_ID", "bad")
                .args(prefix)
                .arg("check-health"),
            0,
        );
    }
    for name in ["unused", "also-unused", "check-health"] {
        assert!(!f.0.path().join(name).exists());
    }
    invoke(
        f.command().env("HEARTBEAT_FILE", ".").arg("check-health"),
        1,
    );
    beat.set_modified(SystemTime::now() + Duration::from_secs(600))
        .unwrap();
    f.run(&["check-health"], 1);
    beat.set_modified(SystemTime::now() - Duration::from_secs(181))
        .unwrap();
    f.run(&["check-health"], 1);
    invoke(
        f.command()
            .env("HEARTBEAT_MAX_AGE_SECONDS", "600")
            .arg("check-health"),
        0,
    );
    for invalid in ["bad", "", "0", "-1"] {
        invoke(
            f.command()
                .env("HEARTBEAT_MAX_AGE_SECONDS", invalid)
                .arg("check-health"),
            1,
        );
    }
    assert!(!f.0.path().join("backups").exists());
}

#[test]
fn capture_and_scheduler_fail_before_transport_without_a_store() {
    let f = Fixture::new();
    f.migrate();
    for command in ["backup", "run", "schedule", "scheduler"] {
        let (_, err) = invoke(
            f.command()
                .env("TELEGRAM_API_ID", "1")
                .env("TELEGRAM_API_HASH", "test-value")
                .env("TELEGRAM_PHONE", "00001")
                .arg(command),
            1,
        );
        assert!(!err.contains("test-value"));
        assert!(!err.contains("unavailable"));
        assert!(!err.contains("panic"));
    }
    assert!(f.0.path().join("beat").is_file());
}

#[tokio::test]
async fn import_and_merge_persist_only_on_apply() {
    let src = Fixture::new();
    let dst = Fixture::new();
    src.migrate();
    dst.migrate();
    fs::write(
        src.0.path().join("result.json"),
        r#"{"id":4,"name":"Synthetic","type":"personal_chat",
        "messages":[{"id":1,"date_unixtime":"0","text":"sample"}]}"#,
    )
    .unwrap();
    let import = ["import", "-p", ".", "--skip-media"];
    let report = src.run(&["import", "-p", ".", "--skip-media", "--dry-run"], 0);
    assert_eq!(
        report,
        "\n[DRY RUN] Import complete:\n  Chats: 1\n  Messages: 1\n  Media files: 0\n  - Synthetic (ID 4): 1 messages, 0 media\n"
    );
    assert!(!src.run(&["list-chats"], 0).contains("Synthetic"));
    src.run(&import, 0);
    assert!(src.run(&["list-chats"], 0).contains("Synthetic"));
    let file = src.0.path().join("backups/telegram_backup.db");
    let merge = |path: &Path, dry: bool, code| {
        let mut cmd = dst.command();
        cmd.args(["merge", "--source"])
            .arg(path)
            .args(["--account", "1"]);
        if dry {
            cmd.arg("--dry-run");
        }
        invoke(&mut cmd, code)
    };
    // An import must not claim the default account. A source identity
    // is independently required by the merge contract.
    assert!(merge(&file, true, 1).1.contains("never logged in"));
    let source = src.db().await;
    sqlx::query("UPDATE accounts SET telegram_user_id=99 WHERE id=1")
        .execute(&source)
        .await
        .unwrap();
    source.close().await;
    let target = dst.db().await;
    sqlx::query("UPDATE accounts SET telegram_user_id=88 WHERE id=1")
        .execute(&target)
        .await
        .unwrap();
    target.close().await;
    assert!(merge(&file, true, 0).0.contains("DRY RUN"));
    assert!(!dst.run(&["list-chats"], 0).contains("Synthetic"));
    assert!(merge(&file, false, 0).0.contains("Merge complete"));
    let pool = dst.db().await;
    let row: (i32, String) = sqlx::query_as("SELECT account_id,text FROM messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(row, (2, "sample".into()));
    pool.close().await;
    let same = dst.0.path().join("backups/telegram_backup.db");
    assert!(merge(&same, false, 1).1.contains("same database"));
}

#[test]
fn import_with_no_room_for_a_file_name_keeps_the_id() {
    let f = Fixture::new();
    f.migrate();
    fs::write(f.0.path().join("note.txt"), "sample").unwrap();
    fs::write(
        f.0.path().join("result.json"),
        r#"{"id":4,"name":"Synthetic","type":"personal_chat",
        "messages":[{"id":1,"date_unixtime":"0","text":"","file":"note.txt"}]}"#,
    )
    .unwrap();
    let mut import = f.command();
    import.env("MEDIA_MAX_FILENAME_BYTES", "-1");
    let (out, _) = invoke(import.args(["import", "-p", "."]), 0);
    assert!(out.contains("Media files: 1"), "{out}");
    let copy = f.0.path().join("backups/media/4/import_4_1");
    assert_eq!(fs::read_to_string(copy).unwrap(), "sample");
}

#[test]
fn unsupported_operations_and_invalid_arguments_fail() {
    let f = Fixture::new();
    f.run(&["status", "--bad-flag"], 2);
    f.run(&["check-health", "--bad-flag"], 2);
    f.run(&["export", "-o", "out.json"], 1);
    assert!(!f.0.path().join("out.json").exists());
    f.run(&["import", "-p", ".", "-c", "9223372036854775808"], 1);
}

#[test]
fn auth_refuses_redirected_qr_and_existing_store_without_opening_transport() {
    let f = Fixture::new();
    fs::create_dir_all(f.0.path().join("session/existing")).unwrap();
    for args in [vec!["auth", "--qr"], vec!["auth"]] {
        let (_, err) = invoke(
            f.command()
                .env("TELEGRAM_API_ID", "1")
                .env("TELEGRAM_API_HASH", "test-value")
                .env("TELEGRAM_PHONE", "00001")
                .env("SESSION_NAME", "existing")
                .args(args),
            1,
        );
        assert!(!err.contains("test-value"));
        assert!(err.contains("Authorization failed"));
        assert!(err.contains("terminal for interactive QR") || err.contains("SESSION_NAME"));
    }
    assert_eq!(
        fs::read_dir(f.0.path().join("session/existing"))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn media_repairs_are_scoped_and_require_a_visible_root() {
    let f = Fixture::new();
    f.migrate();
    assert!(
        f.run(&["check-media", "--repair"], 1)
            .contains("not visible")
    );
    let root = f.0.path().join("backups/media");
    fs::create_dir_all(root.join("4")).unwrap();
    fs::write(root.join("4/back.bin"), b"data").unwrap();
    let pool = f.db().await;
    sqlx::raw_sql(
        "INSERT INTO media (id,chat_id,type,file_path,downloaded,download_attempts) VALUES
        ('a',4,'document','4/missing.bin',1,3),('b',4,'document','4/back.bin',0,1),
        ('c',5,'document','4/other.bin',1,2);",
    )
    .execute(&pool)
    .await
    .unwrap();
    f.run(&["check-media", "-c", "4"], 1);
    let query = "SELECT downloaded,download_attempts FROM media ORDER BY id";
    let before: Vec<(i32, i32)> = sqlx::query_as(query).fetch_all(&pool).await.unwrap();
    assert_eq!(before, [(1, 3), (0, 1), (1, 2)]);
    f.run(&["check-media", "-c", "4", "--repair"], 0);
    let after: Vec<(i32, i32)> = sqlx::query_as(query).fetch_all(&pool).await.unwrap();
    assert_eq!(after, [(0, 0), (1, 1), (1, 2)]);
    pool.close().await;
}

/// Hold the account store of the default session the way a running capture
/// process does, without any Telegram login.
#[cfg(unix)]
fn hold_default_store(root: &Path) -> fs::File {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let store = root.join("session/telegram_backup");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&store)
        .unwrap();
    let mut files = fs::OpenOptions::new();
    files.read(true).write(true).create(true).mode(0o600);
    files.open(store.join("session.sqlite")).unwrap();
    let marker = files.open(store.join("ta-telegram-sqlx-v1")).unwrap();
    marker.try_lock().unwrap();
    marker
}

/// Every file under `root` with its bytes, in path order.
#[cfg(unix)]
fn tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let bytes = fs::read(&path).unwrap();
                files.push((path.strip_prefix(root).unwrap().to_owned(), bytes));
            }
        }
    }
    files.sort();
    files
}

#[cfg(unix)]
async fn media_paths(pool: &sqlx::SqlitePool) -> Vec<Option<String>> {
    sqlx::query_scalar("SELECT file_path FROM media ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

// 9.x #716: backfill-topics takes the store before it resets the cursor, so
// a run refused by its settings or beside a running backup changes nothing.
#[cfg(unix)]
#[tokio::test]
async fn backfill_refused_by_settings_or_a_held_store_changes_nothing() {
    let f = Fixture::new();
    f.migrate();
    let pool = f.db().await;
    sqlx::raw_sql(
        "INSERT INTO chats(id,ref,type,last_synced_message_id) VALUES
        (8,'first','private',12),(9,'second','private',21);",
    )
    .execute(&pool)
    .await
    .unwrap();
    // Media the shared-media migration would shard and the extension repair
    // would rename, if either ran before the stores were held.
    let media = f.0.path().join("backups/media");
    fs::create_dir_all(media.join("_shared")).unwrap();
    fs::create_dir_all(media.join("8")).unwrap();
    fs::write(media.join("_shared/flat"), b"shared").unwrap();
    fs::write(media.join("8/sample.jpg.22.1234"), b"photo").unwrap();
    sqlx::raw_sql(
        "INSERT INTO media(account_id,id,chat_id,file_path,file_name,downloaded)
        VALUES (1,'x',8,'8/sample.jpg.22.1234','sample.jpg',1);",
    )
    .execute(&pool)
    .await
    .unwrap();
    let before = (tree(&media), media_paths(&pool).await);
    let (_, err) = invoke(f.command().args(["backfill-topics", "-c", "8"]), 1);
    assert!(err.contains("missing required Telegram credentials"));
    assert_eq!((tree(&media), media_paths(&pool).await), before);
    let held = hold_default_store(f.0.path());
    let (_, err) = invoke(
        f.command()
            .env("TELEGRAM_API_ID", "1")
            .env("TELEGRAM_API_HASH", "test-value")
            .env("TELEGRAM_PHONE", "00001")
            .args(["backfill-topics", "-c", "8"]),
        1,
    );
    assert!(err.contains("could not resume"), "{err}");
    assert!(err.contains("another Telegram Archive process"), "{err}");
    assert!(!err.contains("test-value"));
    drop(held);
    assert_eq!((tree(&media), media_paths(&pool).await), before);
    let ids: Vec<i64> = sqlx::query_scalar("SELECT last_synced_message_id FROM chats ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(ids, [12, 21]);
    pool.close().await;
}

// 9.x e351b2e9: a refused backup, scheduler or listener says another process
// holds the session and points a standalone listener at schedule.
#[cfg(unix)]
#[test]
fn a_held_session_names_the_other_process_and_points_at_schedule() {
    let f = Fixture::new();
    f.migrate();
    let held = hold_default_store(f.0.path());
    // The standalone listener is the `telegram_archive.listener` entry point.
    let listener = f.0.path().join("telegram_archive.listener");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_telegram-archive"), &listener).unwrap();
    for command in ["backup", "listener", "schedule"] {
        let mut cmd = f.command();
        if command == "listener" {
            cmd = Command::new(&listener);
            cmd.env_clear()
                .current_dir(f.0.path())
                .env("PYTHON_DOTENV_DISABLED", "1")
                .env("TZ", "UTC")
                .env("HEARTBEAT_FILE", f.0.path().join("beat"))
                .env("BACKUP_PATH", f.0.path().join("backups"))
                .env("SESSION_DIR", f.0.path().join("session"));
        } else {
            cmd.arg(command);
        }
        let (_, err) = invoke(
            cmd.env("TELEGRAM_API_ID", "1")
                .env("TELEGRAM_API_HASH", "test-value")
                .env("TELEGRAM_PHONE", "00001")
                .env("SCHEDULE", "0 0 1 1 *"),
            1,
        );
        assert!(
            err.contains("another Telegram Archive process is using this account's session"),
            "{command}: {err}"
        );
        assert!(err.contains("run the schedule command"), "{command}: {err}");
        // The standalone listener says up front that it holds the sessions.
        assert_eq!(
            err.contains("The listener holds the account sessions, so no other process can use them while it runs."),
            command == "listener",
            "{command}: {err}"
        );
        assert!(!err.contains("test-value"));
    }
    drop(held);
    fs::remove_dir_all(f.0.path().join("session/telegram_backup")).unwrap();
    // Without the other process, the refusal is a different one.
    let (_, err) = invoke(
        f.command()
            .env("TELEGRAM_API_ID", "1")
            .env("TELEGRAM_API_HASH", "test-value")
            .env("TELEGRAM_PHONE", "00001")
            .arg("backup"),
        1,
    );
    assert!(!err.contains("another Telegram Archive process"), "{err}");
}

// A first start must preserve a Telethon file that has a pending rollback
// journal and tell the operator why it refused the import.
#[cfg(unix)]
#[tokio::test]
async fn first_backup_refuses_a_hot_telethon_journal_without_publishing_a_store() {
    let f = Fixture::new();
    f.migrate();
    let session = f.0.path().join("session/telegram_backup.session");
    telethon_file(&session).await;
    let journal = f.0.path().join("session/telegram_backup.session-journal");
    fs::write(&journal, b"pending rollback").unwrap();
    let session_before = fs::read(&session).unwrap();
    let journal_before = fs::read(&journal).unwrap();

    let (_, err) = invoke(
        f.command()
            .env("TELEGRAM_API_ID", "1")
            .env("TELEGRAM_API_HASH", "test-value")
            .env("TELEGRAM_PHONE", "00001")
            .arg("backup"),
        1,
    );

    assert!(
        err.contains("a non-empty -journal file is present"),
        "{err}"
    );
    assert!(!f.0.path().join("session/telegram_backup").exists());
    assert_eq!(fs::read(&session).unwrap(), session_before);
    assert_eq!(fs::read(&journal).unwrap(), journal_before);
}

/// A version 7 Telethon session with an authorization key, as 9.x leaves it.
async fn telethon_file(path: &Path) {
    use sqlx::{ConnectOptions, Connection};
    let mut db = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    sqlx::raw_sql(
        "CREATE TABLE version (version integer primary key);
        INSERT INTO version VALUES (7);
        CREATE TABLE sessions (dc_id integer primary key, server_address text, port integer,
            auth_key blob, takeout_id integer);
        CREATE TABLE entities (id integer primary key, hash integer not null, username text,
            phone integer, name text, date integer);
        CREATE TABLE update_state (id integer primary key, pts integer, qts integer,
            date integer, seq integer);",
    )
    .execute(&mut db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO sessions VALUES (2,'149.154.167.51',443,$1,NULL)")
        .bind(vec![7_u8; 256])
        .execute(&mut db)
        .await
        .unwrap();
    db.close().await.unwrap();
}

// v10 takes the 9.x session lock (.tg-archive.lock) only while it imports,
// and v10 imports queue on .tg-archive.import.lock first, so a Telethon
// import is not refused beside a v10 process on the same data directory.
// Only a 9.x holding that lock stops it.
#[cfg(unix)]
#[tokio::test]
async fn telethon_import_runs_beside_v10_and_stops_for_a_running_9x() {
    let f = Fixture::new();
    // Account 1's store, held as a running v10 backup or listener holds it.
    let running = hold_default_store(f.0.path());
    let source = f.0.path().join("old.session");
    telethon_file(&source).await;
    let import = || {
        let mut cmd = f.command();
        for (n, phone) in [(1, "00001"), (2, "00002")] {
            cmd.env(format!("TG_ACCOUNT_{n}_API_ID"), "1")
                .env(format!("TG_ACCOUNT_{n}_API_HASH"), "test-value")
                .env(format!("TG_ACCOUNT_{n}_PHONE_NUMBER"), phone);
        }
        cmd.args(["auth", "import-telethon", "--account", "2", "--from"])
            .arg(&source);
        cmd
    };
    // Control: 9.x holds its lock in the session folder while it runs.
    let nine = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(f.0.path().join("session/.tg-archive.lock"))
        .unwrap();
    nine.try_lock().unwrap();
    let (_, err) = invoke(&mut import(), 1);
    assert!(err.contains("9.x holds .tg-archive.lock"), "{err}");
    assert!(!f.0.path().join("session/telegram_backup_account2").exists());
    drop(nine);
    let (out, err) = invoke(&mut import(), 0);
    assert!(
        out.contains("Account 2: imported the Telethon session"),
        "{out}{err}"
    );
    assert!(f.0.path().join("session/telegram_backup_account2").is_dir());
    let (_, err) = invoke(&mut import(), 1);
    assert!(err.contains("already exists"), "{err}");
    drop(running);
}

#[tokio::test]
async fn html_import_requires_a_chat_and_persists_joined_messages_across_pages() {
    let f = Fixture::new();
    f.migrate();
    fs::write(
        f.0.path().join("messages.html"),
        r#"<div class="page_header"><div class="text bold">Afternoon &amp; Tea</div></div>
        <div class="message default clearfix" id="message11"><div class="body">
          <div class="date details" title="01.09.2025 14:00:00 UTC+01:00"></div>
          <div class="from_name">Visitor</div><div class="text">line<br>one</div>
        </div></div>"#,
    )
    .unwrap();
    fs::write(
        f.0.path().join("messages2.html"),
        r#"<div class="message default clearfix joined" id="message12"><div class="body">
          <div class="date details" title="01.09.2025 14:00:10 UTC+01:00"></div>
          <div class="text">two</div>
        </div></div>"#,
    )
    .unwrap();
    let (_, error) = invoke(f.command().args(["import", "-p", ".", "--dry-run"]), 1);
    assert!(error.contains("--chat-id"), "{error}");
    let args = ["import", "-p", ".", "--chat-id", "-123"];
    let expected = "Import complete:\n  Chats: 1\n  Messages: 2\n  Media files: 0\n  - Afternoon & Tea (ID -123): 2 messages, 0 media\n";
    let (preview, _) = invoke(f.command().args(args).arg("--dry-run"), 0);
    assert_eq!(preview, format!("\n[DRY RUN] {expected}"));
    assert!(!f.run(&["list-chats"], 0).contains("Afternoon & Tea"));
    assert_eq!(f.run(&args, 0), format!("\n{expected}"));
    let db = f.db().await;
    let texts: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id,text FROM messages WHERE account_id=1 AND chat_id=-123 ORDER BY id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(
        texts,
        vec![(11, "line\none".to_owned()), (12, "two".to_owned())]
    );
    db.close().await;
}

#[tokio::test]
async fn html_import_warns_on_stderr_about_a_missing_page() {
    let f = Fixture::new();
    f.migrate();
    let page = |id: i64| {
        format!(
            r#"<div class="message default" id="message{id}"><div class="body">
            <div class="date details" title="01.09.2025 14:00:00 UTC+01:00"></div>
            <div class="text">text</div></div></div>"#
        )
    };
    fs::write(f.0.path().join("messages.html"), page(1)).unwrap();
    fs::write(f.0.path().join("messages3.html"), page(3)).unwrap();
    let (out, err) = invoke(
        f.command().args(["import", "-p", ".", "--chat-id", "-123"]),
        0,
    );
    assert!(out.contains("Messages: 2"), "{out}");
    assert!(
        err.contains("\nwarning: messages2.html is missing from the export\n"),
        "{err}"
    );
}

/// A first `auth` that fails or gets Ctrl+C must not block the next one with
/// the same name. Every connection goes to a local listener, never to Telegram.
#[cfg(unix)]
#[test]
fn a_failed_or_interrupted_auth_leaves_its_session_name_free() {
    let f = Fixture::new();
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = proxy.local_addr().unwrap().port().to_string();
    let store = f.0.path().join("session/synthetic");
    let auth = |port: &str| {
        let mut command = f.command();
        command
            .env("TELEGRAM_API_ID", "1")
            .env("TELEGRAM_API_HASH", "test-value")
            .env("TELEGRAM_PHONE", "00001")
            .env("SESSION_NAME", "synthetic")
            .env("TELEGRAM_PROXY_TYPE", "socks5")
            .env("TELEGRAM_PROXY_ADDR", "127.0.0.1")
            .env("TELEGRAM_PROXY_PORT", port)
            .arg("auth");
        command
    };
    for _ in 0..2 {
        let mut child = auth(&port)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // The login waits for this silent proxy, so its store exists.
        let _connection = proxy.accept().unwrap();
        assert!(store.join("session.sqlite").exists());
        let pid = child.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-INT", &pid])
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(child.wait().unwrap().code(), Some(130));
        assert!(!store.exists());
    }
    drop(proxy);
    for _ in 0..2 {
        let (_, err) = invoke(&mut auth(&port), 1);
        assert!(
            err.contains("Authorization failed for account 1: ") && !err.contains("SESSION_NAME"),
            "{err}"
        );
        assert!(
            !err.contains("test-value") && !err.contains("00001"),
            "{err}"
        );
        assert!(!store.exists());
    }
}

/// The exit status of a child that must end by itself.
#[cfg(unix)]
fn ended(child: &mut std::process::Child) -> std::process::ExitStatus {
    let began = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if began.elapsed() > Duration::from_secs(60) {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("still running after a minute");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Ctrl+C the moment the store folder appears, so while SQLite still creates
/// the store. Each try uses the same name, so the one before left nothing.
#[cfg(unix)]
#[test]
fn ctrl_c_while_the_login_store_is_created_leaves_its_name_free() {
    let f = Fixture::new();
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let store = f.0.path().join("session/synthetic");
    for attempt in 0..10 {
        let mut child = session_command(&f, "auth")
            .env("SESSION_NAME", "synthetic")
            .env("TELEGRAM_PROXY_TYPE", "socks5")
            .env("TELEGRAM_PROXY_ADDR", "127.0.0.1")
            .env(
                "TELEGRAM_PROXY_PORT",
                proxy.local_addr().unwrap().port().to_string(),
            )
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        // Shell built-ins only: they are fast enough to hit the creation.
        let mut sent = Command::new("sh")
            .args([
                "-c",
                "while [ ! -d \"$1\" ]; do kill -0 $2 || exit 1; done; kill -INT $2",
                "sh",
            ])
            .arg(&store)
            .arg(child.id().to_string())
            .spawn()
            .unwrap();
        assert!(ended(&mut sent).success(), "attempt {attempt}");
        assert_eq!(ended(&mut child).code(), Some(130), "attempt {attempt}");
        assert!(!store.exists(), "attempt {attempt}");
    }
}

/// Ctrl+C during a large export deletes the unfinished file, as 9.x does. A
/// second one, or five seconds, ends a command that is blocked on a full pipe.
#[cfg(unix)]
#[tokio::test]
async fn ctrl_c_ends_an_export_without_its_unfinished_file() {
    use std::{process::Stdio, time::Instant};
    let f = Fixture::new();
    f.migrate();
    let db = f.db().await;
    sqlx::raw_sql(
        "INSERT INTO chats (account_id,id,ref,type,title,last_synced_message_id)
         VALUES (1,7,'room','private','synthetic',0);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<60000)
         INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
         SELECT 1,7,i,7,'2024-01-02 12:00:00',printf('%0500d',i),0,0 FROM n;",
    )
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    let folder = f.0.path().join("out");
    fs::create_dir(&folder).unwrap();
    let target = folder.join("chat.json").display().to_string();
    let files = || -> Vec<String> {
        fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    };
    let spawn = |output: &str| {
        let mut command = f.command();
        command
            .args([
                "export-chat",
                "--chat",
                "room",
                "--format",
                "json",
                "--output",
                output,
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        command.spawn().unwrap()
    };
    let interrupt = |child: &std::process::Child| {
        let pid = child.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-INT", &pid])
                .status()
                .unwrap()
                .success()
        );
    };
    let mut child = spawn(&target);
    // Until the first rows are written, one long read can outlast the limit
    // on a slow disk.
    let written = || {
        let entries = fs::read_dir(&folder).unwrap();
        entries
            .map(|entry| entry.unwrap().metadata().map_or(0, |m| m.len()))
            .sum::<u64>()
    };
    let began = Instant::now();
    while written() == 0 {
        assert!(child.try_wait().unwrap().is_none());
        if began.elapsed() > Duration::from_secs(60) {
            child.kill().unwrap();
            panic!("no row was written");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let unfinished = files();
    assert!(
        unfinished.len() == 1
            && unfinished[0].starts_with(".export-")
            && unfinished[0].ends_with(".part"),
        "{unfinished:?}"
    );
    interrupt(&child);
    assert_eq!(ended(&mut child).code(), Some(130));
    assert_eq!(files(), [""; 0], "the unfinished export stayed");
    // Nobody reads this pipe, so the command blocks once it is full.
    for twice in [true, false] {
        let mut child = spawn("-");
        // The first byte shows that rows arrive. Then the pipe fills up.
        let mut pipe = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            std::io::Read::read_exact(&mut pipe, &mut [0]).unwrap();
            tx.send(pipe)
        });
        let Ok(_unread) = rx.recv_timeout(Duration::from_secs(60)) else {
            child.kill().unwrap();
            panic!("no byte arrived");
        };
        std::thread::sleep(Duration::from_secs(2));
        assert!(child.try_wait().unwrap().is_none());
        let began = Instant::now();
        interrupt(&child);
        if twice {
            std::thread::sleep(Duration::from_millis(300));
            assert!(child.try_wait().unwrap().is_none());
            interrupt(&child);
        }
        assert_eq!(ended(&mut child).code(), Some(130));
        let took = began.elapsed();
        if twice {
            assert!(took < Duration::from_secs(4), "second Ctrl+C: {took:?}");
        } else {
            assert!(took > Duration::from_secs(4), "too early: {took:?}");
            assert!(took < Duration::from_secs(9), "no limit: {took:?}");
        }
    }
}

/// A `backup` that gets Ctrl+C while it works deletes its private copies.
#[cfg(unix)]
#[tokio::test]
async fn ctrl_c_ends_a_backup_without_its_temporary_files() {
    let f = Fixture::new();
    f.migrate();
    let folder = f.0.path().join("session");
    fs::create_dir_all(&folder).unwrap();
    telethon_file(&folder.join("synthetic.session")).await;
    let staged = || {
        fs::read_dir(&folder)
            .unwrap()
            .filter(|entry| {
                let name = entry.as_ref().unwrap().file_name();
                name.to_string_lossy().starts_with(".ta-telethon-import-")
            })
            .count()
    };
    // A silent local proxy holds the work. Nothing reaches Telegram.
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut child = session_command(&f, "backup")
        .env("SESSION_NAME", "synthetic")
        .env("TELEGRAM_PROXY_TYPE", "socks5")
        .env("TELEGRAM_PROXY_ADDR", "127.0.0.1")
        .env(
            "TELEGRAM_PROXY_PORT",
            proxy.local_addr().unwrap().port().to_string(),
        )
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let _connection = proxy.accept().unwrap();
    assert_eq!(staged(), 1);
    let pid = child.id().to_string();
    assert!(
        Command::new("kill")
            .args(["-INT", &pid])
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert_eq!(staged(), 0);
}

/// A reader that goes away, as with `| head`, ends the command quietly with
/// exit status 141: no panic and no error line. The help text and a
/// command's own output both go through it.
#[cfg(unix)]
#[test]
fn a_closed_stdout_ends_the_command_quietly() {
    use std::process::Stdio;
    let f = Fixture::new();
    f.migrate();
    for args in [
        &["check-health", "--help"][..],
        &["migrate"][..],
        &["status"][..],
        &["status", "--json"][..],
    ] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let output = f
            .command()
            .args(args)
            .stdin(Stdio::null())
            .stdout(writer)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(141), "{args:?}: {err}");
        assert!(!err.contains("panicked"), "{args:?}: {err}");
        assert!(!err.contains("I/O error"), "{args:?}: {err}");
    }
}

/// `check-health` as the value of `--data-dir` is not the liveness probe, so
/// help for that line must not read the heartbeat settings first.
#[test]
fn check_health_as_an_option_value_does_not_load_heartbeat_settings() {
    let f = Fixture::new();
    let (out, _) = invoke(
        f.base_command().args([
            "--env-file",
            "missing.env",
            "--data-dir",
            "check-health",
            "--help",
        ]),
        0,
    );
    assert!(out.starts_with("usage: archive-tg"), "{out}");
}

/// 9.x module entry points such as `telegram_archive.listener` never read
/// argv, so `--help` there starts the listener with the normal settings
/// instead of printing help with an empty environment.
#[cfg(unix)]
#[test]
fn a_legacy_listener_entry_point_ignores_a_data_dir_argument() {
    let f = Fixture::new();
    let listener = f.0.path().join("telegram_archive.listener");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_telegram-archive"), &listener).unwrap();
    let output = Command::new(&listener)
        .args(["--data-dir", "other"])
        .env_clear()
        .current_dir(f.0.path())
        .env("PYTHON_DOTENV_DISABLED", "1")
        .env("TZ", "UTC")
        .env("TA_CONTAINER_MIGRATE", "1")
        .env("BACKUP_PATH", f.0.path().join("backups"))
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    // The launcher migrates the configured archive, not the argv folder.
    assert!(
        f.0.path().join("backups/telegram_backup.db").is_file(),
        "{log}"
    );
    assert!(!f.0.path().join("other").exists(), "{log}");
}

#[cfg(unix)]
#[test]
fn a_legacy_listener_entry_point_ignores_help() {
    let f = Fixture::new();
    let listener = f.0.path().join("telegram_archive.listener");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_telegram-archive"), &listener).unwrap();
    let run = |extra: &[&str]| {
        let output = Command::new(&listener)
            .args(extra)
            .env_clear()
            .current_dir(f.0.path())
            .env("PYTHON_DOTENV_DISABLED", "1")
            .env("TZ", "UTC")
            .env("BACKUP_PATH", f.0.path().join("backups"))
            .output()
            .unwrap();
        (
            output.status.code(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            // Two runs differ in the time of their log lines.
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .map(|line| {
                    line.find(" - telegram_archive.")
                        .map_or(line, |at| &line[at..])
                })
                .collect::<Vec<_>>()
                .join("\n"),
        )
    };
    let plain = run(&[]);
    assert_ne!(plain.0, Some(0), "{plain:?}");
    assert_eq!(run(&["--help"]), plain);
}

const BUILDING: &str = "Building index ";

/// The first start after the upgrade builds the change-feed indexes, which
/// takes minutes on a large archive. Each build says so before it starts and
/// how long it took after; a start with nothing to build says nothing.
#[tokio::test]
async fn migrate_announces_each_index_it_builds_and_only_then() {
    let f = Fixture::new();
    f.migrate();
    let db = f.db().await;
    sqlx::raw_sql(
        "PRAGMA foreign_keys=OFF;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<10000)
         INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
         SELECT 1,7,i,'2024-01-01 00:00:00',0,0 FROM n;
         DROP INDEX ix_messages_deleted_event_at",
    )
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    let (out, err) = invoke(f.command().arg("migrate"), 0);
    assert!(out.contains("up to date"), "{out}");
    assert_eq!(err.matches(BUILDING).count(), 1, "{err}");
    assert!(
        err.contains("Building index ix_messages_deleted_event_at on messages. This can take several minutes on large archives. Do not stop it."),
        "{err}"
    );
    assert!(
        err.contains("Built index ix_messages_deleted_event_at in "),
        "{err}"
    );
    let (_, err) = invoke(f.command().arg("migrate"), 0);
    assert!(!err.contains(BUILDING), "{err}");
}

/// An operator stops the first start while an index is being built. The
/// archive stays valid at its revision, and the next start builds the
/// index and finishes.
#[cfg(unix)]
#[tokio::test]
async fn an_interrupted_index_build_leaves_a_valid_archive_and_the_next_start_finishes() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;
    const INDEX: &str = "ix_message_versions_event_at";
    for signal in ["INT", "TERM", "KILL"] {
        let f = Fixture::new();
        f.migrate();
        let db = f.db().await;
        // Enough rows that the build is still running when the signal lands.
        sqlx::raw_sql(
            "PRAGMA foreign_keys=OFF;
             DROP INDEX ix_message_versions_event_at;
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<1000000)
             INSERT INTO message_versions(account_id,message_id,chat_id,date,change_hash,captured_at)
             SELECT 1,i,7,'2024-01-01 00:00:00','h'||i,'2024-01-01 00:00:00.'||printf('%06d',i%1000000)
             FROM n;",
        )
        .execute(&db)
        .await
        .unwrap();
        db.close().await;

        // A job a non-interactive shell starts in the background inherits
        // SIGINT ignored, and so would this child. Restore the default
        // actions first, as a terminal or a container runtime gives them.
        let inner = f.command();
        let mut wrapped = Command::new("/usr/bin/perl");
        wrapped.env_clear();
        for (key, value) in inner.get_envs() {
            if let Some(value) = value {
                wrapped.env(key, value);
            }
        }
        if let Some(dir) = inner.get_current_dir() {
            wrapped.current_dir(dir);
        }
        let mut child = wrapped
            .args([
                "-e",
                "$SIG{$_} = 'DEFAULT' for qw(INT TERM); exec { $ARGV[0] } @ARGV or exit 127",
            ])
            .arg(inner.get_program())
            .args(inner.get_args())
            .arg("migrate")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Started before the build, so the signal costs no process start:
        // the shell's own kill runs as soon as it reads a line.
        let mut killer = Command::new("sh")
            .args(["-c", &format!("read go && kill -s {signal} {}", child.id())])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        let announced = lines
            .by_ref()
            .map_while(Result::ok)
            .any(|line| line.starts_with(&format!("{BUILDING}{INDEX}")));
        assert!(announced, "{signal}: the build was never announced");
        writeln!(killer.stdin.take().unwrap(), "go").unwrap();
        assert!(killer.wait().unwrap().success());
        let rest: Vec<String> = lines.map_while(Result::ok).collect();
        let status = child.wait().unwrap();
        assert!(
            !status.success(),
            "{signal}: the build finished first: {rest:?}"
        );

        let db = f.db().await;
        let check: String = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(check, "ok", "{signal}");
        let built: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='index' AND name=$1)",
        )
        .bind(INDEX)
        .fetch_one(&db)
        .await
        .unwrap();
        assert!(!built, "{signal}: a stopped build left the index");
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM message_versions")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(rows, 1000000, "{signal}");
        db.close().await;
        assert_eq!(stamp(&f).await.as_deref(), Some(ta_db::HEAD), "{signal}");

        let (out, err) = invoke(f.command().arg("migrate"), 0);
        assert!(out.contains("up to date"), "{signal}: {out}");
        assert!(
            err.contains(&format!("Built index {INDEX} in ")),
            "{signal}: {err}"
        );
        let (_, err) = invoke(f.command().arg("migrate"), 0);
        assert!(!err.contains(BUILDING), "{signal}: {err}");
    }
}

/// Drop one change-feed index and add rows, so the next migrate has real
/// work to do.
async fn missing_index_with_rows(f: &Fixture) {
    let db = f.db().await;
    sqlx::raw_sql(
        "PRAGMA foreign_keys=OFF;
         DROP INDEX ix_message_versions_event_at;
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<200000)
         INSERT INTO message_versions(account_id,message_id,chat_id,date,change_hash,captured_at)
         SELECT 1,i,7,'2024-01-01 00:00:00','h'||i,'2024-01-01 00:00:00.'||printf('%06d',i%1000000)
         FROM n;",
    )
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
}

/// The image's health check reads only the scheduler heartbeat, and the
/// container migrates before the scheduler starts. While it works, the
/// launcher's migrate keeps that file fresh. An explicit `migrate` leaves
/// the heartbeat to the scheduler.
#[tokio::test]
async fn a_container_migrate_writes_the_heartbeat_while_it_works() {
    let f = Fixture::new();
    f.migrate();
    let beat = f.0.path().join("beat");
    missing_index_with_rows(&f).await;
    invoke(f.command().arg("migrate"), 0);
    assert!(!beat.exists(), "a plain migrate wrote the heartbeat");

    drop_event_index(&f).await;
    let before = SystemTime::now() - Duration::from_secs(1);
    // The launcher migrates before the command, which then fails on the
    // missing login, as the image's first start does without settings.
    let (_, err) = invoke(
        f.command()
            .env("TA_CONTAINER_MIGRATE", "1")
            .args(["status", "--json"]),
        1,
    );
    assert!(
        err.contains("Built index ix_message_versions_event_at"),
        "{err}"
    );
    let written = fs::metadata(&beat).unwrap().modified().unwrap();
    assert!(written >= before, "{written:?}");
    let epoch: i64 = fs::read_to_string(&beat).unwrap().parse().unwrap();
    assert!(epoch > 0);
}

async fn drop_event_index(f: &Fixture) {
    let db = f.db().await;
    sqlx::query("DROP INDEX ix_message_versions_event_at")
        .execute(&db)
        .await
        .unwrap();
    db.close().await;
}

/// The heartbeat shows progress, not a running clock: a container migrate
/// that waits on another writer's lock writes nothing, so the health check
/// turns unhealthy. Once the lock is gone, it works and writes it.
#[tokio::test]
async fn a_container_migrate_stuck_on_a_lock_writes_no_heartbeat() {
    let f = Fixture::new();
    f.migrate();
    let beat = f.0.path().join("beat");
    missing_index_with_rows(&f).await;
    let db = f.db().await;
    let mut writer = db.acquire().await.unwrap();
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *writer)
        .await
        .unwrap();
    let mut child = f
        .command()
        .env("TA_CONTAINER_MIGRATE", "1")
        .env("DATABASE_TIMEOUT", "120")
        .args(["status", "--json"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(child.try_wait().unwrap().is_none(), "migrate did not wait");
    assert!(
        !beat.exists(),
        "a migrate waiting on a lock wrote the heartbeat"
    );
    sqlx::query("COMMIT").execute(&mut *writer).await.unwrap();
    drop(writer);
    db.close().await;
    child.wait().unwrap();
    assert!(beat.exists(), "the migrate never wrote the heartbeat");
}

const URL_WARNINGS: [&str; 2] = [
    "EVENT_WEBHOOK_URL requires an HTTP(S) hostname - event webhook disabled",
    "TRANSCRIPTION_URL requires an HTTP(S) hostname, transcription disabled",
];

fn bad_urls(cmd: &mut Command) -> &mut Command {
    cmd.env("EVENT_WEBHOOK_ENABLED", "true")
        .env("EVENT_WEBHOOK_URL", "notaurl")
        .env("TRANSCRIPTION_ENABLED", "true")
        .env("TRANSCRIPTION_URL", "notaurl")
}

#[track_caller]
fn assert_warned_once(output: &str) {
    let counts = URL_WARNINGS.map(|warning| output.matches(warning).count());
    assert_eq!(counts, [1, 1], "{output}");
}

#[test]
fn a_command_prints_each_config_warning_once() {
    let f = Fixture::new();
    f.migrate();
    let (stdout, stderr) = invoke(bad_urls(&mut f.command()).arg("stats"), 0);
    assert!(stdout.contains("Chats (per account): "), "{stdout}");
    assert_warned_once(&format!("{stdout}{stderr}"));
    // As in 9.x, each is a line of the log, and LOG_LEVEL can hide it.
    for warning in URL_WARNINGS {
        let line = format!(" - telegram_archive.config - WARNING - {warning}");
        assert!(stderr.contains(&line), "{stderr}");
    }
    let mut quiet = f.command();
    bad_urls(&mut quiet).env("LOG_LEVEL", "ERROR").arg("stats");
    let (_, stderr) = invoke(&mut quiet, 0);
    assert!(!stderr.contains("requires an HTTP(S)"), "{stderr}");
}

/// The settings load once more for the database warnings of `migrate`. That
/// must not repeat the warning about a .env that a container does not read.
#[test]
fn a_container_names_its_unused_dotenv_once() {
    let f = Fixture::new();
    fs::write(f.0.path().join(".env"), "DB_TYPE=sqlite\n").unwrap();
    for command in ["migrate", "stats"] {
        let mut cmd = f.command();
        cmd.env_remove("PYTHON_DOTENV_DISABLED")
            .env("TA_CONTAINER", "1");
        let (_, err) = invoke(cmd.arg(command), 0);
        let count = err.matches("are not used in a container.").count();
        assert_eq!(count, 1, "{command}: {err}");
    }
}

#[test]
fn a_backup_without_credentials_prints_each_config_warning_once() {
    let f = Fixture::new();
    let (stdout, stderr) = invoke(bad_urls(&mut f.command()).arg("backup"), 1);
    let output = format!("{stdout}{stderr}");
    assert_warned_once(&output);
    let error = output
        .find("missing required Telegram credentials")
        .unwrap_or_else(|| panic!("{output}"));
    for warning in URL_WARNINGS {
        assert!(output.find(warning).unwrap() < error, "{output}");
    }
}

// The config commands take no --data-dir, so the folders come from the
// environment. The exit code and the command's own output prove that it ran.
fn config_command(args: &[&str]) -> (String, String) {
    let f = Fixture::new();
    let backups = f.0.path().join("backups");
    fs::create_dir(&backups).unwrap();
    invoke(
        bad_urls(&mut f.base_command())
            .env("BACKUP_PATH", &backups)
            .env("SESSION_DIR", f.0.path().join("session"))
            .env("TELEGRAM_API_ID", "123456789")
            .env("TELEGRAM_API_HASH", "fixture")
            .env("TELEGRAM_PHONE", "+10000000000")
            .arg("config")
            .args(args),
        0,
    )
}

#[test]
fn config_check_prints_each_config_warning_once() {
    let (stdout, stderr) = config_command(&["check"]);
    assert!(
        stdout.contains("config check (backup): valid (0 errors, "),
        "{stdout}{stderr}"
    );
    assert_warned_once(&format!("{stdout}{stderr}"));
}

#[test]
fn config_show_prints_each_config_warning_once() {
    let (stdout, stderr) = config_command(&["show"]);
    // The table, not the settings that `migrate` and `show --json` print.
    let rows: Vec<Vec<&str>> = stdout
        .lines()
        .map(|line| line.split_whitespace().collect())
        .collect();
    assert_eq!(rows[0], ["SETTING", "VALUE", "SOURCE"], "{stdout}{stderr}");
    assert!(
        rows.contains(&vec!["TELEGRAM_API_ID", "123456789", "environment"]),
        "{stdout}{stderr}"
    );
    assert_warned_once(&format!("{stdout}{stderr}"));
}

#[test]
fn config_migrate_prints_each_config_warning_once() {
    let (stdout, stderr) = config_command(&["migrate"]);
    assert!(
        stdout.contains("# Printed by `archive-tg config migrate` from the backup settings."),
        "{stdout}{stderr}"
    );
    assert_warned_once(&format!("{stdout}{stderr}"));
}

#[test]
fn config_show_json_lists_each_config_warning_once() {
    let (stdout, stderr) = config_command(&["show", "--json"]);
    let shown: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(shown["errors"], serde_json::json!([]), "{stdout}");
    let listed = shown["warnings"].as_array().unwrap();
    let counts = URL_WARNINGS.map(|warning| listed.iter().filter(|w| *w == warning).count());
    assert_eq!(counts, [1, 1], "{stdout}");
    // The array is the only place: nothing repeats them on stderr.
    assert_warned_once(&format!("{stdout}{stderr}"));
}

/// As in 9.15.1, `--data-dir` without a command creates the folders and prints
/// the help. The settings are not read, so a bad one does not matter.
#[test]
fn help_for_a_missing_command_ignores_the_settings() {
    let f = Fixture::new();
    let mut cmd = f.base_command();
    bad_urls(&mut cmd)
        .env("TELEGRAM_API_ID", "bad")
        .args(["--data-dir", "selected"]);
    let (stdout, stderr) = invoke(&mut cmd, 0);
    assert!(stdout.starts_with("usage: archive-tg"), "{stdout}");
    assert_eq!(stderr, "");
    for folder in ["backups", "session"] {
        assert!(f.0.path().join("selected").join(folder).is_dir());
    }
}

/// #983: a --data-dir typo in a container prints "Created a new, empty archive
/// at <path>." exactly once on first creation, prints neither "Building index "
/// nor "Built index " on a brand-new empty archive, and does not repeat the
/// creation line on a second run.
#[tokio::test]
async fn data_dir_typo_in_container_names_database_and_skips_index_noise() {
    let f = Fixture::new();
    let typo = f.0.path().join("typo");
    std::fs::create_dir_all(&typo).unwrap();
    let mut cmd = f.command();
    cmd.env("TA_CONTAINER_MIGRATE", "1")
        .args(["--data-dir", typo.to_str().unwrap(), "stats"]);
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let err = String::from_utf8_lossy(&output.stderr);
    let expected = Path::new("typo").join("backups").join("telegram_backup.db");
    let suffix = format!("{}.", expected.display());
    let created_lines = err
        .lines()
        .filter(|line| {
            line.starts_with("Created a new, empty archive at ") && line.ends_with(&suffix)
        })
        .count();
    assert_eq!(
        created_lines, 1,
        "expected exactly one creation line ending with {suffix}: {err}"
    );
    assert!(
        !err.contains("Building index ") && !err.contains("Built index "),
        "new empty archive printed index-building noise: {err}"
    );

    let mut second = f.command();
    second
        .env("TA_CONTAINER_MIGRATE", "1")
        .args(["--data-dir", typo.to_str().unwrap(), "stats"]);
    let second_out = second.output().unwrap();
    assert!(second_out.status.success(), "{second_out:?}");
    let second_err = String::from_utf8_lossy(&second_out.stderr);
    assert!(
        !second_err.contains("Created a new, empty archive"),
        "second run on existing archive repeated creation line: {second_err}"
    );
}

/// The migration before a command and the command itself open the same
/// database. One line names it. An explicit migration names it too.
#[test]
fn the_container_names_the_database_once() {
    let f = Fixture::new();
    for command in ["stats", "stats", "migrate"] {
        let (_, err) = invoke(f.command().env("TA_CONTAINER_MIGRATE", "1").arg(command), 0);
        let lines = err.lines().filter(|line| line.contains("Database: "));
        assert_eq!(lines.count(), 1, "{command}: {err}");
    }
}

/// A path is untrusted text: a line break in it must not start a new log line.
#[cfg(unix)]
#[test]
fn a_new_archive_line_holds_no_control_characters() {
    let f = Fixture::new();
    let (_, err) = invoke(
        f.command()
            .env("TA_CONTAINER_MIGRATE", "1")
            .env("DATABASE_PATH", f.0.path().join("a\nforged\u{1b}[31m.db"))
            .arg("stats"),
        0,
    );
    let created = err
        .lines()
        .find(|line| line.contains("Created a new, empty archive at "))
        .unwrap();
    assert!(created.ends_with("a forged [31m.db."), "{err:?}");
    assert!(!err.contains('\u{1b}'), "{err:?}");
}

/// As in 9.15.1, the folders of `--data-dir` exist before the search for .env,
/// so a .env that is a link through them is read on the first run.
#[cfg(unix)]
#[test]
fn a_dotenv_link_through_a_new_data_dir_is_read() {
    let f = Fixture::new();
    let root = f.0.path();
    fs::write(root.join("settings"), "DATABASE_PATH=linked.db\n").unwrap();
    std::os::unix::fs::symlink("new/backups/../../settings", root.join(".env")).unwrap();
    invoke(
        f.base_command().env_remove("PYTHON_DOTENV_DISABLED").args([
            "--data-dir",
            "new",
            "migrate",
        ]),
        0,
    );
    assert!(root.join("linked.db").is_file());
    assert!(root.join("new/session").is_dir());
}

/// #984: config show --json must report the same validity verdict as config check
/// when required Telegram credentials are missing.
#[test]
fn config_show_json_is_invalid_without_telegram_credentials() {
    let f = Fixture::new();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_telegram-archive"));
    cmd.current_dir(f.0.path()).env_clear();
    for key in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    cmd.env("TZ", "UTC")
        .env("TA_CONTAINER", "1")
        .env("BACKUP_PATH", f.0.path().join("backups"))
        .args(["config", "show", "--all", "--json"]);
    let output = cmd.output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(1),
        "expected exit 1, got {:?}: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout)
    );
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["valid"], Value::Bool(false), "{json}");
    let errors = json["errors"].as_array().unwrap();
    assert!(
        errors.iter().any(|e| e
            .as_str()
            .is_some_and(|s| s.contains("missing required Telegram credentials"))),
        "missing credential error in {json}"
    );
    assert!(
        json.get("settings").is_none(),
        "settings must be withheld: {json}"
    );
}

/// F1: a venv .env under a directory whose name contains `_FILE` must use a
/// fixed source label (`.env (beside the venv)`), name the path once in a
/// notice, and never hide values or emit `# <NAME>_FILE=` lines.
#[test]
fn venv_dotenv_in_dir_containing_file_does_not_hide_values_or_leak_path() {
    let f = Fixture::new();
    let project = f.0.path().join("MY_FILES");
    let bin_dir = if cfg!(windows) {
        project.join(".venv").join("Scripts")
    } else {
        project.join(".venv").join("bin")
    };
    std::fs::create_dir_all(&bin_dir).unwrap();
    let exe_src = Path::new(env!("CARGO_BIN_EXE_telegram-archive"));
    let exe_dst = bin_dir.join(exe_src.file_name().unwrap());
    std::fs::copy(exe_src, &exe_dst).unwrap();
    std::fs::write(
        project.join(".env"),
        "TELEGRAM_API_ID=12345\nTELEGRAM_API_HASH=0123456789abcdef0123456789abcdef\nTELEGRAM_PHONE=+15550100\nBATCH_SIZE=8\n",
    )
    .unwrap();
    let workdir = f.0.path().join("elsewhere");
    std::fs::create_dir_all(&workdir).unwrap();

    let run = |args: &[&str]| {
        let mut cmd = std::process::Command::new(&exe_dst);
        cmd.current_dir(&workdir).env_clear();
        for key in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }
        cmd.env("TZ", "UTC").args(args);
        cmd.output().unwrap()
    };

    let show = run(&["config", "show", "--json"]);
    assert!(
        show.status.success(),
        "config show failed: stdout={} stderr={}",
        String::from_utf8_lossy(&show.stdout),
        String::from_utf8_lossy(&show.stderr)
    );
    let json: Value = serde_json::from_slice(&show.stdout).unwrap();
    let batch = json["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "BATCH_SIZE")
        .unwrap_or_else(|| panic!("BATCH_SIZE missing in {json}"));
    assert_eq!(batch["value"], "8", "BATCH_SIZE hidden or wrong: {batch}");
    assert_eq!(
        batch["source"], ".env (beside the venv)",
        "source leaked host path or wrong label: {batch}"
    );
    let stderr = String::from_utf8_lossy(&show.stderr);
    let expected_suffix = Path::new("MY_FILES").join(".env");
    assert!(
        stderr.contains(&expected_suffix.display().to_string()),
        "stderr notice did not name {}: {stderr}",
        expected_suffix.display()
    );

    let migrate = run(&["config", "migrate"]);
    assert!(migrate.status.success(), "{migrate:?}");
    let mig_out = String::from_utf8_lossy(&migrate.stdout);
    assert!(
        mig_out.contains("\nBATCH_SIZE=8\n") && !mig_out.contains("# BATCH_SIZE_FILE="),
        "config migrate treated venv .env under MY_FILES as _FILE: {mig_out}"
    );
}

/// F3 (#960): end-to-end check that a binary installed in a venv loads
/// `<project>/.env` when run from another directory without `./.env`, and
/// that a local `./.env` in the working directory takes precedence.
#[test]
fn venv_dotenv_loads_end_to_end_and_cwd_dotenv_wins() {
    let f = Fixture::new();
    let project = f.0.path().join("project");
    let bin_dir = if cfg!(windows) {
        project.join(".venv").join("Scripts")
    } else {
        project.join(".venv").join("bin")
    };
    std::fs::create_dir_all(&bin_dir).unwrap();
    let exe_src = Path::new(env!("CARGO_BIN_EXE_telegram-archive"));
    let exe_dst = bin_dir.join(exe_src.file_name().unwrap());
    std::fs::copy(exe_src, &exe_dst).unwrap();
    std::fs::write(
        project.join(".env"),
        "TELEGRAM_API_ID=12345\nTELEGRAM_API_HASH=0123456789abcdef0123456789abcdef\nTELEGRAM_PHONE=+15550100\nBATCH_SIZE=42\n",
    )
    .unwrap();
    let workdir = f.0.path().join("elsewhere");
    std::fs::create_dir_all(&workdir).unwrap();

    let run = || {
        let mut cmd = std::process::Command::new(&exe_dst);
        cmd.current_dir(&workdir).env_clear();
        for key in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }
        cmd.env("TZ", "UTC").args(["config", "show", "--json"]);
        cmd.output().unwrap()
    };

    // Without ./.env in cwd, project/.env beside the venv is loaded.
    let from_venv = run();
    assert!(from_venv.status.success(), "{from_venv:?}");
    let json: Value = serde_json::from_slice(&from_venv.stdout).unwrap();
    let batch = json["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "BATCH_SIZE")
        .unwrap_or_else(|| panic!("BATCH_SIZE missing in {json}"));
    assert_eq!(batch["value"], "42", "{batch}");
    assert_eq!(batch["source"], ".env (beside the venv)", "{batch}");

    // With ./.env in cwd, the !./.env guard lets ./.env win.
    std::fs::write(
        workdir.join(".env"),
        "TELEGRAM_API_ID=12345\nTELEGRAM_API_HASH=0123456789abcdef0123456789abcdef\nTELEGRAM_PHONE=+15550100\nBATCH_SIZE=77\n",
    )
    .unwrap();
    let from_cwd = run();
    assert!(from_cwd.status.success(), "{from_cwd:?}");
    let json: Value = serde_json::from_slice(&from_cwd.stdout).unwrap();
    let batch = json["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "BATCH_SIZE")
        .unwrap_or_else(|| panic!("BATCH_SIZE missing in {json}"));
    assert_eq!(batch["value"], "77", "{batch}");
    assert_eq!(batch["source"], ".env", "{batch}");
    let stderr = String::from_utf8_lossy(&from_cwd.stderr);
    assert!(
        !stderr.contains("beside the venv"),
        "cwd .env should suppress venv notice: {stderr}"
    );
}

/// F4 (#983): native commands log the database location when opening the
/// archive (matching 9.15.1 db/base.py:128 logger.info), and stay quiet at
/// LOG_LEVEL=ERROR so parity/commands stderr stays clean.
#[tokio::test]
async fn native_stats_logs_database_location_unless_log_level_error() {
    let f = Fixture::new();
    let db_path = f.0.path().join("backups").join("telegram_backup.db");
    let db = ta_db::Database::connect(&ta_db::sqlite_url(&db_path).unwrap())
        .await
        .unwrap();
    db.migrate().await.unwrap();
    db.close().await;

    let mut cmd = f.command();
    cmd.args(["stats"]);
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let err = String::from_utf8_lossy(&output.stderr);
    let expected = Path::new("backups").join("telegram_backup.db");
    assert!(
        err.matches(" - telegram_archive.db.base - INFO - Database: ")
            .count()
            == 1
            && err.contains(&expected.display().to_string()),
        "native stats did not log database location {}: {err}",
        expected.display()
    );

    let mut quiet = f.command();
    quiet.env("LOG_LEVEL", "ERROR").args(["stats"]);
    let quiet_out = quiet.output().unwrap();
    assert!(quiet_out.status.success(), "{quiet_out:?}");
    let quiet_err = String::from_utf8_lossy(&quiet_out.stderr);
    assert!(
        !quiet_err.contains("Database:"),
        "LOG_LEVEL=ERROR should suppress Database location line: {quiet_err}"
    );
}

/// As in 9.16.0, each start line has its own level.
#[test]
fn log_level_selects_the_start_lines_and_each_comes_once() {
    let f = Fixture::new();
    f.migrate();
    let shown = |level: &str| {
        let (_, err) = invoke(
            session_command(&f, "schedule")
                .env("LOG_LEVEL", level)
                .env("EXCLUDE_DELETE_EXISTING", "true"),
            1,
        );
        let lines: Vec<_> = err
            .lines()
            .filter_map(|line| line.split_once(" - telegram_archive."))
            .map(|(time, line)| {
                assert_eq!(time.len(), "2026-01-01 00:00:00".len(), "{err}");
                line.to_owned()
            })
            .collect();
        let count = |text: &str| lines.iter().filter(|line| line.starts_with(text)).count();
        let settings = [
            "Telegram Backup Automation",
            "Backup path: ",
            "Download media: ",
            "Chat types: ",
            "Capture scope [account 1]: ",
        ]
        .map(|text| count(&format!("scheduler - INFO - {text}")));
        [
            settings.iter().sum(),
            count("config - INFO - Configuration loaded successfully"),
            count("scheduler - INFO - Capture mode: "),
            count("config - WARNING - EXCLUDE_DELETE_EXISTING deletes"),
        ]
    };
    assert_eq!(shown("INFO"), [5, 1, 1, 1]);
    assert_eq!(shown("WARNING"), [0, 0, 0, 1]);
    assert_eq!(shown("ERROR"), [0, 0, 0, 0]);
}

/// F6 (#960): when PYTHON_DOTENV_DISABLED is truthy (9.x parity), the venv
/// .env fallback is skipped.
#[test]
fn python_dotenv_disabled_skips_venv_dotenv() {
    let f = Fixture::new();
    let project = f.0.path().join("project");
    let bin_dir = if cfg!(windows) {
        project.join(".venv").join("Scripts")
    } else {
        project.join(".venv").join("bin")
    };
    std::fs::create_dir_all(&bin_dir).unwrap();
    let exe_src = Path::new(env!("CARGO_BIN_EXE_telegram-archive"));
    let exe_dst = bin_dir.join(exe_src.file_name().unwrap());
    std::fs::copy(exe_src, &exe_dst).unwrap();
    std::fs::write(project.join(".env"), "BATCH_SIZE=42\n").unwrap();
    let workdir = f.0.path().join("elsewhere");
    std::fs::create_dir_all(&workdir).unwrap();

    let mut cmd = std::process::Command::new(&exe_dst);
    cmd.current_dir(&workdir).env_clear();
    for key in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    cmd.env("TZ", "UTC")
        .env("PYTHON_DOTENV_DISABLED", "1")
        .env("TELEGRAM_API_ID", "12345")
        .env("TELEGRAM_API_HASH", "0123456789abcdef0123456789abcdef")
        .env("TELEGRAM_PHONE", "+15550100")
        .args(["config", "show", "--json"]);
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    let batch = json["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "BATCH_SIZE");
    assert!(
        batch.is_none(),
        "PYTHON_DOTENV_DISABLED=1 should skip venv .env, got {batch:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("beside the venv"),
        "PYTHON_DOTENV_DISABLED=1 should not emit venv notice: {stderr}"
    );
}

fn session_command(f: &Fixture, command: &str) -> Command {
    let mut cmd = f.command();
    #[cfg(windows)]
    for key in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.env("TELEGRAM_API_ID", "1")
        .env("TELEGRAM_API_HASH", "test-value")
        .env("TELEGRAM_PHONE", "00001")
        .arg(command);
    cmd
}

/// The date of a log line, `schedule` and `status` follow one zone file. The
/// image test does the same with a file mounted over /etc/localtime.
#[cfg(unix)]
#[tokio::test]
async fn log_dates_schedule_and_status_agree_with_a_zone_file() {
    let f = Fixture::new();
    f.migrate();
    let db = f.db().await;
    sqlx::raw_sql(
        "INSERT INTO metadata(key,value) VALUES
         ('last_backup_time','2026-01-01T00:00:00'),('stats_calculated_at','2026-01-01T00:01:00')",
    )
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    let file = f.0.path().join("zone");
    fs::write(&file, jiff_tzdb::get("Asia/Kolkata").unwrap().1).unwrap();
    let file = file.to_str().unwrap();
    for tz in [file.to_owned(), format!(":{file}")] {
        // A log line has no part of a second.
        let start = chrono::Utc::now() - chrono::Duration::seconds(1);
        let (_, err) = invoke(session_command(&f, "schedule").env("TZ", &tz), 1);
        let end = chrono::Utc::now();
        let line = " - telegram_archive.scheduler - INFO - SCHEDULE uses the system's local time, now UTC+05:30.";
        let time = err.lines().find_map(|text| text.strip_suffix(line));
        let time = time.unwrap_or_else(|| panic!("{err}"));
        let local = chrono::NaiveDateTime::parse_from_str(time, "%F %T").unwrap();
        let time = (local - chrono::Duration::minutes(330)).and_utc();
        assert!(start <= time && time <= end, "{start} {time} {end}");

        let mut status = f.command();
        status.env("TZ", &tz).env("SCHEDULE", "30 2 * * *");
        let (out, _) = invoke(status.args(["status", "--json"]), 1);
        assert!(
            out.contains("expected at") && out.contains("T21:00:00+00:00"),
            "{out}"
        );
    }
}

#[test]
fn missing_session_points_to_login() {
    let f = Fixture::new();
    f.migrate();
    for command in ["schedule", "backup"] {
        let (_, err) = invoke(&mut session_command(&f, command), 1);
        assert!(
            err.contains("Session not authorized")
                && err.contains("archive-tg auth")
                && err.contains("/getting-started/telegram-login/")
                && err.contains("docker compose run --rm telegram-backup auth")
                && !err.contains("unused session name")
                && !err.contains("ConnectFailed"),
            "{err}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn schedule_names_the_refused_session_and_wal() {
    let f = Fixture::new();
    f.migrate();
    let folder = f.0.path().join("session");
    fs::create_dir_all(&folder).unwrap();
    telethon_file(&folder.join("telegram_backup.session")).await;
    fs::write(folder.join("telegram_backup.session-wal"), []).unwrap();
    let (_, err) = invoke(&mut session_command(&f, "schedule"), 1);
    assert!(
        err.contains("session/telegram_backup.session")
            && err.contains("-wal")
            && !err.contains("ConnectFailed"),
        "{err}"
    );
}

#[cfg(unix)]
#[test]
fn loose_store_modes_are_tightened_before_resume() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    f.migrate();
    drop(hold_default_store(f.0.path()));
    let dir = f.0.path().join("session/telegram_backup");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    let (_, err) = invoke(&mut session_command(&f, "backup"), 1);
    // This empty synthetic store has no login. Opening it still repairs its mode.
    assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(err.matches("Tightened session store").count(), 1, "{err}");
    assert!(
        err.contains("session/telegram_backup") && err.contains("from 0755 to 0700"),
        "{err}"
    );
}

#[test]
fn explicit_import_rejects_damaged_file_by_name() {
    let f = Fixture::new();
    let source = f.0.path().join("broken.session");
    fs::write(&source, vec![0xa5; 3000]).unwrap();
    let (_, err) = invoke(
        session_command(&f, "auth")
            .args(["import-telethon", "--from"])
            .arg(&source),
        1,
    );
    assert!(
        err.contains("broken.session") && err.contains("damaged") && err.contains("Telethon"),
        "{err}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn explicit_import_names_an_unwritable_session_folder() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let source = f.0.path().join("test.session");
    telethon_file(&source).await;
    let folder = f.0.path().join("session");
    fs::create_dir_all(&folder).unwrap();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
    if fs::File::create(folder.join("probe")).is_ok() {
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let (_, err) = invoke(
        session_command(&f, "auth")
            .args(["import-telethon", "--from"])
            .arg(source),
        1,
    );
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        err.contains("session/") && err.contains("Permission denied") && err.contains("UID"),
        "{err}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn queued_import_explains_the_wait_once_before_unlock() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    let f = Fixture::new();
    let source = f.0.path().join("test.session");
    telethon_file(&source).await;
    let folder = f.0.path().join("session");
    fs::create_dir_all(&folder).unwrap();
    let lock = fs::File::create(folder.join(".tg-archive.import.lock")).unwrap();
    lock.try_lock().unwrap();
    let mut child = session_command(&f, "auth")
        .args(["import-telethon", "--from"])
        .arg(source)
        .stderr(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let (send, receive) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut count = 0;
        for line in BufReader::new(stderr).lines() {
            if line.unwrap().contains(".tg-archive.import.lock") {
                count += 1;
                let _ = send.send(());
            }
        }
        count
    });
    let announced = receive.recv_timeout(Duration::from_secs(2));
    lock.unlock().unwrap();
    assert!(child.wait().unwrap().success());
    let count = reader.join().unwrap();
    announced.expect("no import lock notice while queued");
    assert_eq!(count, 1);
}

#[tokio::test]
async fn pending_index_is_visible_before_a_quiet_small_rebuild() {
    let f = Fixture::new();
    f.migrate();
    drop_event_index(&f).await;
    let (status, notice) = invoke(f.command().args(["migrate", "--status"]), 0);
    assert_eq!(status, "044 (head)\n");
    assert!(
        notice
            .lines()
            .any(|line| line == "1 index pending: ix_message_versions_event_at"),
        "{notice}"
    );
    let (_, err) = invoke(f.command().arg("migrate"), 0);
    assert!(!err.contains("several minutes"), "{err}");
    assert!(
        err.contains("Built index ix_message_versions_event_at"),
        "{err}"
    );
}

#[test]
fn empty_archive_skips_large_index_warnings() {
    let f = Fixture::new();
    let (_, err) = invoke(f.command().arg("migrate"), 0);
    assert!(!err.contains("several minutes"), "{err}");
}

#[cfg(unix)]
#[tokio::test]
async fn pending_index_keeps_alembic_current_stdout_stable() {
    let f = Fixture::new();
    f.migrate();
    drop_event_index(&f).await;
    let (status, notice) = alembic_current(&f);
    assert_eq!(status, "044 (head)\n");
    assert!(
        notice.contains("1 index pending: ix_message_versions_event_at\n"),
        "{notice}"
    );
}

#[cfg(unix)]
fn alembic_current(f: &Fixture) -> (String, String) {
    let bin = Path::new(env!("CARGO_BIN_EXE_telegram-archive"))
        .parent()
        .unwrap();
    invoke(
        Command::new("/bin/sh")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../docker/start-archive.sh"
            ))
            .args(["alembic", "current"])
            .current_dir(f.0.path())
            .env("PATH", bin)
            .env("PYTHON_DOTENV_DISABLED", "1")
            .env("DATABASE_URL", "sqlite:///backups/telegram_backup.db"),
        0,
    )
}

#[cfg(unix)]
#[tokio::test]
async fn unstamped_archive_keeps_alembic_current_stdout_empty() {
    let f = Fixture::new();
    f.migrate();
    let pool = f.db().await;
    sqlx::query("DROP TABLE alembic_version")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    assert_eq!(f.run(&["migrate", "--status"], 0), "unstamped\n");
    let (stdout, stderr) = alembic_current(&f);
    assert_eq!(stdout, "");
    assert!(stderr.lines().any(|line| line == "unstamped"), "{stderr}");
}

#[test]
fn damaged_authenticated_backup_names_the_candidate() {
    let f = Fixture::new();
    f.migrate();
    let folder = f.0.path().join("session");
    fs::create_dir_all(&folder).unwrap();
    let name = "telegram_backup.session.authenticated";
    fs::write(folder.join(name), vec![0xa5; 3000]).unwrap();
    let (_, err) = invoke(&mut session_command(&f, "schedule"), 1);
    assert!(err.contains(name) && err.contains("damaged"), "{err}");
}

#[test]
fn authenticated_backup_with_sidecars_names_the_busy_candidate() {
    for suffix in ["-wal", "-journal"] {
        let f = Fixture::new();
        f.migrate();
        let folder = f.0.path().join("session");
        fs::create_dir_all(&folder).unwrap();
        let name = "telegram_backup.session.authenticated";
        fs::write(folder.join(name), b"busy").unwrap();
        fs::write(folder.join(format!("{name}{suffix}")), b"pending").unwrap();
        fs::write(folder.join("telegram_backup.session.bak"), b"older").unwrap();
        let (_, err) = invoke(&mut session_command(&f, "schedule"), 1);
        assert!(err.contains(name) && err.contains(suffix), "{err}");
    }
}

#[cfg(unix)]
#[test]
fn unreadable_authenticated_backup_names_the_candidate() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    f.migrate();
    let folder = f.0.path().join("session");
    fs::create_dir_all(&folder).unwrap();
    let name = "telegram_backup.session.authenticated";
    let backup = folder.join(name);
    fs::write(&backup, b"unreadable").unwrap();
    fs::set_permissions(&backup, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::File::open(&backup).is_ok() {
        return;
    }
    let (_, err) = invoke(&mut session_command(&f, "schedule"), 1);
    assert!(
        err.contains(name) && err.contains("Permission denied"),
        "{err}"
    );
}

#[tokio::test]
async fn explicit_import_names_the_live_session_with_sidecars() {
    for suffix in ["-journal", "-wal"] {
        let f = Fixture::new();
        let source = f.0.path().join("good.session");
        telethon_file(&source).await;
        let folder = f.0.path().join("session");
        fs::create_dir_all(&folder).unwrap();
        let name = "telegram_backup.session";
        fs::write(folder.join(name), b"busy").unwrap();
        fs::write(folder.join(format!("{name}{suffix}")), b"pending").unwrap();
        let (_, err) = invoke(
            session_command(&f, "auth")
                .args(["import-telethon", "--from"])
                .arg(source),
            1,
        );
        assert!(
            err.contains(name) && err.contains(suffix) && !err.contains("good.session"),
            "{err}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn explicit_import_names_the_dangling_live_link() {
    let f = Fixture::new();
    let source = f.0.path().join("good.session");
    telethon_file(&source).await;
    let folder = f.0.path().join("session");
    fs::create_dir_all(&folder).unwrap();
    let name = "telegram_backup.session";
    std::os::unix::fs::symlink("missing", folder.join(name)).unwrap();
    let (_, err) = invoke(
        session_command(&f, "auth")
            .args(["import-telethon", "--from"])
            .arg(source),
        1,
    );
    assert!(
        err.contains(name) && err.contains("symbolic link") && !err.contains("good.session"),
        "{err}"
    );
}

#[test]
fn shipped_binary_never_leaks_database_secrets_in_any_command() {
    let f = Fixture::new();
    // Numeric triples can also occur in a port or the fixture API id.
    let tag = "zvxqj";
    let mut url_cases: Vec<(String, Vec<String>)> = Vec::new();
    for (label, raw_sep, enc_sep) in [
        ("sl", "/", "%2F"),
        ("at", "@", "%40"),
        ("co", ":", "%3A"),
        ("qm", "?", "%3F"),
        ("hs", "#", "%23"),
        ("pc", "%", "%25"),
        ("sp", " ", "%20"),
    ] {
        let head = format!("kx{tag}{label}");
        let tail = format!("zq{tag}{label}");
        url_cases.push((
            format!("postgresql://alice:{head}{raw_sep}{tail}@db.invalid:1/archive"),
            vec![head.clone(), tail.clone()],
        ));
        url_cases.push((
            format!("postgresql://alice:{head}{enc_sep}{tail}@db.invalid:1/archive"),
            vec![head, tail],
        ));
    }
    // Digits-only password prefix with raw `/`
    let dig_tail = format!("dg{tag}pw");
    url_cases.push((
        format!("postgresql://alice:1234/{dig_tail}@db.invalid:1/archive"),
        vec![dig_tail],
    ));
    // Query secrets: sslpassword, options, passfile, password
    for (suffix, key) in [
        ("a", "password"),
        ("b", "sslpassword"),
        ("c", "options"),
        ("d", "passfile"),
    ] {
        let tok = format!("qk{tag}v{suffix}z");
        url_cases.push((
            format!("postgresql://alice@db.invalid:1/archive?{key}={tok}"),
            vec![tok],
        ));
    }
    // Unix socket + unparseable address
    let sock_pw = format!("sk{tag}pw");
    url_cases.push((
        format!("postgresql+asyncpg://alice:{sock_pw}@/archive?host=%2Fnonexistent%2Fpg"),
        vec![sock_pw],
    ));
    let bad_pw = format!("bd{tag}pw");
    url_cases.push((format!("host=127.0.0.1 password={bad_pw}"), vec![bad_pw]));
    for (suffix, template) in [
        ("a", "postgresql:///alice:{}@db.invalid:1/archive"),
        ("b", "postgresql://al/ice:{}@db.invalid:1/archive"),
        ("c", "postgresql://alice:p@{}/rt@db.invalid:1/archive"),
        ("d", "postgresql://alice:p@{}?rt@db.invalid:1/archive"),
        ("e", "postgresql://alice:p@{}?host=rt@db.invalid:1/archive"),
        ("f", "postgresql://alice:p@{}?user=rt@db.invalid:1/archive"),
        ("g", "postgresql://alice:p@{}/rt?r@db.invalid:1/a"),
        ("h", "postgresql:///alice:{}?rt@db.invalid:1/a"),
        ("i", "postgresql://al/ice:{}?rt@db.invalid:1/a"),
    ] {
        let tok = format!("ra{tag}{suffix}z");
        url_cases.push((template.replace("{}", &tok), vec![tok]));
    }

    let check_no_leak = |out: &std::process::Output, secrets: &[String], ctx: &str| {
        let combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        for s in secrets {
            let bytes = s.as_bytes();
            for start in 0..bytes.len().saturating_sub(2) {
                let piece = &s[start..start + 3];
                if piece.chars().all(|c| c.is_ascii_alphanumeric())
                    && ![
                        "pas", "ass", "swo", "wor", "ord", "ssl", "opt", "ion", "fil", "ile",
                    ]
                    .contains(&piece)
                {
                    assert!(
                        !combined.contains(piece),
                        "secret piece {piece:?} from {s:?} leaked in {ctx}: {combined}"
                    );
                }
            }
        }
    };

    for (url, secrets) in &url_cases {
        for args in [
            &["config", "check"][..],
            &["config", "show"][..],
            &["config", "show", "--json"][..],
            &["viewer", "config", "check"][..],
        ] {
            let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_telegram-archive"));
            cmd.current_dir(f.0.path()).env_clear();
            for key in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
                if let Ok(val) = std::env::var(key) {
                    cmd.env(key, val);
                }
            }
            cmd.env("TZ", "UTC")
                .env("TA_CONTAINER", "1")
                .env("DATABASE_URL", url)
                .env("TELEGRAM_API_ID", "12345")
                .env("TELEGRAM_API_HASH", "0123456789abcdef0123456789abcdef")
                .env("TELEGRAM_PHONE", "+15550100")
                .env("ALLOW_ANONYMOUS_VIEWER", "true")
                .args(args);
            let out = cmd.output().unwrap();
            check_no_leak(&out, secrets, &format!("{args:?} url={url}"));
        }
    }

    // Failing connection path via `stats` and `backup` (with BACKUP_PATH and
    // Telegram credentials so both actually reach the database) plus one
    // refused-connection `viewer` case so total runtime stays well under 30 s.
    let len = url_cases.len();
    let fail_indices = [
        0usize,
        14,
        15,
        19,
        20,
        len - 9,
        len - 8,
        len - 7,
        len - 6,
        len - 5,
        len - 4,
        len - 3,
        len - 2,
        len - 1,
    ];
    for (pos, &idx) in fail_indices.iter().enumerate() {
        let (url, secrets) = &url_cases[idx];
        let mut cmds: Vec<&[&str]> = if url.starts_with("postgresql:///") {
            vec![&["migrate", "--status"]]
        } else {
            vec![&["stats"], &["backup"]]
        };
        if pos == 0 {
            cmds.push(&["viewer"]);
        }
        for args in cmds {
            let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_telegram-archive"));
            cmd.current_dir(f.0.path()).env_clear();
            for key in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
                if let Ok(val) = std::env::var(key) {
                    cmd.env(key, val);
                }
            }
            cmd.env("TZ", "UTC")
                .env("TA_CONTAINER", "1")
                .env("DATABASE_TIMEOUT", "1")
                .env("BACKUP_PATH", f.0.path())
                .env("DATABASE_URL", url)
                .env("TELEGRAM_API_ID", "12345")
                .env("TELEGRAM_API_HASH", "0123456789abcdef0123456789abcdef")
                .env("TELEGRAM_PHONE", "+15550100")
                .env("ALLOW_ANONYMOUS_VIEWER", "true")
                .args(args);
            let out = cmd.output().unwrap();
            assert!(
                !out.status.success(),
                "unreachable/invalid DB should fail: {args:?} {url}"
            );
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                combined.contains("Database error")
                    || combined.contains("could not open archive database")
                    || combined.contains("Invalid DATABASE_URL")
                    || combined.contains("database URL"),
                "expected a database error from {args:?} for {url}, got: {combined}"
            );
            check_no_leak(&out, secrets, &format!("{args:?} url={url}"));
        }
    }
}

impl Fixture {
    fn native(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_telegram-archive"));
        for (key, _) in std::env::vars_os() {
            if !["SYSTEMROOT", "WINDIR", "TEMP", "TMP", "PATH", "TMPDIR"]
                .iter()
                .any(|name| key.to_string_lossy().eq_ignore_ascii_case(name))
            {
                cmd.env_remove(key);
            }
        }
        cmd.current_dir(self.0.path())
            .env("TA_CONTAINER", "1")
            .env("TZ", "UTC");
        cmd
    }

    fn configured_native(&self) -> Command {
        let mut cmd = self.native();
        cmd.env("TELEGRAM_API_ID", "1")
            .env("TELEGRAM_API_HASH", "x".repeat(32))
            .env("TELEGRAM_PHONE", "+10000000000");
        cmd
    }
}

#[tokio::test]
async fn html_export_uses_the_viewer_timezone() {
    let f = Fixture::new();
    f.migrate();
    let db = f.db().await;
    sqlx::raw_sql(
        "INSERT INTO chats(id,ref,type,last_synced_message_id) VALUES (123456789,'demo','private',0);
         INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
         VALUES (1,123456789,1,'2018-02-01 10:29:05','hello',0,0);",
    )
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    for (zone, expected) in [
        ("Asia/Tokyo", "19:29:05 UTC+09:00"),
        ("UTC", "10:29:05 UTC+00:00"),
        ("America/New_York", "05:29:05 UTC-05:00"),
        ("unknown/zone", "10:29:05 UTC+00:00"),
    ] {
        let (_, err) = invoke(
            f.native().env("VIEWER_TIMEZONE", zone).args([
                "--data-dir",
                ".",
                "export-chat",
                "--chat",
                "123456789",
                "--format",
                "html",
                "-o",
                "x.zip",
                "--force",
            ]),
            0,
        );
        let mut zip =
            zip::ZipArchive::new(fs::File::open(f.0.path().join("x.zip")).unwrap()).unwrap();
        assert!(
            (0..zip.len()).any(|i| {
                let mut page = zip.by_index(i).unwrap();
                page.name().unwrap().ends_with(".html")
                    && std::io::read_to_string(&mut page)
                        .unwrap()
                        .contains(expected)
            }),
            "{zone}: missing {expected}"
        );
        assert_eq!(
            err.contains("Unknown VIEWER_TIMEZONE, using UTC"),
            zone == "unknown/zone"
        );
    }
    let (out, _) = invoke(f.configured_native().args(["config", "show", "--all"]), 0);
    assert!(out.contains("VIEWER_TIMEZONE"));
}

#[test]
fn command_failure_prefixes_survive_startup_and_database_errors() {
    let f = Fixture::new();
    for (args, prefix) in [
        (&["status", "--json"][..], "Status failed:"),
        (&["stats"], "Stats failed:"),
        (&["list-chats"], "List chats failed:"),
        (&["check-media"], "Media check failed:"),
        (&["export", "-o", "backup.json"], "Export failed:"),
        (
            &["export-chat", "--chat", "7", "-o", "x.json"],
            "Export failed:",
        ),
        (&["import", "-p", "missing"], "Import failed:"),
        (&["merge", "--source", "missing"], "Merge failed:"),
        (&["fill-gaps"], "Gap-fill failed:"),
        (&["backfill-topics", "-c", "7"], "Topic backfill failed:"),
        (&["reclassify-round-videos"], "Reclassification failed:"),
        (&["backfill-details"], "Details backfill failed:"),
    ] {
        for (key, value) in [
            ("DATABASE_URL", "invalid://synthetic"),
            ("CHAT_TYPES", "private,bogus"),
        ] {
            for migrate in ["0", "1"] {
                let (out, err) = invoke(
                    f.native()
                        .env("TELEGRAM_API_ID", "1")
                        .env("TELEGRAM_API_HASH", "x".repeat(32))
                        .env("TELEGRAM_PHONE", "+10000000000")
                        .env(key, value)
                        .env("TA_CONTAINER_MIGRATE", migrate)
                        .args(["--data-dir", "."])
                        .args(args),
                    1,
                );
                assert!(out.is_empty());
                assert!(
                    err.lines().any(|line| line.starts_with(prefix)),
                    "missing {prefix} for {key}"
                );
                assert!(!err.contains("synthetic"));
                if prefix == "Merge failed:" {
                    assert!(
                        err.trim_end()
                            .ends_with("Nothing was committed to the target database.")
                    );
                }
                assert!(!err.contains(&format!("{prefix} {prefix}")));
            }
        }
    }
}

#[tokio::test]
async fn status_json_uses_api_timestamps() {
    let f = Fixture::new();
    f.migrate();
    let db = f.db().await;
    sqlx::raw_sql(
        "INSERT OR IGNORE INTO accounts(id) VALUES (1);
             INSERT INTO metadata(key,value) VALUES
             ('listener_active_since','2026-07-01T08:00:00.000000'),
             ('listener_last_update','2026-07-01T12:00:30.123456789+00:00'),
             ('stats_calculated_at','2026-07-01T12:00:00');",
    )
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    let (out, _) = invoke(
        f.native()
            .env("TZ", "America/New_York")
            .args(["--data-dir", ".", "status", "--json"]),
        1,
    );
    let report: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        report["listeners"][0]["active_since"],
        "2026-07-01T12:00:00Z"
    );
    assert_eq!(
        report["listeners"][0]["last_update_at"],
        "2026-07-01T12:00:30.123456Z"
    );
    assert_eq!(report["stats_calculated_at"], "2026-07-01T12:00:00Z");
    assert_eq!(report["healthy"], false);
    assert_eq!(report["problems"][0], "no backup has run yet");
}

#[test]
fn native_help_and_config_accept_the_documented_globals() {
    let f = Fixture::new();
    let (root, _) = invoke(f.native().arg("--help"), 0);
    let options = root
        .split_once("options:")
        .unwrap()
        .1
        .split_once("\n\n")
        .unwrap()
        .0;
    for option in ["--version", "--env-file PATH", "--data-dir PATH"] {
        assert!(options.contains(option), "missing {option} in root options");
    }
    assert!(!root.to_lowercase().contains("alembic"));
    let (auth, _) = invoke(f.native().args(["auth", "--help"]), 0);
    assert!(auth.contains("import-telethon"));
    let (_, err) = invoke(f.native().arg("frobnicate"), 2);
    assert!(err.contains("'config'") && err.contains("'viewer'"));
    for args in [
        &["--data-dir", "sample", "config", "show"][..],
        &["--data-dir=sample", "config", "show"],
    ] {
        let (out, _) = invoke(f.configured_native().args(args), 0);
        assert!(out.contains("BACKUP_PATH") && out.contains("sample"));
        assert!(out.contains("SESSION_DIR"));
        assert!(!f.0.path().join("sample").exists());
    }
}

#[tokio::test]
async fn chat_filters_refuse_unknown_ids_before_writing() {
    let f = Fixture::new();
    f.migrate();
    let db = f.db().await;
    sqlx::query(
        "INSERT INTO chats(id,ref,type,last_synced_message_id) VALUES (7,'empty','private',0)",
    )
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    let media = f.0.path().join("backups/media");
    fs::create_dir_all(&media).unwrap();
    fs::write(media.join("marker"), b"visible").unwrap();
    let path = f.0.path().join("out.json");
    for args in [
        &["export", "-c", "-1001234567890", "-o", "out.json"][..],
        &["export", "-c", "0", "-o", "out.json"],
        &["check-media", "-c", "123456789"],
        &["check-media", "--repair", "-c", "123456789"],
        &["export-chat", "--chat", "123456789", "-o", "out.json"],
    ] {
        let result = f
            .native()
            .args(["--data-dir", "."])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            result.status.code(),
            Some(1),
            "{args:?} accepted an unknown chat"
        );
        assert!(
            String::from_utf8(result.stderr)
                .unwrap()
                .lines()
                .any(|line| line == "Chat not found.")
        );
        assert!(!path.exists());
    }
    f.run(&["export", "-c", "7", "-o", "out.json"], 0);
    assert!(path.exists());
    f.run(&["check-media", "-c", "7"], 0);
}

#[test]
fn cli_reference_explains_json_and_search() {
    let page = include_str!("../../../../docs/reference/cli.md");
    assert!(page.contains("Only `status --json` and `config show --json`"));
    assert!(page.contains("Search is available in the viewer"));
    assert!(page.contains("no `search` command"));
}

#[cfg(unix)]
#[test]
fn maintenance_checks_the_chat_before_opening_a_session() {
    let f = Fixture::new();
    f.migrate();
    let _held = hold_default_store(f.0.path());
    for command in [
        "fill-gaps",
        "backfill-topics",
        "reclassify-round-videos",
        "backfill-details",
    ] {
        let (out, err) = invoke(
            f.native()
                .env("TELEGRAM_API_ID", "1")
                .env("TELEGRAM_API_HASH", "x".repeat(32))
                .env("TELEGRAM_PHONE", "+10000000000")
                .args(["--data-dir", ".", command, "-c", "123456789"]),
            1,
        );
        let message = if command == "backfill-topics" {
            out
        } else {
            err
        };
        assert!(
            message.lines().any(|line| line == "Chat not found."),
            "{command}"
        );
    }
}

#[tokio::test]
async fn status_reports_a_missing_table_once() {
    let f = Fixture::new();
    f.migrate();
    let db = f.db().await;
    sqlx::query("DROP TABLE media").execute(&db).await.unwrap();
    db.close().await;
    fs::write(f.0.path().join("settings"), "LOG_LEVEL=INFO\n").unwrap();
    for options in [
        ["--data-dir", ".", "--env-file", "settings"],
        ["--env-file", "settings", "--data-dir", "."],
    ] {
        let (out, err) = invoke(f.native().args(options).args(["status", "--json"]), 1);
        assert!(out.is_empty());
        let mut locations = err
            .lines()
            .filter(|line| line.contains(" - telegram_archive.db.base - INFO - Database: "));
        assert!(locations.next().unwrap().ends_with("telegram_backup.db"));
        assert!(locations.next().is_none());
        assert_eq!(err.matches("Status failed").count(), 1);
        assert!(err.contains("Status failed: Check the archive schema with migrate."));
    }
}

#[test]
fn sensitive_commands_report_only_the_error_type() {
    let f = Fixture::new();
    let password = "p".repeat(12);
    let url = format!("postgresql://user:{password}@127.0.0.1:1/x");
    for (args, prefix) in [
        (
            &["export-chat", "--chat", "7", "-o", "x.json"][..],
            "Export failed:",
        ),
        (&["check-media"], "Media check failed:"),
        (&["backfill-details"], "Details backfill failed:"),
        (&["merge", "--source", "missing"], "Merge failed:"),
    ] {
        for (key, value, kind) in [
            ("CHAT_TYPES", "private,bogus", "ValueError"),
            ("DATABASE_URL", url.as_str(), "DatabaseError"),
        ] {
            if args[0] == "merge" && key == "DATABASE_URL" {
                // A missing source is a refusal before the target opens.
                continue;
            }
            for migrate in ["0", "1"] {
                // PostgreSQL retries a refused connection for 30 seconds. Exercise
                // that path once and use an invalid URL for the remaining opens.
                let value = if key == "DATABASE_URL" && (args[0] != "export-chat" || migrate != "0")
                {
                    "invalid://synthetic"
                } else {
                    value
                };
                let result = f
                    .native()
                    .env("TELEGRAM_API_ID", "1")
                    .env("TELEGRAM_API_HASH", "x".repeat(32))
                    .env("TELEGRAM_PHONE", "+10000000000")
                    .env("TA_CONTAINER_MIGRATE", migrate)
                    .env(key, value)
                    .args(["--data-dir", "."])
                    .args(args)
                    .output()
                    .unwrap();
                assert_eq!(result.status.code(), Some(1));
                assert!(result.stdout.is_empty());
                let err = String::from_utf8(result.stderr).unwrap();
                assert!(!err.contains(&password));
                assert!(!err.contains("127.0.0.1") && !err.contains("user:"));
                let suffix = if args[0] == "merge" {
                    ". Nothing was committed to the target database."
                } else {
                    ""
                };
                assert!(
                    err.lines().any(|s| s == format!("{prefix} {kind}{suffix}")),
                    "{} must report only {kind} for {key}",
                    args[0]
                );
            }
        }
    }
}

async fn retained_chat_data() -> Fixture {
    let f = Fixture::new();
    f.migrate();
    let db = f.db().await;
    let mut conn = db.acquire().await.unwrap();
    sqlx::raw_sql(
        "PRAGMA foreign_keys=OFF;
         INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
         VALUES (1,7,1,'2018-02-01 10:29:05','retained',0,0);
         INSERT INTO media(id,chat_id,type,downloaded,download_attempts)
         VALUES ('attachment',8,'document',0,0);",
    )
    .execute(&mut *conn)
    .await
    .unwrap();
    drop(conn);
    db.close().await;
    f
}

#[tokio::test]
async fn export_accepts_retained_data() {
    let f = retained_chat_data().await;
    for id in ["7", "8"] {
        let name = format!("{id}.json");
        invoke(
            f.native()
                .args(["--data-dir", ".", "export", "-c", id, "-o", &name]),
            0,
        );
        let backup: Value =
            serde_json::from_slice(&fs::read(f.0.path().join(name)).unwrap()).unwrap();
        assert_eq!(
            backup["messages"].as_array().unwrap().len(),
            usize::from(id == "7")
        );
    }
}

#[cfg(unix)]
async fn check_retained_data(command: &str, expected: &str) {
    let f = retained_chat_data().await;
    let _held = hold_default_store(f.0.path());
    for id in ["7", "8"] {
        let (out, err) = invoke(
            f.native()
                .env("TELEGRAM_API_ID", "1")
                .env("TELEGRAM_API_HASH", "x".repeat(32))
                .env("TELEGRAM_PHONE", "+10000000000")
                .args(["--data-dir", ".", command, "-c", id]),
            1,
        );
        if command == "backfill-topics" {
            assert_eq!(out, "Chat not found.\n");
            assert!(!err.contains("Chat not found."));
        } else {
            assert!(out.is_empty());
            assert!(
                err.lines().any(|line| line.ends_with(expected)),
                "{command} -c {id} expected {expected}"
            );
            assert!(!err.contains("Gap-fill failed: Gap-fill failed"));
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn fill_gaps_accepts_retained_data() {
    check_retained_data("fill-gaps", "Gap-fill failed for all configured accounts.").await;
}

#[cfg(unix)]
#[tokio::test]
async fn reclassification_accepts_retained_data() {
    check_retained_data(
        "reclassify-round-videos",
        "could not resume an authorized Telegram account.",
    )
    .await;
}

#[cfg(unix)]
#[tokio::test]
async fn backfills_still_require_metadata() {
    check_retained_data("backfill-details", "Chat not found.").await;
    check_retained_data("backfill-topics", "Chat not found.").await;
}

#[test]
fn document_zero_filter() {
    assert!(include_str!("../../../../docs/reference/cli.md").contains("rejects `export -c 0`"));
}

#[test]
fn viewer_rejects_a_data_directory_explicitly() {
    let f = Fixture::new();
    for args in [
        ["--data-dir", "sample", "viewer"],
        ["viewer", "--data-dir", "sample"],
    ] {
        let (_, err) = invoke(f.native().args(args), 2);
        assert!(err.contains("viewer does not accept --data-dir"), "{err}");
    }
}

#[test]
fn version_accepts_global_options_in_any_order() {
    let f = Fixture::new();
    let (version, _) = invoke(f.native().arg("--version"), 0);
    for args in [
        &["--data-dir", "sample", "--version"][..],
        &["--env-file", "absent", "--version"],
        &["--data-dir=sample", "--env-file=absent", "--version"],
        &["--version", "--env-file", "absent", "--data-dir", "sample"],
    ] {
        assert_eq!(invoke(f.native().args(args), 0).0, version);
    }
    assert!(!f.0.path().join("sample").exists());
}

#[test]
fn config_accepts_global_options_in_any_order() {
    let f = Fixture::new();
    fs::write(f.0.path().join("settings"), "VIEWER_TIMEZONE=Asia/Tokyo\n").unwrap();
    for args in [
        &["--data-dir", "sample", "--env-file", "settings"][..],
        &["--env-file=settings", "--data-dir=sample"],
        &["--data-d", "sample", "--env-file=settings"],
    ] {
        let (out, _) = invoke(
            f.configured_native()
                .args(args)
                .args(["config", "show", "--all"]),
            0,
        );
        assert!(out.contains("Asia/Tokyo") && out.contains("sample"));
    }
    for name in ["config", "viewer"] {
        invoke(f.native().args(["--data-dir", name, "--help"]), 0);
    }
}

#[test]
fn usage_lists_global_and_auth_options() {
    let f = Fixture::new();
    for (args, invalid, options) in [
        (
            &[][..],
            "--unknown",
            &["--version", "--env-file PATH", "--data-dir PATH"][..],
        ),
        (&["auth"], "--qr=no", &["import-telethon"]),
    ] {
        let (help, _) = invoke(f.native().args(args).arg("--help"), 0);
        let (_, error) = invoke(f.native().args(args).arg(invalid), 2);
        for option in options {
            assert!(
                help.lines().next().unwrap().contains(option),
                "help usage lacks {option}"
            );
            assert!(
                error.lines().next().unwrap().contains(option),
                "error usage lacks {option}"
            );
        }
    }
}

#[tokio::test]
async fn status_uses_the_first_occurrence_in_autumn() {
    let f = Fixture::new();
    f.migrate();
    let db = f.db().await;
    sqlx::raw_sql(
        "INSERT OR IGNORE INTO accounts(id) VALUES (1);
         INSERT INTO metadata(key,value) VALUES ('listener_active_since','2026-10-25T02:30:00');",
    )
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    let (out, _) = invoke(
        f.native()
            .env("TZ", "Europe/Madrid")
            .args(["--data-dir", ".", "status", "--json"]),
        1,
    );
    let status: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        status["listeners"][0]["active_since"],
        "2026-10-25T00:30:00Z"
    );
}

#[test]
fn listener_docs_describe_utc() {
    for page in [
        include_str!("../../../../docs/reference/cli.md"),
        include_str!("../../../../docs/configuration/listener.md"),
    ] {
        assert!(page.lines().any(|line| line.contains("`active_since`")
            && line.contains("UTC")
            && line.contains("`Z`")));
    }
}

#[tokio::test]
#[ignore = "requires the PostgreSQL cluster from ci/integration.sh"]
async fn postgres_migrate_reports_index_owned_by_another_table() {
    let socket = std::env::var("TA_CLI_IDENTITY_TEST_SOCKET").unwrap();
    let url = format!("postgresql://fixture@localhost/index_conflict?host={socket}");
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    let Database::Postgres(pool) = &db else {
        panic!()
    };
    sqlx::raw_sql(
        "DROP INDEX ix_media_transcripts_event_at;
         CREATE TABLE unrelated (id bigint);
         CREATE INDEX ix_media_transcripts_event_at ON unrelated(id);",
    )
    .execute(pool)
    .await
    .unwrap();
    let f = Fixture::new();
    for _ in 0..2 {
        let (_, err) = invoke(
            f.base_command()
                .env("DATABASE_URL", &url)
                .env("BACKUP_PATH", f.0.path())
                .arg("migrate"),
            0,
        );
        assert!(
            !err.contains("Built index ix_media_transcripts_event_at"),
            "reported a PostgreSQL build on the wrong table: {err}"
        );
        assert!(
            err.contains("ix_media_transcripts_event_at")
                && err.contains("unrelated")
                && err.contains("rename or drop"),
            "{err}"
        );
        assert!(
            !db.capabilities()
                .await
                .unwrap()
                .has_index("ix_media_transcripts_event_at")
        );
        let owner: String = sqlx::query_scalar(
            "SELECT indrelid::regclass::text FROM pg_index WHERE indexrelid='ix_media_transcripts_event_at'::regclass",
        ).fetch_one(pool).await.unwrap();
        assert_eq!(owner, "unrelated");
    }
    sqlx::query("DROP INDEX ix_media_transcripts_event_at")
        .execute(pool)
        .await
        .unwrap();
    for (create, drop_object) in [
        (
            "CREATE TABLE ix_media_transcripts_event_at (id bigint)",
            "DROP TABLE ix_media_transcripts_event_at",
        ),
        (
            "CREATE VIEW ix_media_transcripts_event_at AS SELECT 1 AS id",
            "DROP VIEW ix_media_transcripts_event_at",
        ),
        (
            "CREATE SEQUENCE ix_media_transcripts_event_at",
            "DROP SEQUENCE ix_media_transcripts_event_at",
        ),
    ] {
        sqlx::query(create).execute(pool).await.unwrap();
        let (_, err) = invoke(
            f.base_command()
                .env("DATABASE_URL", &url)
                .env("BACKUP_PATH", f.0.path())
                .arg("migrate"),
            0,
        );
        assert!(
            !err.contains("Built index ix_media_transcripts_event_at"),
            "false build for {create}: {err}"
        );
        assert!(
            err.contains("ix_media_transcripts_event_at") && err.contains("rename or drop"),
            "{err}"
        );
        // Dropping it by its original type also proves migration left it alone.
        sqlx::query(drop_object).execute(pool).await.unwrap();
    }
}

#[tokio::test]
async fn migrate_reports_an_index_name_owned_by_another_table() {
    let f = Fixture::new();
    f.migrate();
    let pool = f.db().await;
    sqlx::raw_sql(
        "DROP INDEX ix_message_versions_event_at;
        CREATE TABLE unrelated (id INTEGER);
        CREATE INDEX ix_message_versions_event_at ON unrelated(id);
        DROP INDEX ix_reaction_history_event_at;",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    let (_, err) = invoke(f.command().arg("migrate"), 0);
    assert!(
        !err.contains("Built index ix_message_versions_event_at"),
        "reported a build on the wrong table: {err}"
    );
    assert!(
        err.contains("ix_message_versions_event_at")
            && err.contains("unrelated")
            && err.contains("rename or drop"),
        "{err}"
    );
    assert!(
        err.contains("Built index ix_reaction_history_event_at"),
        "{err}"
    );
    let (_, notice) = invoke(f.command().args(["migrate", "--status"]), 0);
    assert!(
        notice.contains("1 index pending: ix_message_versions_event_at"),
        "{notice}"
    );
    let pool = f.db().await;
    let owner: String = sqlx::query_scalar(
        "SELECT tbl_name FROM sqlite_schema WHERE name='ix_message_versions_event_at'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(owner, "unrelated");
}

/// The lines of the archive's own log, in the form and at the levels of 9.x.
#[test]
fn log_lines_do_not_print_parts_of_the_database_url() {
    use std::process::Stdio;
    let f = Fixture::new();
    // The first password holds a raw `?`.
    let urls = [
        "postgresql://archive:prefix?sfxqkx@127.0.0.1:1/a",
        "postgresql://archive:prefix?sfxqkx&more@127.0.0.1:1/a?sfxqkx=1",
        "postgresql://archive@127.0.0.1:1/a?sfxqkx=sfxqkx",
    ];
    let cases = [
        (urls[0], "", None),
        (urls[1], "", Some(1)),
        (urls[2], "", Some(1)),
        (urls[2], "warn", Some(1)),
        (urls[2], "unknown", Some(1)),
        (urls[2], "ERROR", Some(0)),
        (urls[2], "FATAL", Some(0)),
    ];
    // A refused connection is tried again for a while, so all run at once.
    let runs = cases.map(|(url, level, printed)| {
        let mut cmd = f.command();
        cmd.env("DATABASE_URL", url).env("LOG_LEVEL", level);
        cmd.arg("stats")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        (url, level, printed, cmd.spawn().unwrap())
    });
    for (url, level, printed, run) in runs {
        let output = run.wait_with_output().unwrap();
        let (out, err) = (output.stdout, String::from_utf8(output.stderr).unwrap());
        assert!(!err.contains("sfxqkx"), "{url}: {err}");
        assert!(!String::from_utf8_lossy(&out).contains("telegram_archive."));
        let line = " - telegram_archive.db.connect - WARNING - \
            ignoring an archive database URL option: it has no effect here";
        let times: Vec<_> = err.lines().filter_map(|l| l.strip_suffix(line)).collect();
        assert!(printed.is_none_or(|n| times.len() == n), "{level}: {err}");
        for time in times {
            chrono::NaiveDateTime::parse_from_str(time, "%Y-%m-%d %H:%M:%S").unwrap();
        }
    }
}
