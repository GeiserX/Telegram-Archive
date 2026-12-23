// SPDX-License-Identifier: GPL-3.0-or-later
//! A write that the archive refuses for a moment. The receiver stays open, so
//! what Telegram sends meanwhile waits in it. A reaction comes only once.
use super::delivery::{bodies, endpoints, viewer};
use super::files::{Open, Slow, preview, rich};
use super::*;
use std::{
    io::{Read, Seek, SeekFrom},
    time::{Duration, Instant},
};
use tokio::sync::{Notify, mpsc, watch};

/// An open connection. It makes `TRIES` new tries, each after `MS`.
struct Wire<const TRIES: usize, const MS: u64> {
    rx: mpsc::UnboundedReceiver<UpdateAndPeers>,
    held: Option<(u64, UpdateAndPeers)>,
    /// The driver took an envelope and applies it next.
    taken: std::sync::Arc<Notify>,
    acks: usize,
}

impl<const TRIES: usize, const MS: u64> Wire<TRIES, MS> {
    fn new(updates: Vec<e::Update>) -> (mpsc::UnboundedSender<UpdateAndPeers>, Self) {
        let (tx, rx) = mpsc::unbounded_channel();
        tx.send(batch(updates)).unwrap();
        let taken = Default::default();
        let (held, acks) = (None, 0);
        (
            tx,
            Self {
                rx,
                held,
                taken,
                acks,
            },
        )
    }

    /// Ends in the first pause: the driver asks for a stop only there, once it
    /// has an envelope.
    fn pause(&self) -> impl Future<Output = ()> + use<TRIES, MS> {
        let taken = self.taken.clone();
        async move { taken.notified().await }
    }
}

impl<const TRIES: usize, const MS: u64> Source for Wire<TRIES, MS> {
    const TIMED_REACTIONS: bool = true;
    const PAUSES: &'static [f64] = &[MS as f64 / 1000.; TRIES];

    async fn batch(&mut self) -> ta_telegram::Result<&UpdateAndPeers> {
        if self.held.is_some() {
            self.taken.notify_one();
        } else {
            let next = self.rx.recv().await;
            let next = next.ok_or(ta_telegram::Error::Stopped)?;
            self.held = Some((ta_telegram::envelope_id(), next));
        }
        Ok(&self.held.as_ref().unwrap().1)
    }
    fn pending_id(&self) -> u64 {
        self.held.as_ref().map_or(0, |held| held.0)
    }
    async fn ack(&mut self) -> ta_telegram::Result<()> {
        self.acks += 1;
        self.held = None;
        Ok(())
    }
}

