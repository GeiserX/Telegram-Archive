// SPDX-License-Identifier: GPL-3.0-or-later
use std::{ffi::OsString, fs, process::Command};
use tempfile::tempdir;

#[test]
fn help_lists_config_viewer_and_migrate_status() {
    let dir = tempdir().unwrap();
    let help = |args: &[&str]| {
        let result = Command::new(env!("CARGO_BIN_EXE_telegram-archive"))
            .current_dir(dir.path())
            .env_clear()
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(0), "{args:?}: {result:?}");
        assert!(result.stderr.is_empty(), "{args:?}: {result:?}");
        String::from_utf8(result.stdout).unwrap()
    };
    let root = help(&["--help"]);
    for command in ["config", "viewer"] {
        assert!(
            root.lines()
                .any(|line| line.split_whitespace().next() == Some(command)),
            "missing {command} in top-level help:\n{root}"
        );
    }
    let migrate = help(&["migrate", "--help"]);
    assert!(migrate.contains("--status"), "{migrate}");
    assert!(help(&["config", "--help"]).contains("usage: archive-tg config"));
    assert!(help(&["viewer", "--help"]).contains("Usage: archive-tg viewer"));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn container_diagnostics_do_not_prepare_storage_or_disclose_file_contents() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join(".env"), "BATCH_SIZE=broken\n").unwrap();
    fs::write(root.join("input"), "synthetic-private\n").unwrap();
    let run = |args: &[&str], code: i32| {
        let result = Command::new(env!("CARGO_BIN_EXE_telegram-archive"))
            .current_dir(root)
            .env_clear()
            .env("TA_CONTAINER_MIGRATE", "1")
            .env("DATABASE_DIR", root.join("never-created"))
            .env("BACKUP_PATH", root.join("archive"))
            .env("SESSION_DIR", root.join("sessions"))
            .env("TELEGRAM_API_ID", "100")
            .env("TELEGRAM_PHONE", "+15550000001")
            .env("TELEGRAM_API_HASH_FILE", root.join("input"))
            .env("VIEWER_PASSWORD_FILE", root.join("absent"))
            .args(args)
            .output()
            .unwrap();
        let out = String::from_utf8(result.stdout).unwrap();
        let err = String::from_utf8(result.stderr).unwrap();
        for private in ["synthetic-private", "+15550000001"] {
            assert!(!out.contains(private) && !err.contains(private));
        }
        assert_eq!(result.status.code(), Some(code), "{out} {err}");
        assert_eq!(fs::read_dir(root).unwrap().count(), 2);
        out
    };
    assert!(run(&["config", "check", "--for", "9"], 0).contains("TELEGRAM_API_HASH_FILE"));
    run(&["config", "check", "--strict"], 1);
    let json: serde_json::Value =
        serde_json::from_str(&run(&["config", "show", "--json"], 0)).unwrap();
    assert_eq!(json["role"], "backup");
    let paste = run(&["config", "migrate"], 0);
    for key in [
        "# VIEWER_PASSWORD_FILE=",
        "# TELEGRAM_API_HASH_FILE=",
        "DB_PATH=",
        "telegram.env",
    ] {
        assert!(paste.contains(key), "{key} missing");
    }
    run(&["config", "check", "--invalid"], 2);
    run(&["config", "docs"], 0);
    assert!(run(&["viewer", "config", "check"], 1).contains("VIEWER_PASSWORD_FILE"));
    assert!(run(&["--env-file", ".env", "config", "check"], 1).contains("BATCH_SIZE"));
}

