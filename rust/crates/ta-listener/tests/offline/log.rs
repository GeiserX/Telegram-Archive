// SPDX-License-Identifier: GPL-3.0-or-later
//! The warnings and errors that 9.x logs from its listener.
use super::*;

/// The lines above INFO since the last call.
pub(super) fn problems(log: &ta_say::Captured) -> Vec<String> {
    let mut lines = log.take();
    lines.retain(|line| !line.starts_with("INFO"));
    lines
}

fn warned(lines: &[&str]) -> Vec<String> {
    let line = |text| format!("WARNING - telegram_archive.listener - {text}");
    lines.iter().map(line).collect()
}

/// listener.py:2673
#[tokio::test]
async fn a_failed_status_write_is_one_line_at_the_start() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    sqlx::query(
        "CREATE TRIGGER full BEFORE INSERT ON metadata BEGIN SELECT RAISE(ABORT,'secret'); END",
    )
    .execute(&p)
    .await
    .unwrap();
    let log = ta_say::capture();
    let done = std::future::ready(());
    l.drive(&mut no_updates(), &mut Offline, done)
        .await
        .unwrap();
    let lines = problems(&log);
    assert_eq!(lines.len(), 1, "{lines:?}");
    let start = "WARNING - telegram_archive.listener - Could not write listener status to DB: ";
    assert!(lines[0].starts_with(start), "{lines:?}");
    assert!(!lines[0].contains("secret"), "{lines:?}");
    sqlx::query("DROP TRIGGER full").execute(&p).await.unwrap();
    let done = std::future::ready(());
    l.drive(&mut no_updates(), &mut Offline, done)
        .await
        .unwrap();
    assert_eq!(problems(&log), Vec::<String>::new());
}

fn no_updates() -> Feed {
    Feed {
        queue: VecDeque::new(),
        acks: 0,
        fail_ack: false,
        held: None,
    }
}

const OFF: &str = "SYNC_DELETIONS_EDITS is off, so they stay unrecorded; enable it for a backup run to record them";

/// listener.py:1580 and the block itself, 2723-2731.
#[tokio::test]
async fn the_limiter_logs_its_block_once_and_each_event_that_it_refuses() {
    let _clock = ta_clock::fix(instant(0).and_utc());
    let cfg = guarded("2");
    let (mut l, p) = setup(&cfg).await;
    rows(&mut l, 2..=7).await;
    let log = ta_say::capture();
    let event = batch(vec![delete(&[2, 3, 4, 5])]);
    let mut feed = no_updates();
    feed.queue.push_back(event);
    feed.fail_ack = true;
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    let mut lines = problems(&log);
    let until = lines.remove(5);
    let start = "WARNING - telegram_archive.listener -    Chat blocked until: ";
    assert!(until.starts_with(start), "{until}");
    let rule = "=".repeat(70);
    let refused = |ids: &str| {
        let count = ids.split(", ").count();
        format!(
            "🛡️ Rate limiter blocked {count} deletion(s), not applied, message ids: {ids}. {OFF}"
        )
    };
    let first = refused("4, 5");
    let blocked = "   🚫 Currently blocked chats: 1";
    // The deletion that trips the limiter counts too, as in check_operation.
    let discarded =
        |n| format!("      {n} deletions discarded - Rate limit: 3 deletions in 30s (max: 2)");
    let expected = [
        &rule,
        "🛡️ RATE LIMIT TRIGGERED",
        "   Operation type: deletion",
        "   Operations in 30s: 3 (max: 2)",
        "   First 2 were applied, remaining blocked",
        &rule,
        &first,
        "",
        blocked,
        &discarded(2),
    ];
    assert_eq!(lines, warned(&expected));
    // The same event again: the block is stored with the deletion that started
    // it, so only the one after it is refused, and logged, a second time.
    feed.fail_ack = false;
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(
        problems(&log),
        warned(&[&refused("5"), "", blocked, &discarded(3)])
    );
    // A later event in the block has its own line, and no new block.
    let later = batch(vec![delete(&[6]), delete(&[7])]);
    l.apply(&mut Offline, &later).await.unwrap();
    assert_eq!(problems(&log), warned(&[&refused("6"), &refused("7")]));
    drop(p);
}