/// The archive refuses this column of message `id` until `allow`. The result
/// counts the writes that failed: SQLite reports each one as it rolls back.
async fn refuse(pool: &SqlitePool, column: &str, id: i64) -> watch::Receiver<usize> {
    let sql = format!(
        "CREATE TRIGGER refuse BEFORE UPDATE OF {column} ON messages WHEN NEW.id={id}
         BEGIN SELECT RAISE(ABORT,'retry'); END"
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .unwrap();
    let (tx, failed) = watch::channel(0);
    let mut connection = pool.acquire().await.unwrap();
    let mut handle = connection.lock_handle().await.unwrap();
    handle.set_rollback_hook(move || tx.send_modify(|n| *n += 1));
    failed
}

/// The first try and a new one failed.
async fn fails_again(failed: &mut watch::Receiver<usize>) {
    failed.wait_for(|n| *n >= 2).await.unwrap();
}

async fn allow(pool: &SqlitePool) {
    sqlx::raw_sql("DROP TRIGGER refuse")
        .execute(pool)
        .await
        .unwrap();
}

/// Runs `step` in the first pause. The listener ends with the connection.
async fn through<const TRIES: usize, const MS: u64>(
    l: &mut Listener<'_>,
    wire: &mut Wire<TRIES, MS>,
    step: impl Future<Output = ()>,
) {
    let (paused, pause) = (Notify::new(), wire.pause());
    let stop = async {
        pause.await;
        paused.notify_one();
        pending().await
    };
    let step = async {
        paused.notified().await;
        step.await;
    };
    let mut client = Offline;
    let both = async { tokio::join!(l.drive(wire, &mut client, stop), step) };
    let both = tokio::time::timeout(Duration::from_secs(120), both).await;
    let end = both.expect("a failed write is tried again").0;
    assert_eq!(end.unwrap_err().to_string(), closed());
}

fn closed() -> String {
    ta_listener::Error::from(ta_telegram::Error::Stopped).to_string()
}

#[tokio::test]
async fn a_failed_write_loses_no_reaction_and_sends_nothing_twice() {
    let server = endpoints(200).await;
    let cfg = config(&[
        ("EVENT_WEBHOOK_ENABLED", "true"),
        ("EVENT_WEBHOOK_METHOD", "PUT"),
        ("EVENT_WEBHOOK_URL", &format!("{}/events", server.uri())),
        ("EVENT_WEBHOOK_EVENTS", "message_new,message_edited"),
    ]);
    let (mut first, p) = setup(&cfg).await;
    let old = batch(vec![new(msg(7, 2, "old"))]);
    first.apply(&mut Offline, &old).await.unwrap();
    let db = Database::Sqlite(p.clone());
    let mut l = Listener::open(db, cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap()
        .with_delivery(viewer(&server))
        .unwrap();
    let mut failed = refuse(&p, "text", 2).await;
    let (tx, mut wire) = Wire::<2000, 50>::new(vec![
        new(msg(7, 3, "before")),
        edit(msg(7, 2, "second"), 52),
        new(msg(7, 4, "after")),
    ]);
    through(&mut l, &mut wire, async {
        tx.send(batch(vec![react(5, false)])).unwrap();
        fails_again(&mut failed).await;
        assert_eq!(scalar(&p, "SELECT count(*) FROM messages").await, 2);
        allow(&p).await;
        drop(tx);
    })
    .await;
    assert_eq!(wire.acks, 2);
    assert_eq!(scalar(&p, "SELECT count FROM reactions").await, 5);
    let edited = "SELECT count(*) FROM messages WHERE text='second'";
    assert_eq!(scalar(&p, edited).await, 1);
    let types = |frames: Vec<Value>, field| -> Vec<String> {
        let name = |frame: &Value| frame[field].as_str().unwrap().to_owned();
        frames.iter().map(name).collect()
    };
    assert_eq!(
        types(bodies(&server, "/internal/push").await, "type"),
        ["new_message", "edit", "new_message", "reaction"]
    );
    let mut events = types(bodies(&server, "/events").await, "event");
    events.sort();
    assert_eq!(events, ["message_edited", "message_new", "message_new"]);
    let stats = l.stats();
    assert_eq!(
        (
            stats.new_messages_received,
            stats.new_messages_saved,
            stats.edits_received
        ),
        (2, 2, 1)
    );
    assert_eq!((stats.edits_applied, stats.errors), (1, 1));
}

#[tokio::test]
async fn a_stop_ends_the_pause_and_keeps_the_update() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let old = batch(vec![new(msg(7, 2, "old"))]);
    l.apply(&mut Offline, &old).await.unwrap();
    let mut failed = refuse(&p, "text", 2).await;
    let (_tx, mut wire) = Wire::<1, 600_000>::new(vec![edit(msg(7, 2, "second"), 52)]);
    let pause = wire.pause();
    // Only the pause polls this, so the sleep starts and ends inside it.
    let stop = async {
        pause.await;
        failed.wait_for(|n| *n == 1).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let mut client = Offline;
    let end = l.drive(&mut wire, &mut client, stop);
    let end = tokio::time::timeout(Duration::from_secs(60), end).await;
    end.expect("the stop ends the pause").unwrap();
    assert_eq!((wire.acks, *failed.borrow()), (0, 1));
}

/// Another program holds the SQLite file when the stop comes. The write gives up
/// after its first wait, the pause ends, and the next start gets the update.
#[tokio::test]
async fn a_stop_while_the_archive_is_locked_keeps_the_update_for_the_next_start() {
    const CHILD: &str = "TA_TEST_RETRY_LOCKED";
    if std::env::var_os(CHILD).is_some() {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite:///{}", dir.path().join("archive.db").display());
        let db = Database::connect(&format!("{url}?mode=rwc")).await.unwrap();
        db.migrate().await.unwrap();
        let cfg = config(&[]);
        let open = || Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100);
        let mut l = open().await.unwrap();
        let other = SqlitePool::connect(&url).await.unwrap();
        let lock = other.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let (tx, mut wire) = Wire::<1, 600_000>::new(vec![new(msg(7, 2, "late"))]);
        let (pause, asked) = (wire.pause(), Notify::new());
        // As the scheduler does on a signal, here during the first try.
        let signal = async {
            pause.await;
            ta_db::STOPPING.store(true, std::sync::atomic::Ordering::Relaxed);
            asked.notify_one();
        };
        let mut client = Offline;
        let end = l.drive(&mut wire, &mut client, asked.notified());
        let both = async { tokio::join!(end, signal) };
        let both = tokio::time::timeout(Duration::from_secs(60), both).await;
        both.expect("the stop ends the pause").0.unwrap();
        assert_eq!(wire.acks, 0);
        lock.rollback().await.unwrap();
        // The next start.
        ta_db::STOPPING.store(false, std::sync::atomic::Ordering::Relaxed);
        let mut l = open().await.unwrap();
        drop(tx);
        let end = l.drive(&mut wire, &mut client, pending()).await;
        assert_eq!(end.unwrap_err().to_string(), closed());
        assert_eq!(wire.acks, 1);
        let stored = "SELECT count(*) FROM messages WHERE text='late'";
        assert_eq!(scalar(&other, stored).await, 1);
        return;
    }
    let name = "retry::a_stop_while_the_archive_is_locked_keeps_the_update_for_the_next_start";
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, "1")
        .env("DATABASE_TIMEOUT", "1")
        .output()
        .unwrap();
    let log = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{log}");
    assert_eq!(
        log.matches("Error storing a live update").count(),
        1,
        "{log}"
    );
    assert!(!log.contains("Database error on a write"), "{log}");
}