#[test]
fn reject_ambiguous_viewer_flags_before_touching_storage() {
    let dir = tempdir().unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_telegram-archive"))
        .current_dir(dir.path())
        .env_clear()
        .env("ALLOW_ANONYMOUS_VIEWER", "1")
        .env("BACKUP_PATH", dir.path().join("absent"))
        .arg("viewer")
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(
        String::from_utf8(result.stderr)
            .unwrap()
            .contains("ALLOW_ANONYMOUS_VIEWER")
    );
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn status_never_creates_or_upgrades_even_inside_the_backup_image() {
    let dir = tempdir().unwrap();
    let archive = dir.path().join("missing").join("test #1.db");
    let status = || {
        Command::new(env!("CARGO_BIN_EXE_telegram-archive"))
            .current_dir(dir.path())
            .env_clear()
            .env("TA_CONTAINER_MIGRATE", "1")
            .env("DB_PATH", &archive)
            .args(["migrate", "--status"])
            .output()
            .unwrap()
    };
    assert!(!status().status.success());
    assert!(!archive.parent().unwrap().exists());
    fs::create_dir(archive.parent().unwrap()).unwrap();
    use sqlx::ConnectOptions;
    let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(&archive)
        .create_if_missing(true)
        .connect()
        .await
        .unwrap();
    sqlx::raw_sql("CREATE TABLE alembic_version(version_num TEXT); INSERT INTO alembic_version VALUES ('043')")
        .execute(&mut conn).await.unwrap();
    drop(conn);
    let bytes = fs::read(&archive).unwrap();
    let current = status();
    assert!(current.status.success(), "{:?}", current.stderr);
    assert_eq!(current.stdout, b"043\n");
    assert_eq!(fs::read(&archive).unwrap(), bytes);
}

#[test]
fn health_only_reads_its_own_settings_from_the_selected_source() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("beat"), "").unwrap();
    fs::write(root.join(".env"), "HEARTBEAT_FILE=beat").unwrap();
    fs::write(
        root.join("explicit"),
        "HEARTBEAT_FILE=beat\nBATCH_SIZE=invalid\n",
    )
    .unwrap();
    let probe = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_telegram-archive"))
            .current_dir(root)
            .env_clear()
            .env("TA_CONTAINER_MIGRATE", "1")
            .args(args)
            .arg("check-health")
            .output()
            .unwrap()
    };
    assert_eq!(probe(&["--env-file", "explicit"]).status.code(), Some(0));
    assert_eq!(probe(&["--env-file", "missing"]).status.code(), Some(1));
    assert_eq!(probe(&[]).status.code(), Some(1));
}

#[test]
fn image_marker_skips_dotenv_and_probe_ignores_unrelated_errors_after_separator() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join(".env"), "VIEWER_PORT=invalid\n").unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_telegram-archive"))
            .current_dir(dir.path())
            .env_clear()
            .env("TA_CONTAINER", "1")
            .env("BACKUP_PATH", dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    let skipped = |result: &std::process::Output| {
        let text = [&result.stdout[..], &result.stderr].concat();
        let text = String::from_utf8(text).unwrap();
        text.matches(".env are not used in a container").count()
    };
    let check = run(&["viewer", "config", "check"]);
    assert!(check.status.success(), "{check:?}");
    assert_eq!(skipped(&check), 1, "{check:?}");
    // A start says it too, here before it stops for the missing login.
    let start = run(&["schedule"]);
    assert_eq!(skipped(&start), 1, "{start:?}");
    let chosen = run(&["--env-file", ".env", "config", "check"]);
    assert_eq!(skipped(&chosen), 0, "{chosen:?}");
    assert!(
        !run(&["--env-file", ".env", "viewer", "config", "check"])
            .status
            .success()
    );
    fs::write(dir.path().join("invalid.env"), "LOG_CHAT_TITLES=invalid\n").unwrap();
    let probe = run(&["--env-file", "invalid.env", "--", "check-health", "--help"]);
    assert!(probe.status.success(), "{probe:?}");
    assert!(
        String::from_utf8(probe.stdout)
            .unwrap()
            .contains("scheduler heartbeat")
    );
}

#[test]
fn config_check_refuses_a_database_url_the_programs_cannot_parse() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let run = |args: &[&str], url: &str| {
        let result = Command::new(env!("CARGO_BIN_EXE_telegram-archive"))
            .current_dir(root)
            .env_clear()
            .env("TA_CONTAINER_MIGRATE", "1")
            .env("BACKUP_PATH", root.join("archive"))
            .env("SESSION_DIR", root.join("sessions"))
            .env("TELEGRAM_API_ID", "100")
            .env("TELEGRAM_API_HASH", "0123456789abcdef0123456789abcdef")
            .env("TELEGRAM_PHONE", "+15550000001")
            .env("DATABASE_URL", url)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);
        let text =
            String::from_utf8(result.stdout).unwrap() + &String::from_utf8(result.stderr).unwrap();
        (result.status.code(), text)
    };
    let good = "sqlite:///archive.db";
    for args in [&["config", "check"][..], &["viewer", "config", "check"]] {
        let (_, text) = run(args, good);
        assert!(!text.contains("DATABASE_URL:"), "{text}");
        let (code, text) = run(args, "garbage");
        assert_eq!(code, Some(1), "{text}");
        assert!(
            text.contains("DATABASE_URL: invalid archive database URL"),
            "{text}"
        );
    }
}

