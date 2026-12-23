// SPDX-License-Identifier: GPL-3.0-or-later
//! The lines of a backup, with 9.16.0's words. They name no chat.
use super::*;

const NONE: [(&str, &str); 0] = [];

/// The result of one sweep of the synthetic forum, and its lines.
async fn sweep(
    source: Fake,
    config: &[(&str, &str)],
    dialog: Dialog,
) -> (std::result::Result<Report, CaptureError>, Vec<String>) {
    let temp = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), temp.path().join("media"), OWNER, 1, "A")
        .await
        .unwrap();
    let config = Config::from_map(config.iter().copied()).unwrap();
    let mut client = client(source, &db, archive.account_id(), &config);
    // `insert` would keep the dialog that `client` put there.
    client.catalog.peers.insert(CHAT, dialog);
    let log = ta_say::capture();
    let result = client.run(&archive).await;
    (result, log.take())
}

fn denied() -> RpcError {
    RpcError::Rpc {
        code: 400,
        name: "CHANNEL_PRIVATE".into(),
        value: None,
    }
}

fn wait() -> RpcError {
    RpcError::Flood {
        seconds: 40,
        premium: false,
    }
}

#[tokio::test]
async fn a_backup_logs_its_progress_in_the_words_of_9x() {
    let (result, said) = sweep(Fake::default(), &NONE, forum_dialog()).await;
    assert_eq!(result.unwrap().messages, 3);
    assert_eq!(
        said,
        [
            "INFO - telegram_archive.telegram_backup - Backing up 1 dialogs after filtering",
            "INFO - telegram_archive.telegram_backup - No additional archived dialogs to back up",
            "INFO - telegram_archive.telegram_backup - [1/1] Backing up",
            "INFO - telegram_archive.telegram_backup -   \u{2192} Resolved 1 topic emojis",
            "INFO - telegram_archive.telegram_backup -   \u{2192} Backed up 2 forum topics via API",
            "INFO - telegram_archive.telegram_backup -   \u{2192} Processed 2 messages...",
            "INFO - telegram_archive.telegram_backup -   \u{2192} Backed up 3 new messages",
            "INFO - telegram_archive.telegram_backup - Checking for forum topics...",
            "INFO - telegram_archive.telegram_backup -   \u{2192} Resolved 1 topic emojis",
            "INFO - telegram_archive.telegram_backup -   \u{2192} Backed up 2 forum topics via API",
            "INFO - telegram_archive.telegram_backup - Backing up chat folders...",
        ]
    );
}

/// 9.16.0 says it for every run, with a forum or without.
#[tokio::test]
async fn a_run_without_a_forum_still_says_that_it_checks_the_topics() {
    let mut dialog = forum_dialog();
    dialog.forum = false;
    let (_, said) = sweep(Fake::default(), &NONE, dialog).await;
    assert_eq!(
        said[2..],
        [
            "INFO - telegram_archive.telegram_backup - [1/1] Backing up",
            "INFO - telegram_archive.telegram_backup -   \u{2192} Processed 2 messages...",
            "INFO - telegram_archive.telegram_backup -   \u{2192} Backed up 3 new messages",
            "INFO - telegram_archive.telegram_backup - Checking for forum topics...",
            "INFO - telegram_archive.telegram_backup - Backing up chat folders...",
        ]
    );
}

/// LOG_CHAT_TITLES=true adds the title of a group or channel, as
/// docs/operations/troubleshooting.md says. Without it no line has a name.
#[tokio::test]
async fn only_log_chat_titles_puts_a_title_in_the_log() {
    let (_, said) = sweep(Fake::default(), &NONE, forum_dialog()).await;
    assert!(!said.iter().any(|l| l.contains("Forum")), "{said:?}");
    let (_, said) = sweep(
        Fake::default(),
        &[
            ("LOG_CHAT_TITLES", "true"),
            ("PRIORITY_CHAT_IDS", "-1000000000007"),
        ],
        forum_dialog(),
    )
    .await;
    assert_eq!(
        said[1],
        "INFO - telegram_archive.telegram_backup - \u{1f4cc} 1 priority chat(s) will be processed first"
    );
    assert_eq!(
        said[3],
        "INFO - telegram_archive.telegram_backup - [1/1] Backing up: \"Forum\""
    );
    let mut archived = forum_dialog();
    archived.archived = true;
    let (_, said) = sweep(Fake::default(), &[("LOG_CHAT_TITLES", "true")], archived).await;
    assert_eq!(
        said[..7],
        [
            "INFO - telegram_archive.telegram_backup - Backing up 0 dialogs after filtering",
            "INFO - telegram_archive.telegram_backup - Backing up 1 additional archived dialogs...",
            "INFO - telegram_archive.telegram_backup -   [Archived 1/1]: \"Forum\"",
            "INFO - telegram_archive.telegram_backup -   \u{2192} Resolved 1 topic emojis",
            "INFO - telegram_archive.telegram_backup -   \u{2192} Backed up 2 forum topics via API",
            "INFO - telegram_archive.telegram_backup -   \u{2192} Processed 2 messages...",
            "INFO - telegram_archive.telegram_backup -     \u{2192} Backed up 3 new messages",
        ]
    );
}