#[tokio::test]
async fn an_error_that_stays_ends_the_listener_after_the_last_try() {
    const CHILD: &str = "TA_TEST_RETRY_LOG";
    if std::env::var(CHILD).is_ok() {
        let cfg = config(&[]);
        let (mut l, p) = setup(&cfg).await;
        let old = batch(vec![new(msg(7, 2, "old"))]);
        l.apply(&mut Offline, &old).await.unwrap();
        refuse(&p, "text", 2).await;
        let (_tx, mut wire) = Wire::<3, 400>::new(vec![edit(msg(7, 2, "second"), 52)]);
        let start = Instant::now();
        let mut client = Offline;
        let end = l.drive(&mut wire, &mut client, pending());
        let end = tokio::time::timeout(Duration::from_secs(60), end).await;
        let end = end.expect("the listener ends after the last try");
        assert!(matches!(end, Err(ta_listener::Error::Database)), "{end:?}");
        assert!(start.elapsed() >= Duration::from_millis(1200));
        assert_eq!((wire.acks, l.stats().errors), (0, 1));
        return;
    }
    let name = "retry::an_error_that_stays_ends_the_listener_after_the_last_try";
    let mut log = tempfile::tempfile().unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, "1")
        .stdout(std::process::Stdio::null())
        .stderr(log.try_clone().unwrap())
        .spawn()
        .unwrap();
    // Longer than the limit inside the child, whose message says more.
    let limit = Instant::now() + Duration::from_secs(90);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break Some(status);
        }
        if Instant::now() > limit {
            child.kill().unwrap();
            child.wait().unwrap();
            break None;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let mut text = String::new();
    log.seek(SeekFrom::Start(0)).unwrap();
    log.read_to_string(&mut text).unwrap();
    let log = text;
    assert!(
        status.is_some_and(|status| status.success()),
        "{status:?} {log}"
    );
    assert_eq!(
        log.matches("Error storing a live update").count(),
        1,
        "{log}"
    );
}