// 9.x applies --data-dir to the process environment before it loads the
// .env file (__main__.py:928-936, config.py:25). A ${BACKUP_PATH} there then
// names the selected folder, and the selection beats a process BACKUP_PATH.
#[test]
fn data_dir_selects_the_folder_a_dotenv_backup_path_names() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join(".env"),
        "DATABASE_PATH=${BACKUP_PATH}/custom.db\nTELEGRAM_API_ID=123456\nTELEGRAM_API_HASH=0123456789abcdef0123456789abcdef\nTELEGRAM_PHONE=+10000000000\n",
    )
    .unwrap();
    let run = |args: &[&str], backup: Option<&std::path::Path>| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_telegram-archive"));
        cmd.current_dir(root).env_clear().env("TZ", "UTC");
        if let Some(backup) = backup {
            cmd.env("BACKUP_PATH", backup);
        }
        // Name the file: a container skips the implicit .env.
        cmd.args(["--env-file", ".env"])
            .args(args)
            .output()
            .unwrap()
    };
    // Without --data-dir the reference stays empty, as in 9.x.
    let show = run(&["config", "show", "--json"], None);
    let json: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    let db = json["settings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "DB_PATH")
        .unwrap()["value"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(db.ends_with("custom.db") && !db.contains("backups"), "{db}");
    #[cfg(unix)]
    assert_eq!(db, "/custom.db");
    // The archive the selected folder should hold. status never creates one.
    let (backup, _) = ta_command::data_dir_paths(root.join("data").to_str().unwrap()).unwrap();
    let migrate = run(&["migrate"], Some(&backup));
    assert!(migrate.status.success(), "{migrate:?}");
    assert!(backup.join("custom.db").is_file());
    for process in [None, Some(root.join("elsewhere"))] {
        let status = run(
            &["--data-dir", "data", "status", "--json"],
            process.as_deref(),
        );
        let report: serde_json::Value = serde_json::from_slice(&status.stdout)
            .unwrap_or_else(|_| panic!("{process:?}: {status:?}"));
        assert!(report["database"]["size_bytes"].as_u64().unwrap() > 0);
    }
    assert!(!root.join("elsewhere").exists());
    // The selected folder is the plain path 9.x's Path.resolve() gives, also
    // on Windows, where canonicalize returns the verbatim \\?\ form.
    let canonical = root.canonicalize().unwrap();
    let plain = canonical
        .to_str()
        .unwrap()
        .strip_prefix(r"\\?\")
        .map_or(canonical.clone(), std::path::PathBuf::from);
    assert_eq!(backup, plain.join("data").join("backups"));
    assert!(!backup.to_str().unwrap().starts_with(r"\\?\"));
}

// The probe reads the heartbeat the scheduler writes: --data-dir selects the
// folder before a ${BACKUP_PATH} in the .env file names it, for both.
#[test]
fn check_health_reads_the_heartbeat_under_the_selected_data_dir() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join(".env"), "HEARTBEAT_FILE=${BACKUP_PATH}/beat\n").unwrap();
    let (backup, _) = ta_command::data_dir_paths(root.join("data").to_str().unwrap()).unwrap();
    fs::create_dir_all(&backup).unwrap();
    fs::write(backup.join("beat"), "").unwrap();
    let probe = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_telegram-archive"))
            .current_dir(root)
            .env_clear()
            .env("TZ", "UTC")
            .args(["--env-file", ".env"])
            .args(args)
            .arg("check-health")
            .output()
            .unwrap()
    };
    let selected = probe(&["--data-dir", "data"]);
    assert_eq!(selected.status.code(), Some(0), "{selected:?}");
    assert_eq!(probe(&[]).status.code(), Some(1));
}

// The settings loader parses the command the dispatcher runs, so a legacy
// name keeps the --data-dir that selects the folders.
#[test]
fn a_legacy_command_keeps_its_data_dir_for_the_settings_loader() {
    let args = |line: &str| line.split(' ').map(OsString::from).collect::<Vec<_>>();
    for (line, command) in [
        ("--data-dir data run", "backup"),
        ("--data-dir=data scheduler", "schedule"),
    ] {
        let native = ta_cli::native_args(args(line));
        let parsed = ta_command::parse(&native).unwrap_or_else(|e| panic!("{line}: {e}"));
        assert_eq!(parsed.data_dir.as_deref(), Some("data"), "{line}");
        assert!(native.iter().any(|arg| arg == command), "{line}");
    }
    // An alias given as an option value stays a value.
    let value = args("--data-dir run backup");
    assert_eq!(ta_cli::native_args(value.clone()), value);
}

#[test]
fn viewer_startup_logs_unconfigured_auth_once_while_config_check_warns() {
    use std::process::Stdio;
    use std::time::Duration;

    let dir = tempdir().unwrap();
    let root = dir.path();
    let db_path = root.join("telegram_backup.db");
    let db_url = ta_db::sqlite_url(&db_path).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let db = ta_db::Database::connect(&db_url).await.unwrap();
            db.migrate().await.unwrap();
            db.close().await;
        });

    let keep_win = |cmd: &mut Command| {
        for key in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }
    };

    // 1. `viewer config check` reports the warning once.
    let mut check_cmd = Command::new(env!("CARGO_BIN_EXE_telegram-archive"));
    check_cmd
        .current_dir(root)
        .env_clear()
        .env("TZ", "UTC")
        .env("BACKUP_PATH", root)
        .env("DATABASE_URL", &db_url)
        .env("DB_PATH", &db_path)
        .args(["viewer", "config", "check"]);
    keep_win(&mut check_cmd);
    let check = check_cmd.output().unwrap();
    let check_out = format!(
        "{}{}",
        String::from_utf8_lossy(&check.stdout),
        String::from_utf8_lossy(&check.stderr)
    );
    assert_eq!(
        check_out
            .matches("Viewer authentication is not configured")
            .count(),
        1,
        "expected config check to warn once, got:
{check_out}"
    );

    // 2. `viewer` startup emits ONLY the single ERROR line (not warning + ERROR).
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut viewer_cmd = Command::new(env!("CARGO_BIN_EXE_telegram-archive"));
    viewer_cmd
        .current_dir(root)
        .env_clear()
        .env("TZ", "UTC")
        .env("BACKUP_PATH", root)
        .env("DATABASE_URL", &db_url)
        .env("VIEWER_HOST", "127.0.0.1")
        .env("VIEWER_PORT", port.to_string())
        .arg("viewer")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    keep_win(&mut viewer_cmd);
    let mut child = viewer_cmd.spawn().unwrap();

    let stderr = child.stderr.take().unwrap();
    let (stderr_buf, reader_handle) =
        read_lines_until(stderr, "Viewer listening on", Duration::from_secs(10));
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader_handle.join();
    assert_eq!(
        stderr_buf
            .matches("Viewer authentication is not configured")
            .count(),
        1,
        "expected viewer startup to log unconfigured auth once, got:
{stderr_buf}"
    );
    assert!(
        stderr_buf.contains("ERROR - Viewer authentication is not configured"),
        "expected ERROR line at viewer startup, got:
{stderr_buf}"
    );
}