/// The other person of a private chat is not named, with the setting too.
#[test]
fn a_private_chat_has_no_name_in_the_log() {
    let mut progress = progress::Progress::default();
    let mut dialog = forum_dialog();
    dialog.name = "Test Person".into();
    let log = ta_say::capture();
    progress.start(8, &dialog, true, false);
    assert_eq!(
        log.take(),
        ["INFO - telegram_archive.telegram_backup - [1/0] Backing up: private chat"]
    );
}

#[test]
fn a_run_without_chats_says_so() {
    let mut progress = progress::Progress::default();
    let log = ta_say::capture();
    progress.list(false, &[], &ta_config::Ids::new());
    progress.list(true, &[], &ta_config::Ids::new());
    assert_eq!(
        log.take(),
        [
            "INFO - telegram_archive.telegram_backup - Backing up 0 dialogs after filtering",
            "INFO - telegram_archive.telegram_backup - No dialogs to back up after filtering",
        ]
    );
}

/// The supergroup that a followed group became can be out of reach for one
/// run. The run goes on without it.
#[tokio::test]
async fn a_followed_supergroup_that_is_out_of_reach_is_logged() {
    let id = -1_000_000_000_005;
    let source = Fake {
        down: migrations::channel(id),
        ..Default::default()
    };
    let log = ta_say::capture();
    let admitted = Catalog::default()
        .admit_followed(&source, &ta_config::Ids::from([id]))
        .await;
    assert!(admitted.unwrap().is_empty());
    let expected = format!(
        "WARNING - telegram_archive.telegram_backup - Followed supergroup is inaccessible this run: {}",
        reason(&RpcError::Disconnected)
    );
    assert_eq!(log.take(), [expected]);
}

/// The warning comes once, although the turn of a forum begins twice.
#[test]
fn a_chat_in_both_dialog_lists_is_named_as_not_archived() {
    let mut progress = progress::Progress::default();
    let log = ta_say::capture();
    for _ in 0..2 {
        progress.start(CHAT, &forum_dialog(), false, true);
    }
    assert_eq!(
        log.take(),
        [
            "WARNING - telegram_archive.telegram_backup -   Chat appears in both regular and archived dialog lists - treating as NOT archived",
            "INFO - telegram_archive.telegram_backup - [1/0] Backing up",
        ]
    );
}

#[tokio::test]
async fn a_chat_without_access_is_skipped_with_the_code() {
    let source = Fake {
        refuses: vec![("page", denied)],
        ..Default::default()
    };
    let (result, said) = sweep(source, &NONE, forum_dialog()).await;
    assert_eq!(result.unwrap().inaccessible, 1);
    assert!(
        said.contains(
            &"WARNING - telegram_archive.telegram_backup -   \u{2192} Skipped (no access): Telegram RPC 400: CHANNEL_PRIVATE"
                .into()
        ),
        "{said:?}"
    );
    assert!(!said.iter().any(|l| l.contains("new messages")), "{said:?}");
}

/// Best-effort requests keep the sweep going and say what is missing.
#[tokio::test]
async fn a_failed_side_request_is_logged_and_the_backup_goes_on() {
    for (request, error, expected) in [
        (
            "description",
            denied as fn() -> RpcError,
            "WARNING - telegram_archive.telegram_backup - Could not fetch a chat description: Telegram RPC 400: CHANNEL_PRIVATE",
        ),
        (
            "description",
            wait,
            "WARNING - telegram_archive.telegram_backup - Chat descriptions are skipped for the rest of this run after a FloodWait of 40s",
        ),
        (
            "icons",
            denied,
            "WARNING - telegram_archive.telegram_backup -   \u{2192} Could not resolve topic emojis: Telegram RPC 400: CHANNEL_PRIVATE",
        ),
    ] {
        let source = Fake {
            refuses: vec![(request, error)],
            ..Default::default()
        };
        let config = [("DOWNLOAD_CHAT_DESCRIPTION", "true")];
        let (result, said) = sweep(source, &config, forum_dialog()).await;
        assert_eq!(result.unwrap().messages, 3);
        let count = said.iter().filter(|l| *l == expected).count();
        // A forum's topics are read before and after its history.
        let reads = if request == "icons" { 2 } else { 1 };
        assert_eq!(count, reads, "{request}: {said:?}");
    }
}