// A deletion of several messages is one update, so a new try meets the ones
// that are gone already. The limit of two holds for both and no third.
#[tokio::test]
async fn a_half_done_deletion_is_not_charged_twice() {
    let cfg = config(&[
        ("LISTEN_DELETIONS", "true"),
        ("MASS_OPERATION_THRESHOLD", "2"),
    ]);
    let (mut l, p) = setup(&cfg).await;
    let rows = (2..=4).map(|id| new(msg(7, id, "row"))).collect();
    l.apply(&mut Offline, &batch(rows)).await.unwrap();
    let mut failed = refuse(&p, "is_deleted", 3).await;
    const GONE: &str = "SELECT count(*) FROM messages WHERE is_deleted=1";
    let (tx, mut wire) = Wire::<2000, 50>::new(vec![delete(&[2, 3])]);
    through(&mut l, &mut wire, async {
        fails_again(&mut failed).await;
        assert_eq!(scalar(&p, GONE).await, 1);
        allow(&p).await;
        drop(tx);
    })
    .await;
    assert_eq!(scalar(&p, GONE).await, 2);
    assert_eq!(l.stats().deletions_applied, 2);
    assert_eq!(l.stats().operations_discarded, 0);
    let more = batch(vec![delete(&[4])]);
    l.apply(&mut Offline, &more).await.unwrap();
    assert_eq!(scalar(&p, GONE).await, 2);
    assert_eq!(l.stats().operations_discarded, 1);
}

// The first try outlives the limiter's window. The message that is gone already
// must not take a second place in the next one: its limit of one is for the other.
#[tokio::test]
async fn a_half_done_deletion_goes_on_after_the_window() {
    let cfg = config(&[
        ("LISTEN_DELETIONS", "true"),
        // The archive still finds the chat of a message that is only marked.
        ("DELETION_MODE", "soft"),
        ("MASS_OPERATION_THRESHOLD", "1"),
        ("MASS_OPERATION_WINDOW_SECONDS", "1"),
    ]);
    let (mut l, p) = setup(&cfg).await;
    let rows = (2..=3).map(|id| new(msg(7, id, "row"))).collect();
    l.apply(&mut Offline, &batch(rows)).await.unwrap();
    let mut frames = l.subscribe();
    sqlx::raw_sql(
        "CREATE TRIGGER refuse BEFORE UPDATE ON metadata WHEN NEW.value LIKE '%[3,%'
         BEGIN SELECT RAISE(ABORT,'retry'); END",
    )
    .execute(&p)
    .await
    .unwrap();
    let (tx, mut wire) = Wire::<2000, 50>::new(vec![delete(&[9]), delete(&[2, 3])]);
    through(&mut l, &mut wire, async {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        allow(&p).await;
        drop(tx);
    })
    .await;
    let gone = "SELECT count(*) FROM messages WHERE is_deleted=1";
    assert_eq!(scalar(&p, gone).await, 2);
    let stats = l.stats();
    assert_eq!((stats.deletions_received, stats.deletions_applied), (3, 2));
    assert_eq!(stats.operations_discarded, 0);
    // Nothing is told twice.
    let ids = std::iter::from_fn(|| frames.try_recv().ok());
    let ids: Vec<_> = ids.map(|f| f["data"]["message_id"].clone()).collect();
    assert_eq!(ids, [2, 3]);
}