/// The refused line says what records the deletions later.
#[tokio::test]
async fn a_refused_deletion_names_the_setting_that_records_it() {
    let _clock = ta_clock::fix(instant(0).and_utc());
    let recent = "SYNC_DELETIONS_EDITS is on with SYNC_DELETIONS_EDITS_DAYS=7, so the next backup records those posted in the last 7 days; older ones";
    for (days, older, expected) in [
        (
            "0",
            "0",
            "SYNC_DELETIONS_EDITS is on, so the next backup records them".to_owned(),
        ),
        (
            "7",
            "0",
            format!("{recent} only on a full pass (SYNC_DELETIONS_EDITS_DAYS=0)"),
        ),
        (
            "7",
            "50",
            format!("{recent} when the rotation (SYNC_DELETIONS_EDITS_OLDER_PER_RUN) reaches them"),
        ),
    ] {
        let cfg = config(&[
            ("LISTEN_DELETIONS", "true"),
            ("DELETION_MODE", "hard"),
            ("MASS_OPERATION_THRESHOLD", "1"),
            ("SYNC_DELETIONS_EDITS", "true"),
            ("SYNC_DELETIONS_EDITS_DAYS", days),
            ("SYNC_DELETIONS_EDITS_OLDER_PER_RUN", older),
        ]);
        let (mut l, _p) = setup(&cfg).await;
        rows(&mut l, 2..=3).await;
        let log = ta_say::capture();
        l.apply(&mut Offline, &batch(vec![delete(&[2, 3])]))
            .await
            .unwrap();
        let line = problems(&log).pop().unwrap();
        assert!(
            line.ends_with(&format!("message ids: 3. {expected}")),
            "{line}"
        );
    }
}

/// db/adapter.py: a deletion without its chat, for an id in several chats.
#[tokio::test]
async fn an_ambiguous_deletion_names_the_message_and_how_many_chats_have_it() {
    let cfg = config(&[("LISTEN_DELETIONS", "true")]);
    let (mut l, _p) = setup(&cfg).await;
    let seed = [7, 8, 9].map(|chat| new(msg(chat, 1, "secret")));
    l.apply(&mut Offline, &batch(seed.into())).await.unwrap();
    let log = ta_say::capture();
    // An id that no chat has is no problem.
    l.apply(&mut Offline, &batch(vec![delete(&[1, 2])]))
        .await
        .unwrap();
    let expected = "WARNING - telegram_archive.db.adapter - Message 1 found in 3 chats, skipping ambiguous deletion";
    assert_eq!(problems(&log), [expected]);
}

/// A transport that answers a file request with this.
struct Answer(Option<Vec<u8>>);
impl Client for Answer {
    async fn dialogs(&mut self, _: bool) -> Result<Vec<User>> {
        panic!()
    }
    async fn history(&mut self, _: i64, _: i64) -> Result<()> {
        panic!()
    }
    fn history_observed_at(&self) -> chrono::NaiveDateTime {
        unreachable!("a listener never returns history rows")
    }
    async fn next_message(&mut self) -> Result<Option<Message>> {
        panic!()
    }
    async fn pinned(&mut self, _: i64, _: usize) -> Result<Vec<i64>> {
        panic!()
    }
    async fn folders(&mut self) -> Result<Vec<Folder>> {
        panic!()
    }
    async fn download(&mut self, _: i64, _: i64, _: &Document) -> Result<Vec<u8>> {
        self.0.clone().ok_or(ta_backup::Error::Client)
    }
}

/// listener.py:1525 and the outcomes of the download itself.
#[tokio::test]
async fn a_live_download_says_why_it_saved_no_file_or_another_one() {
    const ERROR: &str = "ERROR - telegram_archive.listener - Error downloading media: ";
    let kept = "WARNING - telegram_archive.listener - Kept a new download beside a cut-short media file whose bytes differ from it";
    let replaced = "INFO - telegram_archive.listener - Replaced a media file whose earlier download had stopped early";
    let whole = Some(vec![1, 2, 3]);
    for (name, on_disk, answer, expected) in [
        ("refused", None, None, Some(ERROR)),
        ("short", None, Some(vec![1]), Some(ERROR)),
        ("other bytes", Some(vec![9, 9]), whole.clone(), Some(kept)),
        (
            "same start",
            Some(vec![1, 2]),
            whole.clone(),
            Some(replaced),
        ),
        ("whole", None, whole, None),
    ] {
        let root = tempfile::tempdir().unwrap();
        let cfg = config(&[("BACKUP_PATH", root.path().to_str().unwrap())]);
        let (mut l, _p) = setup(&cfg).await;
        if let Some(bytes) = on_disk {
            let chat = cfg.media_path.join("7");
            std::fs::create_dir_all(&chat).unwrap();
            std::fs::write(chat.join("12345_test.bin"), bytes).unwrap();
        }
        let log = ta_say::capture();
        l.apply(&mut Answer(answer), &batch(vec![new(doc(12345))]))
            .await
            .unwrap();
        let mut lines = log.take();
        lines.retain(|line| !line.contains('📩'));
        assert_eq!(
            lines.len(),
            usize::from(expected.is_some()),
            "{name}: {lines:?}"
        );
        assert!(
            lines.iter().all(|line| line.starts_with(expected.unwrap())),
            "{name}: {lines:?}"
        );
    }
}

