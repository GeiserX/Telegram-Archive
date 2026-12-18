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