// The limiter blocks messages 3 and 4, and then the archive refuses the write for
// message 5 in another chat. No new try counts the two again.
#[tokio::test]
async fn a_new_try_counts_no_blocked_deletion_twice() {
    let cfg = config(&[
        ("LISTEN_DELETIONS", "true"),
        ("MASS_OPERATION_THRESHOLD", "1"),
    ]);
    let (mut l, p) = setup(&cfg).await;
    let mut rows: Vec<_> = (2..=4).map(|id| new(msg(7, id, "row"))).collect();
    rows.push(new(msg(8, 5, "row")));
    l.apply(&mut Offline, &batch(rows)).await.unwrap();
    sqlx::raw_sql(
        "CREATE TRIGGER refuse BEFORE INSERT ON metadata WHEN NEW.key LIKE 'listener:deletion:%:8'
         BEGIN SELECT RAISE(ABORT,'retry'); END",
    )
    .execute(&p)
    .await
    .unwrap();
    let (tx, mut wire) = Wire::<2000, 50>::new(vec![delete(&[2, 3, 4, 5])]);
    through(&mut l, &mut wire, async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        allow(&p).await;
        drop(tx);
    })
    .await;
    const GONE: &str = "SELECT count(*) FROM messages WHERE is_deleted=1";
    assert_eq!(scalar(&p, GONE).await, 2);
    let stats = l.stats();
    assert_eq!(
        (stats.deletions_applied, stats.operations_discarded),
        (2, 2)
    );
}

// The edit is stored, and then the archive fails once more before the edit is
// told. A new try finds nothing to change, so the edit goes out at once.
#[tokio::test]
async fn an_edit_is_told_when_the_archive_fails_right_after_it() {
    let link = |url| {
        let mut m = preview(2, None, None, url);
        m.message = "second".into();
        m
    };
    let file = |id| {
        let mut m = doc(id);
        m.message = "old".into();
        m
    };
    let mut other = file(777);
    other.message = "second".into();
    let mut before = link("https://example.org/a");
    before.message = "old".into();
    let cases = [
        // The new file's row cannot be read.
        (
            file(12345),
            other,
            "CREATE TRIGGER refuse AFTER UPDATE OF telegram_file_id ON media WHEN NEW.telegram_file_id='777'
             BEGIN UPDATE media SET width='none' WHERE id=NEW.id; END",
            "UPDATE media SET width=NULL",
        ),
        // The new state of the link preview cannot be stored.
        (
            before,
            link("https://example.org/b"),
            "CREATE TRIGGER refuse BEFORE INSERT ON message_snapshots
             BEGIN SELECT RAISE(ABORT,'retry'); END",
            "SELECT 1",
        ),
    ];
    for (n, (old, edited, refuse, repair)) in cases.into_iter().enumerate() {
        let temp = tempfile::tempdir().unwrap();
        let server = endpoints(200).await;
        let cfg = config(&[
            ("BACKUP_PATH", temp.path().to_str().unwrap()),
            ("LISTEN_DELETIONS", "true"),
            ("EVENT_WEBHOOK_ENABLED", "true"),
            ("EVENT_WEBHOOK_METHOD", "PUT"),
            ("EVENT_WEBHOOK_URL", &format!("{}/events", server.uri())),
            ("EVENT_WEBHOOK_EVENTS", "message_edited,message_deleted"),
        ]);
        let (l, p) = setup(&cfg).await;
        let mut l = l.with_delivery(viewer(&server)).unwrap();
        // Somebody runs the queue, so the file is not fetched in turn.
        let _downloads = l.file_downloads().unwrap();
        l.apply(&mut Offline, &batch(vec![new(old)])).await.unwrap();
        sqlx::raw_sql(refuse).execute(&p).await.unwrap();
        let mut frames = l.subscribe();
        let (tx, mut wire) = Wire::<2000, 50>::new(vec![edit(edited, 60)]);
        through(&mut l, &mut wire, async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            allow(&p).await;
            sqlx::raw_sql(repair).execute(&p).await.unwrap();
            tx.send(batch(vec![delete(&[2])])).unwrap();
            drop(tx);
        })
        .await;
        let told = std::iter::from_fn(|| frames.try_recv().ok());
        let told: Vec<_> = told.map(|f| f["type"].clone()).collect();
        assert_eq!(told, ["edit", "delete"], "{n}");
        let mut events = bodies(&server, "/events").await;
        events.sort_by_key(|e| e["event"] != "message_edited");
        let kinds: Vec<_> = events.iter().map(|e| e["event"].clone()).collect();
        assert_eq!(kinds, ["message_edited", "message_deleted"], "{n}");
        assert_eq!(events[0]["old_text"], "old", "{n}");
        assert_eq!(events[0]["new_text"], "second", "{n}");
        if n == 1 {
            // The new try stored it.
            assert_eq!(
                scalar(
                    &p,
                    "SELECT count(*) FROM message_snapshots WHERE payload LIKE '%/b%'"
                )
                .await,
                1
            );
        }
    }
}

