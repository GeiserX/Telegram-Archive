// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use serde_json::{Value, json};

// A valid, correctly ordered history envelope with an invalid sender reference.
fn broken(id: i32) -> e::Message {
    let mut m = raw(id);
    m.from_id = Some(t::PeerUser { user_id: -1 }.into());
    m.into()
}

pub(super) async fn record(db: &Database, account: i32) -> Option<Value> {
    let key = match account {
        1 => format!("message_failures_{CHAT}"),
        _ => format!("message_failures_{CHAT}_account_{account}"),
    };
    let raw: Option<String> = with_pool!(
        db,
        pool,
        sqlx::query_scalar("SELECT value FROM metadata WHERE key=$1")
            .bind(&key)
            .fetch_optional(pool)
            .await
            .unwrap()
    );
    raw.map(|s| serde_json::from_str(&s).unwrap())
}

async fn cursor(db: &Database, account: i32) -> i64 {
    with_pool!(
        db,
        pool,
        sqlx::query_scalar(
            "SELECT last_message_id FROM sync_status WHERE account_id=$1 AND chat_id=$2"
        )
        .bind(account)
        .bind(CHAT)
        .fetch_optional(pool)
        .await
        .unwrap()
        .unwrap_or(0)
    )
}

async fn run(db: &Database, a: &Archive, cfg: &Config, rows: Vec<e::Message>) -> usize {
    client(scripted(rows), db, a.account_id(), cfg)
        .run(a)
        .await
        .unwrap()
        .messages_read
}

// Shared by the SQLite and PostgreSQL history scenarios. The preceding sweep
// checkpointed 8. The two failures straddle a full batch and a partial batch.
pub(super) async fn multiple_failures(db: &Database, a: &Archive, cfg: &Config) {
    let account = a.account_id();
    let rows = || vec![message(9), broken(10), message(11), broken(12), message(13)];
    for (start, end, count, frozen, ids) in [
        (8, 9, 3, 10, vec![]),
        (9, 11, 2, 12, vec![10]),
        (11, 13, 1, 0, vec![10, 12]),
        (13, 13, 0, 0, vec![10, 12]),
    ] {
        let mut c = client(scripted(rows()), db, account, cfg);
        assert_eq!(c.run(a).await.unwrap().messages_read, count);
        assert_eq!(*c.source.starts.lock().unwrap(), [start]);
        assert_eq!(cursor(db, account).await, end);
        assert_eq!(
            record(db, account).await.unwrap(),
            json!({
                "frozen_id": frozen, "runs": i32::from(frozen != 0),
                "given_up_total": ids.len(), "given_up_ids": ids,
            })
        );
        let stored: Vec<i64> = with_pool!(
            db,
            pool,
            sqlx::query_scalar(
                "SELECT id FROM messages WHERE account_id=$1 AND chat_id=$2 AND id>8 ORDER BY id"
            )
            .bind(account)
            .bind(CHAT)
            .fetch_all(pool)
            .await
            .unwrap()
        );
        assert_eq!(stored, [9, 11, 13]);
    }
}

/// The sweep went on, and its only chat is not on the list of completed ones,
/// although its final page did arrive.
pub(super) fn unfinished(result: std::result::Result<Report, CaptureError>) {
    let report = result.unwrap();
    assert!(report.running.is_some());
    assert_eq!((report.completed, report.unfinished), (vec![], vec![CHAT]));
}

async fn setup(root: &Path) -> (Database, Archive, Config) {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let a = Archive::open(db.clone(), root.join("media"), OWNER, 1, "A")
        .await
        .unwrap();
    let cfg = Config::from_map([("SKIP_TOPIC_IDS", format!("{CHAT}:2"))]).unwrap();
    (db, a, cfg)
}

#[tokio::test]
async fn filtered_suffix_and_recovery_are_scoped_to_the_archive_account() {
    let root = tempfile::tempdir().unwrap();
    let (db, a, cfg) = setup(root.path()).await;
    let b = Archive::open(db.clone(), root.path().join("b"), OWNER + 1, 2, "B")
        .await
        .unwrap();
    let rows = || {
        vec![
            message(1),
            broken(3),
            message(4),
            t::MessageEmpty {
                id: 5,
                peer_id: None,
            }
            .into(),
        ]
    };
    for archive in [&a, &b] {
        assert_eq!(run(&db, archive, &cfg, rows()).await, 1);
        assert_eq!(cursor(&db, archive.account_id()).await, 1);
        assert_eq!(
            record(&db, archive.account_id()).await.unwrap()["frozen_id"],
            3
        );
    }
    assert_eq!(run(&db, &b, &cfg, rows()).await, 0);
    assert_eq!(cursor(&db, 2).await, 4);
    assert_eq!(record(&db, 2).await.unwrap()["given_up_ids"], json!([3]));
    assert_eq!(run(&db, &a, &cfg, vec![message(3), message(4)]).await, 1);
    assert_eq!(cursor(&db, 1).await, 4);
    assert_eq!(
        record(&db, 1).await.unwrap(),
        json!({
            "frozen_id": 0, "runs": 0, "given_up_total": 0, "given_up_ids": [],
        })
    );
}

