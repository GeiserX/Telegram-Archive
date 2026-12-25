// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::time::Duration;
use tokio::{sync::Notify, time};

struct Live<'a> {
    feed: Feed,
    idle: &'a Notify,
}

impl<'a> Live<'a> {
    fn new(idle: &'a Notify, envelopes: impl IntoIterator<Item = UpdateAndPeers>) -> Self {
        Self {
            feed: Feed {
                queue: envelopes.into_iter().collect(),
                acks: 0,
                fail_ack: false,
                held: None,
            },
            idle,
        }
    }
}

impl Source for Live<'_> {
    const TIMED_REACTIONS: bool = true;

    async fn batch(&mut self) -> ta_telegram::Result<&UpdateAndPeers> {
        if self.feed.queue.is_empty() {
            self.idle.notify_one();
            return pending().await;
        }
        self.feed.batch().await
    }

    fn pending_id(&self) -> u64 {
        self.feed.pending_id()
    }

    async fn ack(&mut self) -> ta_telegram::Result<()> {
        self.feed.ack().await
    }
}

async fn staged(pool: &SqlitePool) -> i64 {
    scalar(
        pool,
        "SELECT count(*) FROM metadata WHERE key LIKE 'listener:reaction:%'",
    )
    .await
}

#[tokio::test]
async fn timed_burst_waits_for_configured_tick_and_keeps_live_over_insert() {
    let cfg = config(&[("REACTION_DEBOUNCE_SECONDS", "10")]);
    let (mut listener, pool) = setup(&cfg).await;
    listener
        .apply(&mut Offline, &batch(vec![new(msg(7, 2, "same"))]))
        .await
        .unwrap();
    let mut rx = listener.subscribe();
    let mut edited = msg(7, 2, "same");
    edited.reactions = Some(aggregate(5, false));
    let mut late = msg(7, 2, "same");
    late.reactions = Some(aggregate(1, false));
    let idle = Notify::new();
    let mut live = Live::new(
        &idle,
        [
            batch(vec![react(2, false)]),
            batch(vec![edit(edited, 50)]),
            batch(vec![new(late)]),
            batch(vec![react(9, true)]),
            batch(vec![]),
        ],
    );
    let (finish, stop) = tokio::sync::oneshot::channel();
    let observe = async {
        idle.notified().await;
        assert_eq!(staged(&pool).await, 1);
        time::pause();
        time::advance(Duration::from_secs(5)).await;
        time::resume();
        assert_eq!(
            scalar(&pool, "SELECT count(*) FROM reaction_history").await,
            0
        );
        while let Ok(frame) = rx.try_recv() {
            assert_ne!(frame["type"], "reaction");
        }
        time::pause();
        time::advance(Duration::from_secs(6)).await;
        time::resume();
        let frame = rx.recv().await.unwrap();
        assert_eq!(frame["type"], "reaction");
        assert_eq!(frame["data"]["reactions"][0]["count"], 5);
        assert_eq!(scalar(&pool, "SELECT count FROM reactions").await, 5);
        finish.send(()).unwrap();
    };
    let mut client = Offline;
    let drive = listener.drive(&mut live, &mut client, async { stop.await.unwrap() });
    // Resume real time independently of the driver, even if it has already
    // started waiting for SQLite when the virtual timer fires.
    let (_, result) = time::timeout(Duration::from_secs(15), async {
        tokio::join!(biased; observe, drive)
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(live.feed.acks, 5);
    assert_eq!(listener.stats().reactions_received, 3);
    assert_eq!(listener.stats().reactions_applied, 1);
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM reaction_history").await,
        1
    );
    assert_eq!(staged(&pool).await, 0);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn shutdown_flushes_an_authoritative_empty_snapshot_before_the_next_tick() {
    let cfg = config(&[("REACTION_DEBOUNCE_SECONDS", "3600")]);
    let (mut listener, pool) = setup(&cfg).await;
    listener
        .apply(
            &mut Offline,
            &batch(vec![new(msg(7, 2, "a")), react(1, false)]),
        )
        .await
        .unwrap();
    let mut rx = listener.subscribe();
    let idle = Notify::new();
    let mut live = Live::new(
        &idle,
        [batch(vec![react(3, false)]), batch(vec![react(0, false)])],
    );
    listener
        .drive(&mut live, &mut Offline, idle.notified())
        .await
        .unwrap();
    assert_eq!(live.feed.acks, 2);
    assert_eq!(
        scalar(
            &pool,
            "SELECT previous_count FROM reaction_history WHERE count=0"
        )
        .await,
        1
    );
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM reaction_history").await,
        2
    );
    assert_eq!(staged(&pool).await, 0);
    assert_eq!(
        rx.try_recv().unwrap()["data"]["reactions"],
        serde_json::json!([])
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn failed_journal_never_checkpoints_or_publishes_the_rejected_snapshot() {
    let cfg = config(&[("REACTION_DEBOUNCE_SECONDS", "3600")]);
    let (mut listener, pool) = setup(&cfg).await;
    listener
        .apply(&mut Offline, &batch(vec![new(msg(7, 2, "a"))]))
        .await
        .unwrap();
    let mut rx = listener.subscribe();
    sqlx::query("CREATE TRIGGER reject_journal BEFORE UPDATE ON metadata WHEN NEW.key LIKE 'listener:reaction:%' BEGIN SELECT RAISE(ABORT,'retry'); END")
        .execute(&pool).await.unwrap();
    let idle = Notify::new();
    let mut live = Live::new(
        &idle,
        [batch(vec![react(4, false)]), batch(vec![react(7, false)])],
    );
    assert!(
        listener
            .drive(&mut live, &mut Offline, idle.notified())
            .await
            .is_err()
    );
    assert_eq!(live.feed.acks, 1);
    assert_eq!(staged(&pool).await, 0);
    assert_eq!(scalar(&pool, "SELECT count FROM reactions").await, 4);
    assert_eq!(rx.try_recv().unwrap()["data"]["reactions"][0]["count"], 4);
    assert!(rx.try_recv().is_err());
    sqlx::query("DROP TRIGGER reject_journal")
        .execute(&pool)
        .await
        .unwrap();
    listener
        .drive(&mut live, &mut Offline, idle.notified())
        .await
        .unwrap();
    assert_eq!(live.feed.acks, 2);
    assert_eq!(scalar(&pool, "SELECT count FROM reactions").await, 7);
}

#[tokio::test]
async fn failed_drain_preserves_only_failed_keys_for_restart() {
    let cfg = config(&[("REACTION_DEBOUNCE_SECONDS", "3600")]);
    let (mut listener, pool) = setup(&cfg).await;
    let mut second = msg(7, 3, "b");
    second.reactions = Some(aggregate(8, false));
    let idle = Notify::new();
    let mut live = Live::new(
        &idle,
        [
            batch(vec![new(msg(7, 2, "a")), react(3, false)]),
            batch(vec![new(second)]),
        ],
    );
    sqlx::query("CREATE TRIGGER reject_first BEFORE INSERT ON reaction_history WHEN NEW.message_id=2 BEGIN SELECT RAISE(ABORT,'retry'); END")
        .execute(&pool).await.unwrap();
    assert!(
        listener
            .drive(&mut live, &mut Offline, idle.notified())
            .await
            .is_err()
    );
    assert_eq!(listener.stats().errors, 1);
    assert_eq!(live.feed.acks, 2);
    assert_eq!(staged(&pool).await, 1);
    assert_eq!(scalar(&pool, "SELECT count FROM reactions").await, 8);
    assert_eq!(meta(&pool, "listener_active_since").await, "");
    drop(listener);
    sqlx::query("DROP TRIGGER reject_first")
        .execute(&pool)
        .await
        .unwrap();
    let mut reopened = Listener::open(
        Database::Sqlite(pool.clone()),
        cfg.for_account(1).unwrap(),
        100,
    )
    .await
    .unwrap();
    reopened
        .drive(&mut live, &mut Offline, std::future::ready(()))
        .await
        .unwrap();
    assert_eq!(staged(&pool).await, 0);
    assert_eq!(
        scalar(&pool, "SELECT count FROM reactions WHERE message_id=2").await,
        3
    );
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM reaction_history").await,
        2
    );
}

#[tokio::test]
async fn cancellation_after_ack_leaves_account_scoped_work_and_respects_newer_history() {
    let cfg = config(&[("REACTION_DEBOUNCE_SECONDS", "3600")]);
    let (mut listener, pool) = setup(&cfg).await;
    let idle = Notify::new();
    let mut live = Live::new(&idle, [batch(vec![new(msg(7, 2, "a")), react(3, false)])]);
    let mut client = Offline;
    tokio::select! {
        result = listener.drive(&mut live, &mut client, pending()) => panic!("{result:?}"),
        _ = idle.notified() => {}
    }
    assert_eq!(live.feed.acks, 1);
    assert_eq!(staged(&pool).await, 1);
    assert_eq!(scalar(&pool, "SELECT count(*) FROM reactions").await, 0);
    let mut other = Listener::open(
        Database::Sqlite(pool.clone()),
        cfg.for_account(1).unwrap(),
        200,
    )
    .await
    .unwrap();
    other
        .drive(&mut live, &mut Offline, std::future::ready(()))
        .await
        .unwrap();
    assert_eq!(staged(&pool).await, 1);
    listener
        .apply(&mut Offline, &batch(vec![react(6, false)]))
        .await
        .unwrap();
    let mut rx = listener.subscribe();
    listener
        .drive(&mut live, &mut Offline, std::future::ready(()))
        .await
        .unwrap();
    assert_eq!(staged(&pool).await, 0);
    assert_eq!(scalar(&pool, "SELECT count FROM reactions").await, 6);
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM reaction_history").await,
        1
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn failed_checkpoint_drains_and_replay_does_not_duplicate_history_or_frames() {
    let cfg = config(&[("REACTION_DEBOUNCE_SECONDS", "3600")]);
    let (mut listener, pool) = setup(&cfg).await;
    listener
        .apply(&mut Offline, &batch(vec![new(msg(7, 2, "a"))]))
        .await
        .unwrap();
    let mut rx = listener.subscribe();
    let idle = Notify::new();
    let mut live = Live::new(&idle, [batch(vec![react(4, false)])]);
    live.feed.fail_ack = true;
    assert!(matches!(
        listener
            .drive(&mut live, &mut Offline, idle.notified())
            .await,
        Err(ta_listener::Error::Telegram(ta_telegram::Error::Store))
    ));
    assert_eq!(live.feed.acks, 0);
    assert_eq!(staged(&pool).await, 0);
    assert_eq!(scalar(&pool, "SELECT count FROM reactions").await, 4);
    assert_eq!(rx.try_recv().unwrap()["type"], "reaction");
    live.feed.fail_ack = false;
    listener
        .drive(&mut live, &mut Offline, idle.notified())
        .await
        .unwrap();
    assert_eq!(live.feed.acks, 1);
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM reaction_history").await,
        1
    );
    assert_eq!(staged(&pool).await, 0);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn failed_checkpoint_error_survives_a_failed_final_drain() {
    let cfg = config(&[("REACTION_DEBOUNCE_SECONDS", "3600")]);
    let (mut listener, pool) = setup(&cfg).await;
    listener
        .apply(&mut Offline, &batch(vec![new(msg(7, 2, "same"))]))
        .await
        .unwrap();
    let idle = Notify::new();
    let mut live = Live::new(&idle, [batch(vec![react(4, false)])]);
    live.feed.fail_ack = true;
    sqlx::query("CREATE TRIGGER fail_history BEFORE INSERT ON reaction_history BEGIN SELECT RAISE(ABORT,'drain'); END")
        .execute(&pool)
        .await
        .unwrap();
    let error = listener
        .drive(&mut live, &mut Offline, pending())
        .await
        .unwrap_err();
    assert!(
        matches!(error, ta_listener::Error::Telegram(_)),
        "{error:?}"
    );
    assert_eq!(staged(&pool).await, 1);
}

// A trigger on the drain's own history row runs inside its commit, after the
// listener compared the counts and before it reads them back.
async fn drain_once(pool: &SqlitePool, trigger: &'static str) -> (bool, Vec<Value>) {
    let cfg = config(&[("REACTION_DEBOUNCE_SECONDS", "3600")]);
    let mut listener = Listener::open(
        Database::Sqlite(pool.clone()),
        cfg.for_account(1).unwrap(),
        100,
    )
    .await
    .unwrap();
    listener
        .apply(&mut Offline, &batch(vec![new(msg(7, 2, "same"))]))
        .await
        .unwrap();
    let mut rx = listener.subscribe();
    let idle = Notify::new();
    let mut live = Live::new(&idle, [batch(vec![react(4, false)])]);
    let (finish, stop) = tokio::sync::oneshot::channel();
    let observe = async {
        idle.notified().await;
        assert_eq!(staged(pool).await, 1);
        sqlx::query(trigger).execute(pool).await.unwrap();
        finish.send(()).unwrap();
    };
    let mut client = Offline;
    let drive = listener.drive(&mut live, &mut client, async { stop.await.unwrap() });
    let (_, result) = tokio::join!(observe, drive);
    let mut frames = vec![];
    while let Ok(frame) = rx.try_recv() {
        if frame["type"] == "reaction" {
            frames.push(frame);
        }
    }
    (result.is_ok(), frames)
}

#[tokio::test]
async fn drained_snapshot_of_a_message_deleted_during_the_write_sends_no_frame() {
    let cfg = config(&[]);
    let (_, pool) = setup(&cfg).await;
    let (ok, frames) = drain_once(
        &pool,
        "CREATE TRIGGER vanish AFTER INSERT ON reaction_history WHEN NEW.source='listener' BEGIN
            DELETE FROM reactions WHERE message_id=NEW.message_id;
            DELETE FROM messages WHERE id=NEW.message_id; END",
    )
    .await;
    assert!(ok);
    assert_eq!(scalar(&pool, "SELECT count(*) FROM messages").await, 0);
    assert_eq!(frames, Vec::<Value>::new());
}

#[tokio::test]
async fn committed_snapshot_is_published_even_if_its_readback_fails() {
    let cfg = config(&[]);
    let (_, pool) = setup(&cfg).await;
    let (ok, frames) = drain_once(
        &pool,
        "CREATE TRIGGER unreadable AFTER INSERT ON reaction_history WHEN NEW.source='listener' BEGIN
            INSERT INTO reactions(account_id,chat_id,message_id,emoji,count,created_at)
            VALUES(NEW.account_id,NEW.chat_id,NEW.message_id,'unreadable','x',NEW.observed_at); END",
    )
    .await;
    assert!(ok);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["data"]["reactions"][0]["count"], 4);
    assert_eq!(staged(&pool).await, 0);
}

fn react_to(id: i32, n: i32) -> e::Update {
    t::UpdateMessageReactions {
        peer: t::PeerUser { user_id: 7 }.into(),
        msg_id: id,
        top_msg_id: None,
        saved_peer_id: None,
        reactions: aggregate(n, false),
    }
    .into()
}

#[tokio::test]
async fn hard_delete_removes_the_journaled_reaction_snapshot() {
    let cfg = config(&[
        ("REACTION_DEBOUNCE_SECONDS", "3600"),
        ("LISTEN_DELETIONS", "true"),
        ("DELETION_MODE", "hard"),
    ]);
    let (mut listener, pool) = setup(&cfg).await;
    listener
        .apply(
            &mut Offline,
            &batch(vec![new(msg(7, 2, "two")), new(msg(7, 3, "three"))]),
        )
        .await
        .unwrap();
    let idle = Notify::new();
    let mut live = Live::new(
        &idle,
        [
            batch(vec![react_to(2, 4)]),
            batch(vec![delete(&[2])]),
            // Staging at the end of this envelope must not bring it back.
            batch(vec![react_to(3, 1), delete(&[3])]),
        ],
    );
    let (finish, stop) = tokio::sync::oneshot::channel();
    let observe = async {
        idle.notified().await;
        assert_eq!(scalar(&pool, "SELECT count(*) FROM messages").await, 0);
        assert_eq!(staged(&pool).await, 0);
        finish.send(()).unwrap();
    };
    let mut client = Offline;
    let drive = listener.drive(&mut live, &mut client, async { stop.await.unwrap() });
    let (_, result) = tokio::join!(observe, drive);
    result.unwrap();
    assert_eq!(live.feed.acks, 3);
}

#[tokio::test]
async fn stored_exclusions_stop_reactions_even_when_journaled_before_restart() {
    let base = config(&[]);
    let (mut listener, pool) = setup(&base).await;
    listener
        .apply(&mut Offline, &batch(vec![new(msg(7, 2, "original"))]))
        .await
        .unwrap();
    drop(listener);
    sqlx::query("INSERT INTO metadata(key,value) VALUES('listener:reaction:1:7:2','[123000000,[[\"fixture\",3]]]')").execute(&pool).await.unwrap();
    let cfg = config(&[("PRIVATE_EXCLUDE_CHAT_IDS", "-7")]);
    let mut listener = Listener::open(
        Database::Sqlite(pool.clone()),
        cfg.for_account(1).unwrap(),
        100,
    )
    .await
    .unwrap();
    let mut rx = listener.subscribe();
    let idle = Notify::new();
    let mut live = Live::new(&idle, [batch(vec![react(4, false)])]);
    listener
        .drive(&mut live, &mut Offline, idle.notified())
        .await
        .unwrap();
    assert_eq!(live.feed.acks, 1);
    assert_eq!(staged(&pool).await, 0);
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM reaction_history").await,
        0
    );
    assert!(rx.try_recv().is_err());
}

/// Every tick tries a failed snapshot again. 9.x logs its error once, because
/// it drops the snapshot (listener.py:2417).
#[tokio::test]
async fn a_snapshot_that_keeps_failing_is_one_line() {
    let cfg = config(&[("REACTION_DEBOUNCE_SECONDS", "10")]);
    let (mut listener, pool) = setup(&cfg).await;
    sqlx::query("CREATE TRIGGER reject BEFORE INSERT ON reaction_history BEGIN SELECT RAISE(ABORT,'secret'); END")
        .execute(&pool)
        .await
        .unwrap();
    let idle = Notify::new();
    let mut live = Live::new(&idle, [batch(vec![new(msg(7, 2, "a")), react(3, false)])]);
    let log = ta_say::capture();
    let mut lines = Vec::new();
    let stop = async {
        idle.notified().await;
        time::pause();
        time::advance(Duration::from_secs(11)).await;
        time::resume();
        // Without the line the test fails, and does not wait forever.
        let limit = std::time::Instant::now() + Duration::from_secs(60);
        while lines.is_empty() && std::time::Instant::now() < limit {
            tokio::task::yield_now().await;
            lines.extend(super::log::problems(&log));
        }
    };
    let result = listener.drive(&mut live, &mut Offline, stop).await;
    assert!(result.is_err());
    lines.extend(super::log::problems(&log));
    // The tick, then the end of the listener.
    assert_eq!(listener.stats().errors, 2);
    // listener.py:2723, the last line of a listener that met errors.
    let count = "WARNING - telegram_archive.listener -    ⚠️ Errors: 2";
    assert_eq!(lines.pop().unwrap(), count);
    assert_eq!(lines.len(), 1, "{lines:?}");
    let start = "ERROR - telegram_archive.listener - Error reconciling reactions: ";
    assert!(lines[0].starts_with(start), "{lines:?}");
    assert!(!lines[0].contains("secret"), "{lines:?}");
}

/// The lock lasts longer than one wait. A reaction change and a poll update
/// have no sequence number, so a new connection would not bring them back.
#[tokio::test]
async fn a_long_lock_loses_no_reaction_and_no_poll_update() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:///{}/archive.db", dir.path().display());
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(other) = db else {
        panic!()
    };
    let options = other.connect_options().as_ref().clone();
    let pool = SqlitePool::connect_with(options.busy_timeout(Duration::from_millis(100)))
        .await
        .unwrap();
    let cfg = config(&[]);
    let mut listener = Listener::open(Database::Sqlite(pool), cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap();
    let stored = batch(vec![new(poll_message())]);
    listener.apply(&mut Offline, &stored).await.unwrap();
    let poll = e::Update::MessagePoll(t::UpdateMessagePoll {
        peer: None,
        msg_id: None,
        top_msg_id: None,
        poll_id: 101,
        poll: None,
        results: tally(3),
    });
    let idle = Notify::new();
    let updates = [batch(vec![react(3, false)]), batch(vec![poll])];
    let mut live = Live::new(&idle, updates);
    let mut client = Offline;
    let held = other.begin_with("BEGIN IMMEDIATE").await.unwrap();
    // One connection stores both updates, in order.
    let (driven, ()) = tokio::join!(
        listener.drive(&mut live, &mut client, idle.notified()),
        async {
            time::sleep(Duration::from_millis(1200)).await;
            assert_eq!(scalar(&other, "SELECT count(*) FROM reactions").await, 0);
            held.rollback().await.unwrap();
        }
    );
    driven.unwrap();
    assert_eq!(live.feed.acks, 2);
    assert_eq!(scalar(&other, "SELECT count FROM reactions").await, 3);
    let polls = "SELECT count(*) FROM message_snapshots";
    assert_eq!(scalar(&other, polls).await, 1);
}