#[tokio::test]
async fn a_late_text_is_tried_again_and_shown_once() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let old = batch(vec![new(msg(7, 2, "old"))]);
    l.apply(&mut Offline, &old).await.unwrap();
    let mut frames = l.subscribe();
    let mut files = Slow::new(0);
    files.texts = vec![rich(2, "The north lot", false, Some(60))];
    let downloads = l.file_downloads().unwrap();
    let (tx, mut wire) = Wire::<2000, 50>::new(vec![edit(rich(2, "The north", true, None), 60)]);
    let checks = async {
        files.starts(1).await;
        let mut failed = refuse(&p, "text", 2).await;
        files.permits.add_permits(1);
        fails_again(&mut failed).await;
        // It waits behind the text, so its event ends the list.
        tx.send(batch(vec![new(msg(7, 3, "later"))])).unwrap();
        allow(&p).await;
        let mut types = vec![];
        while types.last().is_none_or(|last| last != "new_message") {
            let frame = frames.recv().await.unwrap();
            types.push(frame["type"].as_str().unwrap().to_owned());
        }
        types
    };
    let mut client = Offline;
    let types = tokio::select! {
        end = l.drive(&mut wire, &mut client, pending()) => panic!("the listener ended: {end:?}"),
        () = downloads.run(&files) => unreachable!(),
        done = tokio::time::timeout(Duration::from_secs(120), checks) => done.unwrap(),
    };
    // The edit with the cut text, then the whole text.
    assert_eq!(types, ["edit", "edit", "new_message"]);
}