#[tokio::test]
async fn no_skip_without_a_durable_record_and_no_double_count_after_rollback() {
    let root = tempfile::tempdir().unwrap();
    let (db, a, cfg) = setup(root.path()).await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let rows = || vec![message(1), broken(2), message(3)];
    sqlx::query(
        "CREATE TRIGGER reject_record BEFORE INSERT ON metadata
        WHEN NEW.key LIKE 'message_failures_%' BEGIN SELECT RAISE(ABORT,'offline'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    for expected in [2, 1] {
        assert_eq!(run(&db, &a, &cfg, rows()).await, expected);
        assert_eq!(cursor(&db, 1).await, 1);
        assert_eq!(record(&db, 1).await, None);
    }
    sqlx::query("DROP TRIGGER reject_record")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO metadata(key,value) VALUES($1,'broken')")
        .bind(format!("message_failures_{CHAT}"))
        .execute(pool)
        .await
        .unwrap();
    run(&db, &a, &cfg, rows()).await;
    let frozen = record(&db, 1).await.unwrap();
    assert_eq!(frozen["frozen_id"], 2);
    assert_eq!(cursor(&db, 1).await, 1);
    sqlx::query(
        "CREATE TRIGGER ignore_record BEFORE UPDATE ON metadata
        WHEN NEW.key LIKE 'message_failures_%' AND NEW.value != OLD.value
        BEGIN SELECT RAISE(IGNORE); END",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(run(&db, &a, &cfg, rows()).await, 1);
    assert_eq!(record(&db, 1).await.unwrap(), frozen);
    assert_eq!(cursor(&db, 1).await, 1);
    sqlx::query("DROP TRIGGER ignore_record")
        .execute(pool)
        .await
        .unwrap();

    // The give-up commits first. If the checkpoint fails, the new tail row
    // rolls back and a fresh client can pass the same failure exactly once.
    sqlx::query(
        "CREATE TRIGGER fail_checkpoint BEFORE UPDATE ON sync_status
        BEGIN SELECT RAISE(ABORT,'interrupted'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut c = client(scripted(vec![broken(2), message(5)]), &db, 1, &cfg);
    unfinished(c.run(&a).await);
    assert_eq!(cursor(&db, 1).await, 1);
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM messages WHERE id=5")
            .fetch_one(pool)
            .await
            .unwrap(),
        0
    );
    let passed = record(&db, 1).await.unwrap();
    assert_eq!(passed["given_up_ids"], json!([2]));
    assert_eq!(passed["given_up_total"], 1);
    sqlx::query("DROP TRIGGER fail_checkpoint")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(run(&db, &a, &cfg, vec![broken(2)]).await, 0);
    assert_eq!(cursor(&db, 1).await, 2);
    assert_eq!(record(&db, 1).await.unwrap(), passed);
}

#[tokio::test]
async fn untrusted_pages_never_spend_a_retry() {
    let root = tempfile::tempdir().unwrap();
    let (db, a, cfg) = setup(root.path()).await;
    let mut wrong = raw(3);
    wrong.peer_id = PeerId::channel(8).unwrap().into();
    for rows in [
        vec![broken(2), wrong.into()],
        vec![broken(2), broken(2)],
        vec![broken(2), message(1)],
    ] {
        let mut c = client(scripted(rows), &db, 1, &cfg);
        unfinished(c.run(&a).await);
        assert_eq!(cursor(&db, 1).await, 0);
        assert_eq!(record(&db, 1).await, None);
    }
}

#[tokio::test]
async fn buffered_failure_never_advances_a_batch_over_an_unwritten_row() {
    let root = tempfile::tempdir().unwrap();
    let (db, a, cfg) = setup(root.path()).await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    // The whole page has already been converted when [1, 2] checkpoints.
    // Its safe prefix ends at 3, but 3 is in the next, failing transaction.
    sqlx::query(
        "CREATE TRIGGER reject_tail BEFORE INSERT ON messages WHEN NEW.id=3
         BEGIN SELECT RAISE(ABORT,'interrupted'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut c = client(
        scripted(vec![
            message(1),
            message(2),
            message(3),
            broken(5),
            message(6),
        ]),
        &db,
        1,
        &cfg,
    );
    unfinished(c.run(&a).await);
    assert_eq!(cursor(&db, 1).await, 2);
    assert_eq!(record(&db, 1).await.unwrap()["frozen_id"], 5);
}

#[tokio::test]
async fn checkpoint_interval_commits_batches_before_advancing_and_flushes_the_tail() {
    let root = tempfile::tempdir().unwrap();
    let (db, a, _) = setup(root.path()).await;
    let cfg = Config::from_map([("CHECKPOINT_INTERVAL", "2")]).unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::query(
        "CREATE TRIGGER reject_tail BEFORE INSERT ON messages WHEN NEW.id=7
         BEGIN SELECT RAISE(ABORT,'interrupted'); END",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut c = client(scripted((1..=7).map(message).collect()), &db, 1, &cfg);
    unfinished(c.run(&a).await);
    assert_eq!(cursor(&db, 1).await, 4);
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(stored, 6);
    assert_eq!(run(&db, &a, &cfg, vec![message(5), message(6)]).await, 2);
    let progress: (i64, i32) =
        sqlx::query_as("SELECT last_message_id,message_count FROM sync_status")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(progress, (6, 6));
}

#[tokio::test]
async fn replay_reports_zero_new_messages() {
    let root = tempfile::tempdir().unwrap();
    let (db, archive, cfg) = setup(root.path()).await;
    let rows = || vec![message(5), message(6), message(7)];
    let mut first = client(scripted(rows()), &db, archive.account_id(), &cfg);
    assert_eq!(first.run(&archive).await.unwrap().messages, 3);
    // Simulate a committed page whose cursor has not caught up yet.
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::query("UPDATE sync_status SET last_message_id=0")
        .execute(pool)
        .await
        .unwrap();
    let mut replay = client(scripted(rows()), &db, archive.account_id(), &cfg);
    let report = replay.run(&archive).await.unwrap();
    assert_eq!(*replay.source.starts.lock().unwrap(), [0]);
    assert_eq!(report.messages_read, 3);
    assert_eq!(report.messages, 0, "replayed rows counted as new");
}

// The connection is lost while the map previews of a stored batch are made: in
// the middle of the chat, then after its last batch. The second try makes them.
// If it loses the connection too, the chat still counts: its messages are stored.
#[cfg(unix)]
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_second_try_makes_the_map_previews_that_still_wait_on_postgres() {
    let root = tempfile::tempdir().unwrap();
    let (_cluster, db) = people::postgres().await;
    let Database::Postgres(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "CREATE SEQUENCE cuts MINVALUE 0 START 1;
        CREATE FUNCTION cut() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN
            IF nextval(''cuts'')<=1 THEN PERFORM pg_terminate_backend(pg_backend_pid()); END IF;
            RETURN NEW; END';
        CREATE TRIGGER cut BEFORE UPDATE ON media FOR EACH ROW
            WHEN (NEW.message_id=1) EXECUTE FUNCTION cut()",
    )
    .execute(pool)
    .await
    .unwrap();
    let cfg = Config::from_map([("BACKUP_PATH", root.path().to_str().unwrap())]).unwrap();
    for (index, last, previews) in [(1, Some(3), 2), (2, None, 2), (3, None, 0)] {
        // The last chat is cut in both tries.
        sqlx::query(if previews == 0 {
            "ALTER SEQUENCE cuts RESTART WITH 0"
        } else {
            "ALTER SEQUENCE cuts RESTART"
        })
        .execute(pool)
        .await
        .unwrap();
        let owner = OWNER + i64::from(index);
        let a = Archive::open(db.clone(), cfg.media_path.clone(), owner, index, "A")
            .await
            .unwrap();
        let mut rows = vec![
            location(1, f64::from(index), 11, false),
            location(2, f64::from(index) + 0.5, 11, false),
        ];
        rows.extend(last.map(message));
        let read = rows.len() as i64;
        let mut c = client(scripted(rows), &db, a.account_id(), &cfg);
        let report = c.run(&a).await.unwrap();
        assert_eq!(c.source.starts.lock().unwrap().len(), 2, "{last:?}");
        assert_eq!(
            (report.dialogs, report.completed, report.unfinished),
            (1, vec![CHAT], vec![])
        );
        assert_eq!(
            cursor(&db, a.account_id()).await,
            i64::from(last.unwrap_or(2))
        );
        let stored: (i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM messages WHERE account_id=$1),
                (SELECT COUNT(*) FROM media WHERE account_id=$1 AND downloaded=1)",
        )
        .bind(a.account_id())
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(stored, (read, previews), "{last:?}");
    }
}

// The session ends in an optional step of the only chat. No later request would
// tell it, so the step itself ends the run, with the sign-in message.
#[tokio::test]
async fn a_rejected_session_in_an_optional_step_ends_the_run() {
    let mut part = raw(6);
    part.message.clear();
    part.rich_message = Some(rich("synthetic", true));
    let cfg = Config::from_map([("DOWNLOAD_CHAT_DESCRIPTION", "true")]).unwrap();
    for step in ["topics", "lookup", "icons", "pins", "rich", "description"] {
        for (error, ends) in [
            ((|| RpcError::Unauthorized) as fn() -> RpcError, true),
            (|| RpcError::Stopped, true),
            (|| RpcError::Disconnected, false),
        ] {
            let root = tempfile::tempdir().unwrap();
            let (db, a, _) = setup(root.path()).await;
            let source = Fake {
                rejected: Some((step, error)),
                ..scripted(vec![message(4), part.clone().into()])
            };
            let result = client(source, &db, 1, &cfg).run(&a).await;
            match result {
                Ok(report) => assert!(!ends && report.completed == [CHAT], "{step} {report:?}"),
                Err(CaptureError::Unauthorized) => {
                    assert!(ends && matches!(error(), RpcError::Unauthorized), "{step}")
                }
                Err(CaptureError::Archive(Error::Interrupted)) => {
                    assert!(ends && matches!(error(), RpcError::Stopped), "{step}")
                }
                Err(e) => panic!("{step}: {e}"),
            }
        }
    }
}

// A scheduled backup repeats the sweep once after a lost sender pool. That is
// one run too, so the message keeps its place until the next backup.
#[tokio::test]
async fn a_repeated_sweep_in_the_same_run_gives_up_no_message() {
    let root = tempfile::tempdir().unwrap();
    let (db, a, cfg) = setup(root.path()).await;
    let rows = || vec![message(1), broken(2), message(3)];
    let mut held = Held::new();
    let source = Fake {
        rejected: Some(("pins", || RpcError::Stopped)),
        ..scripted(rows())
    };
    let first = client(source, &db, 1, &cfg).finish(&a, &mut held).await;
    assert!(
        matches!(first, Err(CaptureError::Archive(Error::Interrupted))),
        "{first:?}"
    );
    for (end, given_up) in [(1, json!([])), (3, json!([2]))] {
        let mut c = client(scripted(rows()), &db, 1, &cfg);
        c.finish(&a, &mut held).await.unwrap().end().await;
        assert_eq!(cursor(&db, 1).await, end);
        assert_eq!(record(&db, 1).await.unwrap()["given_up_ids"], given_up);
        // The next backup.
        held.clear();
    }
}

// The second try of a chat reads the same messages again. That is one run, so
// a message that fails twice there keeps its place, and the chat counts once.
#[cfg(unix)]
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_second_try_in_the_same_run_gives_up_no_message_on_postgres() {
    let root = tempfile::tempdir().unwrap();
    let (_cluster, db) = people::postgres().await;
    let a = Archive::open(db.clone(), root.path().join("media"), OWNER, 1, "A")
        .await
        .unwrap();
    let Database::Postgres(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "CREATE SEQUENCE cuts;
        CREATE FUNCTION cut() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN
            IF nextval(''cuts'')=1 THEN PERFORM pg_terminate_backend(pg_backend_pid()); END IF;
            RETURN NEW; END';
        CREATE TRIGGER cut BEFORE INSERT ON messages FOR EACH ROW
            WHEN (NEW.id=5) EXECUTE FUNCTION cut()",
    )
    .execute(pool)
    .await
    .unwrap();
    let cfg = Config::from_map(std::iter::empty::<(&str, &str)>()).unwrap();
    let rows = vec![message(1), broken(2), message(3), message(4), message(5)];
    let mut c = client(scripted(rows), &db, a.account_id(), &cfg);
    let log = ta_say::capture();
    let report = c.run(&a).await.unwrap();
    // Two rows of the first try and two of the second.
    let said = log.take();
    let new: Vec<_> = said
        .iter()
        .filter(|l| l.contains(" new messages"))
        .collect();
    assert!(
        new.len() == 1 && new[0].ends_with("Backed up 4 new messages"),
        "{new:?}"
    );
    assert_eq!(c.source.starts.lock().unwrap().len(), 2);
    assert_eq!(
        (report.dialogs, report.completed, report.unfinished),
        (1, vec![CHAT], vec![])
    );
    assert_eq!(cursor(&db, a.account_id()).await, 1);
    let kept = record(&db, a.account_id()).await.unwrap();
    assert_eq!((&kept["frozen_id"], &kept["runs"]), (&json!(2), &json!(1)));
    assert_eq!(kept["given_up_ids"], json!([]));
    let stored: Vec<i64> = sqlx::query_scalar("SELECT id FROM messages ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(stored, [1, 3, 4, 5]);
}
