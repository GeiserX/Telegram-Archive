// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

const CHILD: &str = "TA_RESUME_HELD_STORE_CHILD";
const NAME: &str = "runtime::resume_tests::a_held_store_reports_without_a_panic_on_a_closed_stderr";

/// Resume one account whose store another holder has locked, in this process.
#[cfg(unix)]
fn resume_held() {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config::from_map([
        ("BACKUP_PATH", dir.path().join("backups").to_str().unwrap()),
        ("SESSION_DIR", dir.path().join("session").to_str().unwrap()),
        ("TELEGRAM_API_ID", "1"),
        ("TELEGRAM_API_HASH", "test-value"),
        ("TELEGRAM_PHONE", "00001"),
    ])
    .unwrap();
    let store = &cfg.account(1).unwrap().session_path;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(store)
        .unwrap();
    let mut files = std::fs::OpenOptions::new();
    files.read(true).write(true).create(true).mode(0o600);
    files.open(store.join("session.sqlite")).unwrap();
    let marker = files.open(store.join("ta-telegram-sqlx-v1")).unwrap();
    marker.try_lock().unwrap();
    let resumed = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(resume(&cfg, 1));
    println!("resumed {}", resumed.is_ok());
}

/// The held-store message goes to stderr while other accounts' clients may
/// be held, so a closed stderr must not panic. The control run, with stderr
/// open, proves the message path ran.
#[cfg(unix)]
#[test]
fn a_held_store_reports_without_a_panic_on_a_closed_stderr() {
    use std::process::{Command, Stdio};
    if std::env::var_os(CHILD).is_some() {
        resume_held();
        return;
    }
    let child = |stderr: Stdio| {
        Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .stdin(Stdio::null())
            .stderr(stderr)
            .output()
            .unwrap()
    };
    let open = child(Stdio::piped());
    assert!(
        String::from_utf8_lossy(&open.stderr)
            .contains("Account 1: another Telegram Archive process"),
        "{open:?}"
    );
    assert!(
        String::from_utf8_lossy(&open.stdout).contains("resumed false"),
        "{open:?}"
    );
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let closed = child(writer.into());
    assert!(
        String::from_utf8_lossy(&closed.stdout).contains("resumed false"),
        "{closed:?}"
    );
}

const SIGNED_OUT_CHILD: &str = "TA_RESUME_SIGNED_OUT_CHILD";
const SIGNED_OUT: &str =
    "runtime::resume_tests::a_logged_out_session_reports_the_9x_sign_in_message";

/// Resume one account whose only session is a 9.x Telethon file with no
/// authorization key, as after a logout. Nothing reaches Telegram.
fn resume_logged_out() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = Config::from_map([
        ("BACKUP_PATH", dir.path().join("backups").to_str().unwrap()),
        ("SESSION_DIR", dir.path().join("session").to_str().unwrap()),
        ("TELEGRAM_API_ID", "1"),
        ("TELEGRAM_API_HASH", "test-value"),
        ("TELEGRAM_PHONE", "00001"),
    ])
    .unwrap();
    let store = cfg.account(1).unwrap().session_path.clone();
    std::fs::create_dir_all(store.parent().unwrap()).unwrap();
    let mut file = store.into_os_string();
    file.push(".session");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        use sqlx::{ConnectOptions, Executor};
        let mut db = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&file)
            .create_if_missing(true)
            .connect()
            .await
            .unwrap();
        db.execute(
            "CREATE TABLE version (version INTEGER PRIMARY KEY);
             INSERT INTO version VALUES (7);
             CREATE TABLE sessions (dc_id INTEGER PRIMARY KEY, server_address TEXT,
                 port INTEGER, auth_key BLOB);
             INSERT INTO sessions VALUES (2, '149.154.167.51', 443, NULL);",
        )
        .await
        .unwrap();
        sqlx::Connection::close(db).await.unwrap();
    });
    let resumed = runtime.block_on(resume(&cfg, 1));
    println!("resumed {}", resumed.is_ok());
}

/// A logged-out session fails the account with 9.14.2's sign-in sentence and
/// login page, which every command and the scheduler resume through. Before,
/// only "could not resume" or a scheduler event said anything.
#[test]
fn a_logged_out_session_reports_the_9x_sign_in_message() {
    use std::process::{Command, Stdio};
    if std::env::var_os(SIGNED_OUT_CHILD).is_some() {
        resume_logged_out();
        return;
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args([SIGNED_OUT, "--exact", "--nocapture", "--test-threads=1"])
        .env(SIGNED_OUT_CHILD, "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!("Account 1: {}", ta_backup::SIGN_IN))
            && stderr.contains("Configure only this account with an unused session name.")
            && stderr.contains("archive-tg auth")
            && stderr.contains("docker compose run --rm telegram-backup auth"),
        "rejected login needs a fresh session name: {stderr}"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("resumed false"),
        "{out:?}"
    );
}

#[tokio::test]
async fn missing_second_store_explains_single_account_auth() {
    const CHILD: &str = "TA_TEST_SECOND_MISSING_STORE";
    if std::env::var_os(CHILD).is_some() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config::from_map([
            ("SESSION_DIR", dir.path().to_str().unwrap()),
            ("TG_ACCOUNT_1_API_ID", "1"),
            ("TG_ACCOUNT_1_API_HASH", "example"),
            ("TG_ACCOUNT_1_PHONE_NUMBER", "+10000000001"),
            ("TG_ACCOUNT_2_API_ID", "2"),
            ("TG_ACCOUNT_2_API_HASH", "example"),
            ("TG_ACCOUNT_2_PHONE_NUMBER", "+10000000002"),
        ])
        .unwrap();
        std::fs::create_dir_all(&cfg.account(1).unwrap().session_path).unwrap();
        assert!(resume(&cfg, 2).await.is_err());
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "runtime::resume_tests::missing_second_store_explains_single_account_auth",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success()
            && err.contains("Account 2:")
            && err.contains("Configure only this account")
            && err.contains(AUTH_COMMAND)
            && !err.contains("unused session name"),
        "other accounts block auth: {err}"
    );
}