#[test]
fn missing_env_file_reports_file_does_not_exist() {
    let dir = tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_telegram-archive"));
    cmd.current_dir(dir.path()).env_clear();
    for key in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }
    let output = cmd
        .args(["--env-file", "missing.env", "check-health"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(
        err.contains("does not exist") && !err.contains("entity not found"),
        "missing --env-file message was not plain: {err}"
    );
}

fn read_lines_until<R: std::io::Read + Send + 'static>(
    stream: R,
    stop: &str,
    timeout: std::time::Duration,
) -> (String, std::thread::JoinHandle<()>) {
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = std::thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stream);
        loop {
            let mut line = String::new();
            match std::io::BufRead::read_line(&mut reader, &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            }
        }
    });
    let mut buf = String::new();
    let deadline = std::time::Instant::now() + timeout;
    while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
        match rx.recv_timeout(remaining) {
            Ok(line) => {
                buf.push_str(&line);
                if line.contains(stop) {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    (buf, handle)
}

#[test]
fn startup_reader_respects_timeout_when_stderr_blocks() {
    struct BlockingReader(std::sync::mpsc::Receiver<()>);
    impl std::io::Read for BlockingReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            let _ = self.0.recv();
            Ok(0)
        }
    }

    let (tx, rx) = std::sync::mpsc::channel();
    // Unblock after 400ms so a blocking implementation fails cleanly instead of hanging.
    let guard = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        let _ = tx.send(());
    });
    let start = std::time::Instant::now();
    let (_, reader_handle) = read_lines_until(
        BlockingReader(rx),
        "Viewer listening on",
        std::time::Duration::from_millis(50),
    );
    let elapsed = start.elapsed();
    let _ = guard.join();
    let _ = reader_handle.join();
    assert!(
        elapsed < std::time::Duration::from_millis(200),
        "blocking read exceeded timeout: took {elapsed:?}"
    );
}