/// A partial rich message names its cause, once per message. The pause after
/// a flood wait is said where the request is sent (`ta-telegram`).
#[tokio::test]
async fn a_partial_rich_message_logs_its_cause() {
    let partial = |id| {
        let mut m = raw(id);
        // A message with its own text never asks for the rest.
        m.message.clear();
        m.rich_message = Some(rich("part", true));
        e::Message::from(m)
    };
    for (error, count) in [(denied as fn() -> RpcError, 2), (wait, 0)] {
        let source = Fake {
            refuses: vec![("rich", error)],
            ..scripted(vec![partial(4), partial(5)])
        };
        let (result, said) = sweep(source, &NONE, forum_dialog()).await;
        assert_eq!(result.unwrap().messages, 2);
        let expected = "WARNING - telegram_archive.telegram_backup - Could not fetch the rest of a partial rich message: Telegram RPC 400: CHANNEL_PRIVATE";
        assert_eq!(
            said.iter().filter(|l| *l == expected).count(),
            count,
            "{said:?}"
        );
    }
}

/// A sentence for the log never holds a path.
#[test]
fn a_reason_gives_no_path() {
    let file = std::io::Error::other("/home/someone/session");
    assert_eq!(reason(&file.into()), "I/O error (Other)");
}

/// The count of the full batches of a chat, not of its new rows.
#[tokio::test]
async fn each_full_batch_logs_the_running_count() {
    let rows = (1..=5).map(|id| raw(id).into()).collect();
    let (_, said) = sweep(scripted(rows), &NONE, forum_dialog()).await;
    let said: Vec<_> = said.iter().filter(|l| l.contains("Processed")).collect();
    let line = |n| {
        format!("INFO - telegram_archive.telegram_backup -   \u{2192} Processed {n} messages...")
    };
    assert_eq!(said, [&line(2), &line(4)]);
}

/// Topics that the archive did not store are not said to be backed up, also
/// when the next listing of the same run fails.
#[tokio::test]
async fn topics_are_backed_up_only_when_the_archive_has_them() {
    for rejected in [None, Some(("topics after the history", denied as Failure))] {
        let temp = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::raw_sql(
            "CREATE TRIGGER full BEFORE INSERT ON forum_topics BEGIN SELECT RAISE(ABORT,'full'); END;",
        )
        .execute(pool)
        .await
        .unwrap();
        let archive = Archive::open(db.clone(), temp.path().into(), OWNER, 1, "A")
            .await
            .unwrap();
        let config = Config::from_map(NONE).unwrap();
        let source = Fake {
            rejected,
            ..Default::default()
        };
        let mut client = client(source, &db, archive.account_id(), &config);
        let log = ta_say::capture();
        client.run(&archive).await.unwrap();
        let said = log.take();
        let count = |text| said.iter().filter(|l| l.contains(text)).count();
        let failed = usize::from(rejected.is_some());
        assert_eq!(count("Resolved 1"), 2 - failed, "{said:?}");
        assert_eq!(
            count("Could not refresh forum topics: "),
            2 - failed,
            "{said:?}"
        );
        assert_eq!(count("GetForumTopicsRequest failed "), failed, "{said:?}");
        assert_eq!(count("forum topics via API"), 0, "{said:?}");
    }
}

/// The second run meets a stored file whose link points at nothing.
#[cfg(unix)]
#[tokio::test]
async fn broken_shared_links_are_one_warning_with_a_count() {
    let temp = tempfile::tempdir().unwrap();
    let media_path = temp.path().join("media");
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let mut row = raw(4);
    row.media = Some(media(12));
    for (verify, count) in [("false", 0), ("false", 1), ("true", 0)] {
        let archive = Archive::open(db.clone(), media_path.clone(), OWNER, 1, "A")
            .await
            .unwrap();
        let config = Config::from_map([("VERIFY_MEDIA", verify)]).unwrap();
        let rows = vec![row.clone().into()];
        let mut client = client(scripted(rows), &db, archive.account_id(), &config);
        let log = ta_say::capture();
        client.run(&archive).await.unwrap();
        let said = log.take();
        let warned: Vec<_> = said.iter().filter(|l| l.contains("_shared")).collect();
        assert_eq!(warned.len(), count, "{said:?}");
        assert!(
            warned.iter().all(|l| l.starts_with(
                "WARNING - telegram_archive.telegram_backup - This run met 1 downloaded media file(s)"
            ) && l.contains("archive-tg check-media")),
            "{said:?}"
        );
        std::fs::remove_dir_all(media_path.join("_shared")).unwrap();
        std::fs::create_dir(media_path.join("_shared")).unwrap();
        sqlx::raw_sql(
            "UPDATE sync_status SET last_message_id=0; UPDATE chats SET last_synced_message_id=0;",
        )
        .execute(pool)
        .await
        .unwrap();
    }
}