/// The chat folder cannot be made. The reason names no path.
#[tokio::test]
async fn a_live_download_without_a_folder_names_the_error_and_no_path() {
    let root = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", root.path().to_str().unwrap())]);
    let (mut l, _p) = setup(&cfg).await;
    std::fs::create_dir_all(&cfg.media_path).unwrap();
    std::fs::write(cfg.media_path.join("7"), b"").unwrap();
    let log = ta_say::capture();
    l.apply(&mut NoTransfer, &batch(vec![new(doc(12345))]))
        .await
        .unwrap();
    let lines = problems(&log);
    assert_eq!(lines.len(), 1, "{lines:?}");
    let start = "ERROR - telegram_archive.listener - Error downloading media: I/O error (";
    assert!(lines[0].starts_with(start), "{lines:?}");
    let name = root.path().file_name().unwrap().to_str().unwrap();
    assert!(!lines[0].contains(name), "{lines:?}");
}

/// The folder that this user cannot write has its name in the line, without
/// the chat id of a chat folder.
#[cfg(unix)]
#[tokio::test]
async fn a_live_download_names_a_folder_it_cannot_write() {
    use std::os::unix::fs::PermissionsExt;
    for (locked, inside) in [("", ""), ("_shared", ""), ("7", "a folder in ")] {
        let root = tempfile::tempdir().unwrap();
        let cfg = config(&[("BACKUP_PATH", root.path().to_str().unwrap())]);
        let (mut l, _p) = setup(&cfg).await;
        let folder = cfg.media_path.join(locked);
        std::fs::create_dir_all(&folder).unwrap();
        let mode = |n| {
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(n)).unwrap();
        };
        mode(0o555);
        if tempfile::tempdir_in(&folder).is_ok() {
            eprintln!("skipped: root can write every folder");
            return;
        }
        let log = ta_say::capture();
        let applied = l
            .apply(
                &mut Answer(Some(vec![1, 2, 3])),
                &batch(vec![new(doc(12345))]),
            )
            .await;
        mode(0o755);
        applied.unwrap();
        let mut lines = log.take();
        lines.retain(|line| line.starts_with("ERROR"));
        assert_eq!(lines.len(), 1, "{locked}: {lines:?}");
        let named = if inside.is_empty() {
            cfg.media_path.join(locked)
        } else {
            cfg.media_path.clone()
        };
        let start = format!(
            "ERROR - telegram_archive.listener - Error downloading media: I/O error (PermissionDenied) in {inside}{}. This program runs as UID ",
            named.display()
        );
        let start = start.replace("/. This", ". This");
        assert!(lines[0].starts_with(&start), "{locked}: {lines:?}");
    }
}

/// listener.py:700
#[tokio::test]
async fn a_malformed_list_of_followed_groups_is_one_line() {
    let cfg = config(&[("FOLLOW_CHAT_MIGRATIONS", "true")]);
    let (mut l, p) = setup(&cfg).await;
    sqlx::query("INSERT INTO metadata(key,value) VALUES('followed_migrations','[-1000000000008]')")
        .execute(&p)
        .await
        .unwrap();
    let malformed = warned(&["Malformed followed_migrations metadata; ignoring"]);
    for (value, expected) in [
        ("[-1000000000008]", vec![]),
        ("", vec![]),
        // Another kind of value is no problem in 9.x either.
        ("{}", vec![]),
        ("[secret", malformed),
    ] {
        sqlx::query("UPDATE metadata SET value=$1 WHERE key='followed_migrations'")
            .bind(value)
            .execute(&p)
            .await
            .unwrap();
        let log = ta_say::capture();
        l.reload_scope().await.unwrap();
        assert_eq!(problems(&log), expected, "{value}");
    }
}