/// The webhook of a cut text waits until the archive has the whole one.
/// A chat excluded since then gets nothing new, so its event has the cut text.
#[tokio::test]
async fn a_late_text_reaches_the_webhook_after_a_failed_write() {
    for (exclude, text) in [("", "The north lot"), ("-7", "The north")] {
        let server = endpoints(200).await;
        let cfg = config(&[
            ("EVENT_WEBHOOK_ENABLED", "true"),
            ("EVENT_WEBHOOK_METHOD", "PUT"),
            ("EVENT_WEBHOOK_URL", &format!("{}/events", server.uri())),
            ("EVENT_WEBHOOK_EVENTS", "message_new"),
            // It means chat 7 once the archive has that chat and reads it again.
            ("GLOBAL_EXCLUDE_CHAT_IDS", exclude),
        ]);
        let (l, p) = setup(&cfg).await;
        // With a name for the sender, the event waits for the text alone.
        sqlx::query(
            "INSERT INTO chats(account_id,id,ref,type,first_name,last_synced_message_id)
         VALUES(1,7,'7','private','Test User',0)",
        )
        .execute(&p)
        .await
        .unwrap();
        let mut l = l.with_delivery(viewer(&server)).unwrap();
        let reload = l.scope_reload();
        let mut files = Slow::new(0);
        files.texts = vec![rich(2, "The north lot", false, None)];
        let downloads = l.file_downloads().unwrap();
        let (_tx, mut wire) = Wire::<2000, 50>::new(vec![new(rich(2, "The north", true, None))]);
        let checks = async {
            files.starts(1).await;
            if exclude.is_empty() {
                let mut failed = refuse(&p, "text", 2).await;
                files.permits.add_permits(1);
                fails_again(&mut failed).await;
                assert!(bodies(&server, "/events").await.is_empty());
                allow(&p).await;
            } else {
                assert!(bodies(&server, "/events").await.is_empty());
                reload.request();
                files.permits.add_permits(1);
            }
            loop {
                let events = bodies(&server, "/events").await;
                if !events.is_empty() {
                    break events;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let mut client = Offline;
        let events = tokio::select! {
            end = l.drive(&mut wire, &mut client, pending()) => panic!("the listener ended: {end:?}"),
            () = downloads.run(&files) => unreachable!(),
            done = tokio::time::timeout(Duration::from_secs(120), checks) => done.unwrap(),
        };
        assert_eq!(events[0]["text"], text);
    }
}

/// An edit removes the text before the rest of it comes, also in the same
/// second. The rest then goes neither into the archive nor into an event.
#[tokio::test]
async fn the_rest_of_a_removed_text_goes_nowhere() {
    for (at, removed) in [(None, 70), (Some(60), 70), (Some(60), 60)] {
        let case = format!("{at:?} {removed}");
        let server = endpoints(200).await;
        let cfg = config(&[
            ("EVENT_WEBHOOK_ENABLED", "true"),
            ("EVENT_WEBHOOK_METHOD", "PUT"),
            ("EVENT_WEBHOOK_URL", &format!("{}/events", server.uri())),
            ("EVENT_WEBHOOK_EVENTS", "message_new,message_edited"),
        ]);
        let (l, p) = setup(&cfg).await;
        // With a name for the sender, the events wait for the text alone.
        sqlx::query(
            "INSERT INTO chats(account_id,id,ref,type,first_name,last_synced_message_id)
             VALUES(1,7,'7','private','Test User',0)",
        )
        .execute(&p)
        .await
        .unwrap();
        let mut l = l.with_delivery(viewer(&server)).unwrap();
        let mut files = Slow::new(0);
        files.texts = vec![rich(2, "The north lot", false, at)];
        let downloads = l.file_downloads().unwrap();
        let cut = rich(2, "The north", true, at);
        let first = match at {
            None => vec![new(cut)],
            Some(at) => vec![new(msg(7, 2, "old")), edit(cut, at)],
        };
        let gone = edit(msg(7, 2, ""), removed);
        let mut feed = Open::new([first, vec![gone], vec![new(msg(7, 3, "later"))]]);
        // The events of message 2 in order, once `count` have come.
        let told = async |count: usize| {
            loop {
                let mut events = bodies(&server, "/events").await;
                if events.len() >= count {
                    events.retain(|e| e["message_id"] == 2);
                    break events;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let before = usize::from(at.is_some());
        let checks = async {
            files.starts(1).await;
            // Message 3 waits for nothing, so its event shows that all is stored.
            assert_eq!(told(before + 1).await.len(), before, "{case}");
            files.permits.add_permits(1);
            told(before + 3).await
        };
        let mut client = Offline;
        let sent = tokio::select! {
            end = l.drive(&mut feed, &mut client, pending()) => panic!("the listener ended: {end:?}"),
            () = downloads.run(&files) => unreachable!(),
            done = tokio::time::timeout(Duration::from_secs(120), checks) => done.unwrap(),
        };
        // The first event has the text that arrived.
        let arrived = if at.is_none() { "text" } else { "new_text" };
        let [first, second] = &sent[before..] else {
            panic!("{case}: {sent:?}")
        };
        assert_eq!(first[arrived], "The north", "{case}");
        assert_eq!(second["event"], "message_edited", "{case}");
        assert_eq!(second["old_text"], "The north", "{case}");
        assert_eq!(second["new_text"], "", "{case}");
        let row = "SELECT text FROM messages WHERE id=2";
        let text: String = sqlx::query_scalar(row).fetch_one(&p).await.unwrap();
        assert_eq!(text, "", "{case}");
        let cuts = "SELECT count(*) FROM metadata WHERE key LIKE 'listener_rich:%'";
        assert_eq!(scalar(&p, cuts).await, 0, "{case}");
    }
}

#[test]
fn the_real_pauses_are_25_seconds() {
    let pauses = <ta_telegram::Listener<'_> as Source>::PAUSES;
    assert_eq!(pauses, [1., 2., 4., 8., 10.]);
}
