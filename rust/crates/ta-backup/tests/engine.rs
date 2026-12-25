// SPDX-License-Identifier: GPL-3.0-or-later
use chrono::{NaiveDateTime, TimeDelta};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use ta_backup::{Archive, Client, Document, Error, Folder, Message, Result, Update, User};
use ta_db::Database;

fn user(id: i64) -> User {
    User {
        id,
        first_name: format!("Synthetic {id}"),
    }
}
fn time() -> NaiveDateTime {
    "2024-02-03T04:05:06".parse().unwrap()
}
fn message(id: i64) -> Message {
    Message {
        id,
        date: time(),
        sender: user(44),
        text: format!("item {id}"),
        reply_to: None,
        edit_date: None,
        document: None,
        reactions: None,
    }
}

type Failure = fn() -> Error;

struct Transport {
    messages: Vec<Message>,
    /// Every chat has the same messages.
    chats: Vec<i64>,
    /// This database closes before the second message of the first chat.
    lost: Option<Database>,
    /// Another program holds the write lock of this file from the second
    /// message of the first chat until the next chat starts.
    locks: Option<sqlx::SqlitePool>,
    held: std::sync::Mutex<Option<sqlx::Transaction<'static, sqlx::Sqlite>>>,
    /// Telegram asks for a long wait each time it is asked for this chat.
    refused: Option<i64>,
    observations: Vec<NaiveDateTime>,
    received: NaiveDateTime,
    offset: usize,
    interrupt: Option<usize>,
    starts: Vec<i64>,
    archived_only: bool,
    forum: bool,
    folders_unavailable: bool,
    folder_icon: Option<String>,
    topic_calls: usize,
    pin_calls: usize,
    transfers: usize,
    downloads: std::collections::VecDeque<Result<Vec<u8>>>,
    /// Another writer that finishes first: it writes these bytes there.
    race_file: Option<(std::path::PathBuf, Vec<u8>)>,
    /// Another writer that runs this statement during the next download.
    race_sql: Option<(sqlx::SqlitePool, &'static str)>,
    metadata: Option<ta_backup::HistoryMetadata>,
    formatting: ta_backup::Formatting,
    /// Stop the sweep at its dialog list: set the flag, then wait forever.
    stall: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Panic at the dialog list.
    explode: bool,
    /// This step (topics, pins or folders) fails with this error.
    step: Option<(&'static str, Failure)>,
    /// Telegram's own thumbnail for a video, and how often it was asked for.
    thumb: Option<Vec<u8>>,
    thumb_calls: usize,
}

impl Transport {
    fn new(messages: Vec<Message>) -> Self {
        Self {
            messages,
            chats: vec![44],
            lost: None,
            locks: None,
            held: Default::default(),
            refused: None,
            observations: vec![],
            received: time(),
            offset: 0,
            interrupt: None,
            starts: vec![],
            archived_only: false,
            forum: false,
            folders_unavailable: false,
            folder_icon: None,
            topic_calls: 0,
            pin_calls: 0,
            transfers: 0,
            downloads: Default::default(),
            race_file: None,
            race_sql: None,
            metadata: None,
            formatting: ta_backup::Formatting::default(),
            stall: None,
            explode: false,
            step: None,
            thumb: None,
            thumb_calls: 0,
        }
    }
}

impl Transport {
    fn fail(&self, step: &str) -> Result<()> {
        match self.step {
            Some((name, error)) if name == step => Err(error()),
            _ => Ok(()),
        }
    }
}

impl Client for Transport {
    fn history_observed_at(&self) -> NaiveDateTime {
        self.received
    }
    fn take_metadata(&mut self) -> Option<ta_backup::HistoryMetadata> {
        self.metadata.take()
    }
    fn formatting(&self, _: &Message) -> ta_backup::Formatting {
        self.formatting.clone()
    }

    async fn dialogs(&mut self, archived: bool) -> Result<Vec<User>> {
        if let Some(reached) = &self.stall {
            reached.store(true, std::sync::atomic::Ordering::SeqCst);
            std::future::pending::<()>().await;
        }
        assert!(!self.explode, "the transport failed");
        Ok(if archived != self.archived_only {
            vec![]
        } else {
            self.chats.iter().copied().map(user).collect()
        })
    }
    async fn history(&mut self, chat: i64, after: i64) -> Result<()> {
        self.starts.push(after);
        if self.refused == Some(chat) {
            return Err(Error::Flood(4000));
        }
        self.offset = self.messages.partition_point(|m| m.id <= after);
        Ok(())
    }
    async fn next_message(&mut self) -> Result<Option<Message>> {
        if Some(self.offset) == self.interrupt {
            return Err(Error::Interrupted);
        }
        if self.offset == 1
            && let Some(db) = self.lost.take()
        {
            db.close().await;
        }
        if self.offset == 1
            && let Some(pool) = self.locks.take()
        {
            *self.held.lock().unwrap() = Some(pool.begin_with("BEGIN IMMEDIATE").await.unwrap());
        }
        let m = self.messages.get(self.offset).cloned();
        self.received = self
            .observations
            .get(self.offset)
            .copied()
            .unwrap_or_else(time);
        self.offset += 1;
        Ok(m)
    }
    async fn video_thumb(&mut self, _: i64, _: i64, _: &Document) -> Option<Vec<u8>> {
        self.thumb_calls += 1;
        self.thumb.clone()
    }
    async fn download(&mut self, _: i64, _: i64, _: &Document) -> Result<Vec<u8>> {
        self.transfers += 1;
        if let Some((path, bytes)) = self.race_file.take() {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        if let Some((pool, sql)) = self.race_sql.take() {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        if let Some(result) = self.downloads.pop_front() {
            return result;
        }
        Ok(if self.transfers == 1 {
            vec![1]
        } else {
            vec![1, 2, 3]
        })
    }
    fn shared_dialog(&self, chat: i64) -> Option<ta_backup::SharedDialog<'_>> {
        // The first call for a chat, before the backup writes its row.
        if self.chats.first() != Some(&chat) {
            self.held.lock().unwrap().take();
        }
        self.forum.then_some(ta_backup::SharedDialog {
            kind: ta_backup::SharedKind::Group,
            title: "Forum",
            username: None,
            participants: Some(10),
            forum: true,
        })
    }
    async fn topics(&mut self, _: i64) -> Result<Vec<ta_backup::ForumTopic>> {
        self.topic_calls += 1;
        self.fail("topics")?;
        Err(Error::Client)
    }
    async fn pinned(&mut self, _: i64, _: usize) -> Result<Vec<i64>> {
        self.pin_calls += 1;
        self.fail("pins")?;
        if self.forum {
            return Err(Error::Client);
        }
        Ok(vec![7])
    }
    async fn folders(&mut self) -> Result<Vec<Folder>> {
        self.fail("folders")?;
        if self.folders_unavailable {
            return Err(Error::Client);
        }
        Ok(vec![Folder {
            id: 4,
            title: "One".into(),
            emoticon: self.folder_icon.clone(),
            chat_ids: vec![44, 45],
        }])
    }
}

async fn setup() -> (Database, sqlx::SqlitePool, tempfile::TempDir, Archive) {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = db.clone() else {
        unreachable!()
    };
    let dir = tempfile::tempdir().unwrap();
    let archive = Archive::open(db.clone(), dir.path().into(), 33, 1, "Synthetic")
        .await
        .unwrap();
    (db, pool, dir, archive)
}

async fn in_progress(pool: &sqlx::SqlitePool) -> String {
    sqlx::query_scalar("SELECT value FROM metadata WHERE key='backup_in_progress'")
        .fetch_one(pool)
        .await
        .unwrap()
}

// 9.x clears the in-progress flag in `finally`, so a backup that is
// cancelled still clears it. A dropped sweep must do the same.
#[tokio::test]
async fn a_dropped_sweep_clears_the_in_progress_flag() {
    let (_db, pool, _dir, a) = setup().await;
    let reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut client = Transport::new(vec![]);
    client.stall = Some(reached.clone());
    {
        let mut sweep = std::pin::pin!(a.sweep(&mut client, time(), 2.try_into().unwrap()));
        std::future::poll_fn(|cx| match sweep.as_mut().poll(cx) {
            std::task::Poll::Ready(r) => panic!("the sweep ended: {r:?}"),
            std::task::Poll::Pending if reached.load(std::sync::atomic::Ordering::SeqCst) => {
                std::task::Poll::Ready(())
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        })
        .await;
        assert_eq!(in_progress(&pool).await, "1");
    }
    a.settle().await;
    assert_eq!(in_progress(&pool).await, "0");
}

// The runtime that ran the sweep clears the flag, even when the sweep is
// dropped outside it.
#[test]
fn a_sweep_dropped_outside_its_runtime_clears_the_in_progress_flag() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (_db, pool, _dir, a) = runtime.block_on(setup());
    let reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut client = Transport::new(vec![]);
    client.stall = Some(reached.clone());
    let mut sweep = Box::pin(a.sweep(&mut client, time(), 2.try_into().unwrap()));
    runtime.block_on(std::future::poll_fn(|cx| match sweep.as_mut().poll(cx) {
        std::task::Poll::Ready(r) => panic!("the sweep ended: {r:?}"),
        std::task::Poll::Pending if reached.load(std::sync::atomic::Ordering::SeqCst) => {
            std::task::Poll::Ready(())
        }
        std::task::Poll::Pending => std::task::Poll::Pending,
    }));
    assert_eq!(runtime.block_on(in_progress(&pool)), "1");
    drop(sweep);
    runtime.block_on(a.settle());
    assert_eq!(runtime.block_on(in_progress(&pool)), "0");
}

// A dropped wait for the reset leaves it for the next wait, so the next
// sweep still starts after the reset.
#[tokio::test]
async fn a_dropped_settle_leaves_the_reset_for_the_next_sweep() {
    let (_db, pool, _dir, a) = setup().await;
    let reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut client = Transport::new(vec![]);
    client.stall = Some(reached.clone());
    let mut hold;
    {
        let mut sweep = std::pin::pin!(a.sweep(&mut client, time(), 2.try_into().unwrap()));
        std::future::poll_fn(|cx| match sweep.as_mut().poll(cx) {
            std::task::Poll::Ready(r) => panic!("the sweep ended: {r:?}"),
            std::task::Poll::Pending if reached.load(std::sync::atomic::Ordering::SeqCst) => {
                std::task::Poll::Ready(())
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        })
        .await;
        // Hold the write lock, so the dropped sweep's reset waits.
        hold = pool.begin().await.unwrap();
        sqlx::query("UPDATE metadata SET value=value WHERE key='backup_in_progress'")
            .execute(&mut *hold)
            .await
            .unwrap();
    }
    for _ in 0..2 {
        let mut wait = std::pin::pin!(a.settle());
        let pending =
            std::future::poll_fn(|cx| std::task::Poll::Ready(wait.as_mut().poll(cx).is_pending()))
                .await;
        assert!(pending, "settle returned before the reset ran");
    }
    hold.commit().await.unwrap();
    a.settle().await;
    assert_eq!(in_progress(&pool).await, "0");
    client.stall = None;
    a.sweep(
        &mut client,
        time() + TimeDelta::seconds(1),
        2.try_into().unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(in_progress(&pool).await, "0");
}

// The start stamp tells a sweep's flag from a newer one's, so two sweeps
// that start at the same instant still get different stamps.
#[tokio::test]
async fn sweeps_that_start_at_the_same_instant_get_different_stamps() {
    let (_db, pool, _dir, a) = setup().await;
    let stamp = || async {
        sqlx::query_scalar::<_, String>("SELECT value FROM metadata WHERE key='last_backup_time'")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let at = time() + TimeDelta::microseconds(5);
    a.sweep(&mut Transport::new(vec![]), at, 2.try_into().unwrap())
        .await
        .unwrap();
    let first = stamp().await;
    a.sweep(&mut Transport::new(vec![]), at, 2.try_into().unwrap())
        .await
        .unwrap();
    let second = stamp().await;
    assert_ne!(first, second);
    assert_eq!(
        second,
        format!("{}Z", (at + TimeDelta::microseconds(1)).format("%FT%T%.6f"))
    );
}

async fn flag(db: &Database) -> String {
    let query = "SELECT value FROM metadata WHERE key='backup_in_progress'";
    match db {
        Database::Sqlite(p) => sqlx::query_scalar(query).fetch_one(p).await.unwrap(),
        Database::Postgres(p) => sqlx::query_scalar(query).fetch_one(p).await.unwrap(),
    }
}

async fn until_stalled<F: Future>(mut sweep: std::pin::Pin<&mut F>, reached: &AtomicBool) {
    std::future::poll_fn(|cx| match sweep.as_mut().poll(cx) {
        std::task::Poll::Ready(_) => panic!("the sweep ended"),
        std::task::Poll::Pending if reached.load(Ordering::SeqCst) => std::task::Poll::Ready(()),
        std::task::Poll::Pending => std::task::Poll::Pending,
    })
    .await
}

/// Three sweeps start at the same instant, and the first one's reset runs
/// after the third started. The third sweep's flag stays set.
async fn late_reset_after_three_starts(db: &Database, a: &Archive) {
    let at = time() + TimeDelta::hours(1);
    let stalled = |reached: &Arc<AtomicBool>| {
        let mut client = Transport::new(vec![]);
        client.stall = Some(reached.clone());
        client
    };
    let (first_reached, third_reached) = (Arc::default(), Arc::default());
    let (mut one, mut three) = (stalled(&first_reached), stalled(&third_reached));
    let mut first = Box::pin(a.sweep(&mut one, at, 2.try_into().unwrap()));
    until_stalled(first.as_mut(), &first_reached).await;
    a.sweep(&mut Transport::new(vec![]), at, 2.try_into().unwrap())
        .await
        .unwrap();
    let mut third = Box::pin(a.sweep(&mut three, at, 2.try_into().unwrap()));
    until_stalled(third.as_mut(), &third_reached).await;
    drop(first);
    a.settle().await;
    assert_eq!(flag(db).await, "1");
    drop(third);
    a.settle().await;
    assert_eq!(flag(db).await, "0");
}

#[tokio::test]
async fn a_late_reset_after_three_starts_at_one_instant_leaves_the_third_flag() {
    let (db, _pool, _dir, a) = setup().await;
    late_reset_after_three_starts(&db, &a).await;
}

// A reset that runs after a newer sweep started, from this or another
// handle on the archive, leaves the newer sweep's flag.
#[tokio::test]
async fn a_late_reset_leaves_a_newer_sweeps_flag() {
    let (_db, pool, _dir, a) = setup().await;
    let reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut client = Transport::new(vec![]);
    client.stall = Some(reached.clone());
    let mut newer;
    {
        let mut sweep = std::pin::pin!(a.sweep(&mut client, time(), 2.try_into().unwrap()));
        std::future::poll_fn(|cx| match sweep.as_mut().poll(cx) {
            std::task::Poll::Ready(r) => panic!("the sweep ended: {r:?}"),
            std::task::Poll::Pending if reached.load(std::sync::atomic::Ordering::SeqCst) => {
                std::task::Poll::Ready(())
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        })
        .await;
        assert_eq!(in_progress(&pool).await, "1");
        newer = pool.begin().await.unwrap();
        // A newer sweep takes the write lock before this one is dropped, so
        // the dropped sweep's reset waits for it and runs late.
        sqlx::query(
            "UPDATE metadata SET value='2030-01-01T00:00:00Z' WHERE key='last_backup_time'",
        )
        .execute(&mut *newer)
        .await
        .unwrap();
    }
    sqlx::query("UPDATE metadata SET value='1' WHERE key='backup_in_progress'")
        .execute(&mut *newer)
        .await
        .unwrap();
    newer.commit().await.unwrap();
    a.settle().await;
    assert_eq!(in_progress(&pool).await, "1");
}

// 9.x raises the backup's own error even when its `finally` cannot clear
// the flag, so a failed reset must not hide why the sweep stopped.
#[tokio::test]
async fn a_failed_reset_keeps_the_sweep_error() {
    let (_db, pool, _dir, a) = setup().await;
    sqlx::query(
        "CREATE TRIGGER keep_flag BEFORE UPDATE ON metadata
         WHEN NEW.key='backup_in_progress' AND NEW.value='0' BEGIN SELECT RAISE(ABORT,'stuck'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut client = Transport::new(vec![message(7)]);
    client.interrupt = Some(0);
    assert!(matches!(
        a.sweep(&mut client, time(), 2.try_into().unwrap()).await,
        Err(Error::Interrupted)
    ));
    assert_eq!(in_progress(&pool).await, "1");
}

// The same holds for a sweep that panics.
#[tokio::test]
async fn a_panicking_sweep_clears_the_in_progress_flag() {
    let (_db, pool, _dir, a) = setup().await;
    let a = std::sync::Arc::new(a);
    let mut client = Transport::new(vec![]);
    client.explode = true;
    let sweep = a.clone();
    let run = tokio::spawn(async move {
        let _ = sweep
            .sweep(&mut client, time(), 2.try_into().unwrap())
            .await;
    });
    assert!(run.await.unwrap_err().is_panic());
    a.settle().await;
    assert_eq!(in_progress(&pool).await, "0");
}

#[tokio::test]
async fn interrupted_batch_resumes_from_last_commit() {
    let (db, pool, dir, a) = setup().await;
    let mut client = Transport::new(vec![message(7), message(10), message(14)]);
    client.interrupt = Some(3);
    let two = 2.try_into().unwrap();
    assert!(matches!(
        a.sweep(&mut client, time(), two).await,
        Err(Error::Interrupted)
    ));
    let state: (i64, i64, String) = sqlx::query_as(
        "SELECT last_message_id,(SELECT COUNT(*) FROM messages),
        (SELECT value FROM metadata WHERE key='backup_in_progress') FROM sync_status",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state, (10, 2, "0".into()));
    client.interrupt = None;
    let reopened = Archive::open(db, dir.path().into(), 33, 2, "Renamed")
        .await
        .unwrap();
    assert_eq!(reopened.account_id(), a.account_id());
    reopened.sweep(&mut client, time(), two).await.unwrap();
    assert_eq!(client.starts, [0, 10]);
    let state:(i64,i32,i64,i64)=sqlx::query_as("SELECT last_message_id,message_count,
        (SELECT SUM(is_pinned) FROM messages),(SELECT COUNT(*) FROM chat_folder_members) FROM sync_status")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(state, (14, 3, 1, 1));
}

#[tokio::test]
async fn cursor_and_rows_roll_back_together_on_failure() {
    let (_, pool, _dir, a) = setup().await;
    sqlx::query("CREATE TRIGGER reject_cursor BEFORE INSERT ON sync_status BEGIN SELECT RAISE(ABORT,'test'); END")
        .execute(&pool).await.unwrap();
    let mut client = Transport::new(vec![message(11)]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let state: (i64, i64) =
        sqlx::query_as("SELECT (SELECT COUNT(*) FROM messages),(SELECT COUNT(*) FROM sync_status)")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, (0, 0));
}

#[tokio::test]
async fn listener_versions_deletion_and_reactions_are_account_scoped() {
    let (db, pool, dir, a) = setup().await;
    let b = Archive::open(db, dir.path().into(), 55, 1, "Second")
        .await
        .unwrap();
    assert_ne!(a.account_id(), b.account_id());
    let mut client = Transport::new(vec![]);
    let mut listener = a.listener();
    let peer = user(44);
    b.listener()
        .dispatch(&mut client, &peer, Update::New(message(8)), time())
        .await
        .unwrap();
    let later = time() + TimeDelta::seconds(2);
    for event in [
        Update::New(message(8)),
        Update::New(message(8)),
        Update::Edit(Message {
            text: "β".into(),
            edit_date: Some(later),
            ..message(8)
        }),
        Update::Edit(Message {
            text: "late".into(),
            edit_date: Some(time()),
            ..message(8)
        }),
        Update::Reactions(8, vec![("✨".into(), 1)]),
        Update::Reactions(8, vec![("✨".into(), 3)]),
        Update::Delete(8),
    ] {
        listener
            .dispatch(&mut client, &peer, event, later)
            .await
            .unwrap();
    }
    listener.flush(later).await.unwrap();
    for n in [3, 0, 2] {
        listener
            .dispatch(
                &mut client,
                &peer,
                Update::Reactions(8, vec![("✨".into(), n)]),
                later,
            )
            .await
            .unwrap();
        listener.flush(later).await.unwrap();
    }
    let rows: Vec<(String, i32)> =
        sqlx::query_as("SELECT text,is_deleted FROM messages ORDER BY account_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(rows, [("β".into(), 1), ("item 8".into(), 0)]);
    let versions: Vec<(i32, String)> =
        sqlx::query_as("SELECT account_id,text FROM message_versions")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(versions, [(a.account_id(), "item 8".into())]);
    let history: Vec<(i32, Option<i32>)> =
        sqlx::query_as("SELECT count,previous_count FROM reaction_history ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(history, [(3, None), (0, Some(3)), (2, Some(0))]);
    let counts:(i64,i64)=sqlx::query_as("SELECT COUNT(*),(SELECT COUNT(*) FROM sync_status) FROM reactions WHERE removed_at IS NULL")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(counts, (1, 0));
}

#[tokio::test]
async fn retries_short_writes_and_reuses_shared_content() {
    let (_, pool, dir, a) = setup().await;
    let mut client = Transport::new(
        [7, 9, 11]
            .map(|id| Message {
                document: Some(Document {
                    id: id.min(9),
                    name: "../../CON.txt".into(),
                    size: 3,
                    mime_type: "text/plain".into(),
                }),
                ..message(id)
            })
            .into(),
    );
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    assert_eq!(client.transfers, 3);
    let paths: Vec<String> = sqlx::query_scalar("SELECT file_path FROM media ORDER BY message_id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(paths.len(), 3);
    for path in &paths {
        assert_eq!(std::fs::read(path).unwrap(), [1, 2, 3]);
        assert!(std::path::Path::new(path).starts_with(dir.path().join("44")));
        assert!(path.ends_with("__CON.txt"));
    }
    #[cfg(unix)]
    assert_eq!(
        std::fs::canonicalize(&paths[0]).unwrap(),
        std::fs::canonicalize(&paths[1]).unwrap()
    );
}

#[tokio::test]
async fn an_empty_shared_file_of_a_killed_run_is_filled() {
    let mut shared = None;
    // The first archive tells the shared name, the second starts with it.
    for _ in 0..2 {
        let (_, pool, dir, a) = setup().await;
        if let Some(shared) = &shared {
            let left = dir.path().join(shared);
            std::fs::create_dir_all(left.parent().unwrap()).unwrap();
            std::fs::write(left, b"").unwrap();
        }
        let mut client = Transport::new(vec![Message {
            document: Some(Document {
                id: 7,
                name: "one.bin".into(),
                size: 3,
                mime_type: "text/plain".into(),
            }),
            ..message(7)
        }]);
        a.sweep(&mut client, time(), 1.try_into().unwrap())
            .await
            .unwrap();
        let path: String = sqlx::query_scalar("SELECT file_path FROM media")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), [1, 2, 3]);
        let root = dir.path().canonicalize().unwrap();
        let real = std::fs::canonicalize(&path).unwrap();
        shared = Some(real.strip_prefix(root).unwrap().to_owned());
    }
}

/// Exercise the same write path on an isolated, socket-only PostgreSQL
/// cluster. Never read a connection URL or reuse a server.
#[cfg(unix)]
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn postgres_capture() {
    use std::process::Command;
    struct Cluster(tempfile::TempDir);
    impl Drop for Cluster {
        fn drop(&mut self) {
            let _ = Command::new("pg_ctl")
                .arg("-D")
                .arg(self.0.path().join("data"))
                .args(["-m", "immediate", "-w", "stop"])
                .status();
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    assert!(
        Command::new("initdb")
            .arg("-D")
            .arg(&data)
            .args([
                "--no-locale",
                "-E",
                "UTF8",
                "-U",
                "synthetic",
                "-A",
                "trust"
            ])
            .output()
            .unwrap()
            .status
            .success()
    );
    let socket = dir.path().canonicalize().unwrap();
    assert!(
        Command::new("pg_ctl")
            .arg("-D")
            .arg(&data)
            .arg("-l")
            .arg(dir.path().join("server.log"))
            .arg("-o")
            .arg(format!("-c listen_addresses='' -k '{}'", socket.display()))
            .args(["-w", "start"])
            .status()
            .unwrap()
            .success()
    );
    let _cluster = Cluster(dir);
    let db = Database::connect(&format!(
        "postgresql://synthetic@localhost/postgres?host={}&sslmode=disable",
        socket.display()
    ))
    .await
    .unwrap();
    db.migrate().await.unwrap();
    let a = Archive::open(db.clone(), socket.join("media"), 33, 1, "Synthetic")
        .await
        .unwrap();
    let mut client = Transport::new(vec![Message {
        document: Some(Document {
            id: 88,
            name: "one.bin".into(),
            size: 3,
            mime_type: "application/octet-stream".into(),
        }),
        ..message(7)
    }]);
    a.sweep(&mut client, time(), 2.try_into().unwrap())
        .await
        .unwrap();
    let mut listener = a.listener();
    for event in [
        Update::Edit(Message {
            text: "revised".into(),
            edit_date: Some(time()),
            ..message(7)
        }),
        Update::Reactions(7, vec![("✨".into(), 3)]),
        Update::Delete(7),
    ] {
        listener
            .dispatch(&mut client, &user(44), event, time())
            .await
            .unwrap();
    }
    listener.flush(time()).await.unwrap();
    // Confirmations block older changes, including within a microsecond.
    for (offset, n) in [(900, 3), (100, 2), (2000, 3), (1000, 2)] {
        let at = time() + TimeDelta::nanoseconds(offset);
        let snapshot = Update::Reactions(7, vec![("✨".into(), n)]);
        listener
            .dispatch(&mut client, &user(44), snapshot, at)
            .await
            .unwrap();
        listener.flush(at).await.unwrap();
    }
    let Database::Postgres(pool) = &db else {
        unreachable!()
    };
    let row:(String,i32,i64,i64,i64)=sqlx::query_as("SELECT text,is_deleted,(SELECT COUNT(*) FROM media),
        (SELECT COUNT(*) FROM message_versions),(SELECT COUNT(*) FROM reaction_history) FROM messages")
        .fetch_one(pool).await.unwrap();
    assert_eq!(row, ("revised".into(), 1, 1, 1, 1));
    // The no-op survived a stale update and a soft delete. A physical
    // purge removes it in the same transaction as the chat.
    let marker = "SELECT value FROM metadata WHERE key='reaction_observed_us:1:44:7'";
    let stored: String = sqlx::query_scalar(marker).fetch_one(pool).await.unwrap();
    assert_eq!(
        stored,
        (time() + TimeDelta::microseconds(2))
            .and_utc()
            .timestamp_micros()
            .to_string()
    );
    // A Python no-op holds only the message lock while updating the marker.
    // Its write must become visible before a waiting native page checks it.
    let stored = (time() + TimeDelta::microseconds(4))
        .and_utc()
        .timestamp_micros()
        .to_string();
    {
        let mut confirmation = pool.begin().await.unwrap();
        sqlx::query(
            "SELECT id FROM messages WHERE account_id=1 AND chat_id=44 AND id=7 FOR UPDATE",
        )
        .fetch_one(&mut *confirmation)
        .await
        .unwrap();
        sqlx::query("UPDATE metadata SET value=$1 WHERE key='reaction_observed_us:1:44:7'")
            .bind(&stored)
            .execute(&mut *confirmation)
            .await
            .unwrap();
        let at = time() + TimeDelta::microseconds(3);
        listener
            .dispatch(
                &mut client,
                &user(44),
                Update::Reactions(7, vec![("✨".into(), 2)]),
                at,
            )
            .await
            .unwrap();
        let flush = listener.flush(at);
        tokio::pin!(flush);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            tokio::select! {
                result = &mut flush => panic!("flush bypassed message lock: {result:?}"),
                waiting = sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
                     AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                ).fetch_one(&mut *confirmation) => {
                    if waiting.unwrap() { break; }
                    assert!(std::time::Instant::now() < deadline, "flush never reached the message lock");
                }
            }
        }
        confirmation.commit().await.unwrap();
        flush.await.unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>(marker)
                .fetch_one(pool)
                .await
                .unwrap(),
            stored
        );
        assert_eq!(
            sqlx::query_scalar::<_, i32>(
                "SELECT count FROM reactions WHERE account_id=1 AND chat_id=44 AND message_id=7"
            )
            .fetch_one(pool)
            .await
            .unwrap(),
            3
        );
    }
    async fn lock_chat(pool: &sqlx::PgPool) -> sqlx::Transaction<'static, sqlx::Postgres> {
        let mut purge = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM chats WHERE account_id=1 AND id=44 FOR UPDATE")
            .fetch_one(&mut *purge)
            .await
            .unwrap();
        purge
    }

    async fn delete_chat(tx: &mut sqlx::PgConnection) {
        for sql in [
            "DELETE FROM reactions WHERE account_id=1 AND chat_id=44",
            "DELETE FROM messages WHERE account_id=1 AND chat_id=44",
            "DELETE FROM sync_status WHERE account_id=1 AND chat_id=44",
            "DELETE FROM chats WHERE account_id=1 AND id=44",
        ] {
            sqlx::query(sql).execute(&mut *tx).await.unwrap();
        }
        sqlx::query(ta_backup::PURGE_REACTION_OBSERVATIONS)
            .bind(ta_backup::reaction_prefix(1, 44))
            .execute(&mut *tx)
            .await
            .unwrap();
    }

    let mut tx = lock_chat(pool).await;
    delete_chat(&mut tx).await;
    assert!(
        sqlx::query(marker)
            .fetch_optional(&mut *tx)
            .await
            .unwrap()
            .is_none()
    );
    tx.rollback().await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>(marker)
            .fetch_one(pool)
            .await
            .unwrap(),
        stored
    );
    // A purge holds the chat before touching children. The entire flush
    // must wait, even before the empty snapshot takes a parent key lock.
    let later = time() + TimeDelta::seconds(1);
    for event in [
        Update::New(message(8)),
        Update::Reactions(8, vec![]),
        Update::Reactions(7, vec![("✨".into(), 4)]),
    ] {
        listener
            .dispatch(&mut client, &user(44), event, later)
            .await
            .unwrap();
    }
    let mut purge = lock_chat(pool).await;
    let flush = listener.flush(later);
    tokio::pin!(flush);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        tokio::select! {
            result = &mut flush => panic!("flush bypassed chat lock: {result:?}"),
            waiting = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
                 AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
            ).fetch_one(&mut *purge) => {
                if waiting.unwrap() {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "flush never reached the chat lock");
            }
        }
    }
    // NOWAIT catches a flush that locked the first parent before waiting.
    sqlx::query("SELECT id FROM messages WHERE account_id=1 AND chat_id=44 FOR UPDATE NOWAIT")
        .fetch_all(&mut *purge)
        .await
        .unwrap();
    delete_chat(&mut purge).await;
    purge.commit().await.unwrap();
    flush.await.unwrap();
    let remaining: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM reactions),
                (SELECT COUNT(*) FROM metadata WHERE key LIKE 'reaction_observed_us:%')",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(remaining, (0, 0));
    one_chat_fails(&db, &a).await;
    a_long_wait_costs_one_chat(&db, &a).await;
    the_flag_outlives_the_messages(&db, &a).await;
    the_count_leaves_the_account_free(pool, &db, &a).await;
    a_version_that_fails_costs_only_itself(&db, &a).await;
    a_cut_connection_costs_no_chat(pool, &db, &a).await;
    late_reset_after_three_starts(&db, &a).await;
    first_starts_without_a_stored_stamp(&db, &socket).await;
    db.close().await;
}

/// Two accounts start on a database with no stored stamp. The test holds a
/// row that each start writes later, so both are inside their start
/// transactions at once. They still get different stamps, and the older
/// sweep's late reset leaves the newer sweep's flag.
#[cfg(unix)]
async fn first_starts_without_a_stored_stamp(db: &Database, media: &std::path::Path) {
    let Database::Postgres(pool) = db else {
        unreachable!()
    };
    sqlx::query("DELETE FROM metadata WHERE key IN ('last_backup_time','backup_in_progress')")
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO metadata(key,value) VALUES('owner_id','33') ON CONFLICT(key) DO NOTHING",
    )
    .execute(pool)
    .await
    .unwrap();
    let older = Arc::new(
        Archive::open(db.clone(), media.join("older"), 33, 1, "Synthetic")
            .await
            .unwrap(),
    );
    let newer = Arc::new(
        Archive::open(db.clone(), media.join("newer"), 34, 1, "Other")
            .await
            .unwrap(),
    );
    let at = time() + TimeDelta::hours(2);
    let waiting = |n: i64| async move {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let blocked: i64 =
                sqlx::query_scalar("SELECT count(DISTINCT pid) FROM pg_locks WHERE NOT granted")
                    .fetch_one(pool)
                    .await
                    .unwrap();
            if blocked >= n {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "the starts never met");
            tokio::task::yield_now().await;
        }
    };
    let sweep = |archive: &Arc<Archive>, reached: &Arc<AtomicBool>| {
        let (archive, mut client) = (archive.clone(), Transport::new(vec![]));
        client.stall = Some(reached.clone());
        tokio::spawn(async move {
            let _ = archive.sweep(&mut client, at, 2.try_into().unwrap()).await;
        })
    };
    let (older_reached, newer_reached) = (Arc::default(), Arc::default());
    let mut hold = pool.begin().await.unwrap();
    sqlx::query("SELECT value FROM metadata WHERE key='owner_id' FOR UPDATE")
        .fetch_one(&mut *hold)
        .await
        .unwrap();
    let first = sweep(&older, &older_reached);
    waiting(1).await;
    let second = sweep(&newer, &newer_reached);
    waiting(2).await;
    hold.commit().await.unwrap();
    while !(older_reached.load(Ordering::SeqCst) && newer_reached.load(Ordering::SeqCst)) {
        tokio::task::yield_now().await;
    }
    let stamp: String =
        sqlx::query_scalar("SELECT value FROM metadata WHERE key='last_backup_time'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(
        stamp,
        format!("{}Z", (at + TimeDelta::microseconds(1)).format("%FT%T%.6f"))
    );
    first.abort();
    let _ = first.await;
    older.settle().await;
    assert_eq!(flag(db).await, "1");
    second.abort();
    let _ = second.await;
    newer.settle().await;
    assert_eq!(flag(db).await, "0");
}

#[tokio::test]
async fn unknown_history_snapshot_keeps_live_reactions() {
    let (_, pool, _dir, a) = setup().await;
    let mut client = Transport::new(vec![
        message(7),
        Message {
            reactions: Some(vec![]),
            ..message(8)
        },
        Message {
            reactions: Some(vec![("✨".into(), 4)]),
            ..message(9)
        },
    ]);
    let mut live = a.listener();
    for id in 7..=9 {
        live.dispatch(
            &mut client,
            &user(44),
            Update::New(Message {
                reactions: Some(vec![("✨".into(), 1)]),
                ..message(id)
            }),
            time(),
        )
        .await
        .unwrap();
    }
    live.flush(time()).await.unwrap();
    client.observations = vec![time() + TimeDelta::seconds(1); 3];
    a.sweep(
        &mut client,
        time() + TimeDelta::seconds(1),
        2.try_into().unwrap(),
    )
    .await
    .unwrap();
    let rows: Vec<(i64, i32)> = sqlx::query_as(
        "SELECT message_id,count FROM reactions WHERE removed_at IS NULL ORDER BY message_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, [(7, 1), (9, 4)]);
}

#[tokio::test]
async fn replacement_preserves_history_and_survives_a_short_download() {
    let (_, pool, _dir, a) = setup().await;
    let attachment = |id, sec| Message {
        edit_date: (sec != 0).then(|| time() + TimeDelta::seconds(sec)),
        document: Some(Document {
            id,
            name: "attachment.bin".into(),
            size: 3,
            mime_type: "application/octet-stream".into(),
        }),
        ..message(7)
    };
    let mut client = Transport::new(vec![attachment(60, 0)]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    client.transfers = 0;
    let mut listener = a.listener();
    let observed = time() + TimeDelta::hours(1);
    listener
        .dispatch(
            &mut client,
            &user(44),
            Update::Edit(attachment(61, 10)),
            observed,
        )
        .await
        .unwrap();
    let pending: (String, i32, Option<String>, Option<String>) =
        sqlx::query_as("SELECT telegram_file_id,downloaded,file_path,content_hash FROM media")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(pending, ("61".into(), 0, None, None));
    for (id, sec) in [(62, 20), (63, 15), (62, 20)] {
        listener
            .dispatch(
                &mut client,
                &user(44),
                Update::Edit(attachment(id, sec)),
                observed,
            )
            .await
            .unwrap();
    }
    assert_eq!(client.transfers, 2);
    let versions: Vec<(String, String, i32, Option<String>)> = sqlx::query_as(
        "SELECT media_id,telegram_file_id,downloaded,file_path FROM media_versions ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0].0, "44_7_document");
    assert_eq!(versions[0].1, "60");
    assert_eq!(versions[0].2, 1);
    assert_eq!(
        std::fs::read(versions[0].3.as_ref().unwrap()).unwrap(),
        [1, 2, 3]
    );
    assert_eq!(
        versions[1],
        ("44_7_document_v1".into(), "61".into(), 0, None)
    );
    let current: (String, String, i32, i64) = sqlx::query_as(
        "SELECT id,telegram_file_id,downloaded,(SELECT COUNT(*) FROM message_versions) FROM media",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(current, ("44_7_document_v2".into(), "62".into(), 1, 2));
}

// As in 9.x, a document declared as 0 bytes is stored as an empty file and
// marked downloaded. There is nothing to transfer, so the client is not asked.
#[tokio::test]
async fn a_document_declared_as_empty_is_stored_without_a_transfer() {
    let (_, pool, dir, a) = setup().await;
    let mut m = message(7);
    m.document = Some(Document {
        id: 99,
        name: "empty.txt".into(),
        size: 0,
        mime_type: "text/plain".into(),
    });
    // The second message and the second run find the empty file in place.
    let mut client = Transport::new(vec![m.clone(), Message { id: 8, ..m }]);
    for _ in 0..2 {
        a.sweep(&mut client, time(), 1.try_into().unwrap())
            .await
            .unwrap();
    }
    assert_eq!(client.transfers, 0);
    let (downloaded, path): (i64, String) =
        sqlx::query_as("SELECT downloaded,file_path FROM media WHERE message_id=7")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(downloaded, 1);
    assert_eq!(std::fs::metadata(dir.path().join(path)).unwrap().len(), 0);
}

#[tokio::test]
async fn rejected_media_version_leaves_the_original_intact() {
    let (_, pool, _dir, a) = setup().await;
    let mut m = message(7);
    m.document = Some(Document {
        id: 99,
        name: "old".into(),
        size: 3,
        mime_type: "application/octet-stream".into(),
    });
    let mut client = Transport::new(vec![m.clone()]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER reject_version BEFORE INSERT ON media_versions BEGIN SELECT RAISE(ABORT,'test'); END")
        .execute(&pool).await.unwrap();
    m.document.as_mut().unwrap().id = 100;
    m.edit_date = Some(time() + TimeDelta::hours(1));
    m.text = "replacement".into();
    let transfers = client.transfers;
    assert!(matches!(
        a.listener()
            .dispatch(&mut client, &user(44), Update::Edit(m), time())
            .await,
        Err(Error::Database)
    ));
    assert_eq!(client.transfers, transfers);
    let row: (String,String,i64) = sqlx::query_as(
        "SELECT telegram_file_id,(SELECT text FROM messages),(SELECT COUNT(*) FROM message_versions) FROM media"
    ).fetch_one(&pool).await.unwrap();
    assert_eq!(row, ("99".into(), "item 7".into(), 0));
}

#[tokio::test]
async fn recovery_keeps_prepared_formatting_without_moving_the_cursor() {
    let (_, pool, _dir, a) = setup().await;
    let mut client = Transport::new(vec![message(10)]);
    a.sweep(&mut client, time(), 2.try_into().unwrap())
        .await
        .unwrap();
    let span = serde_json::json!({"type": "bold", "offset": 0, "length": 4});
    client.formatting.entities.push(span.clone());
    let saved = a
        .prepare_recovery(44, message(7), &mut client)
        .await
        .unwrap();
    client.formatting.entities.clear();
    a.recover(44, &[saved], time()).await.unwrap();
    let (raw, cursor, count): (String, i64, i32) = sqlx::query_as(
        "SELECT raw_data,last_message_id,message_count FROM messages JOIN sync_status USING(account_id,chat_id)
        WHERE messages.id=7 AND account_id=1 AND chat_id=44"
    ).fetch_one(&pool).await.unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&raw).unwrap()["entities"][0],
        span
    );
    assert_eq!((cursor, count), (10, 1));
}

#[tokio::test]
async fn file_prepared_before_a_live_edit_remains_reachable_in_history() {
    let (_, pool, _dir, archive) = setup().await;
    let file = |id, size| Document {
        id,
        name: "draft.bin".into(),
        size,
        mime_type: "application/octet-stream".into(),
    };
    let mut client = Transport::new(vec![]);
    let prepared = archive
        .prepare_recovery(
            44,
            Message {
                document: Some(file(60, 3)),
                ..message(7)
            },
            &mut client,
        )
        .await
        .unwrap();
    // The backup has the bytes but has not written its batch. The listener
    // sees a newer revision first and takes the original storage ID.
    client.transfers = 0; // The first transfer returns a single byte.
    let edited = time() + TimeDelta::seconds(10);
    archive
        .listener()
        .dispatch(
            &mut client,
            &user(44),
            Update::Edit(Message {
                document: Some(file(61, 1)),
                edit_date: Some(edited),
                text: "final".into(),
                ..message(7)
            }),
            edited,
        )
        .await
        .unwrap();
    for _ in 0..2 {
        archive
            .recover(44, std::slice::from_ref(&prepared), edited)
            .await
            .unwrap();
    }
    let current: (String, String, String) = sqlx::query_as(
        "SELECT telegram_file_id,text,file_path FROM media JOIN messages USING(account_id,chat_id)
         WHERE messages.id=7 AND media.message_id=7",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((current.0.as_str(), current.1.as_str()), ("61", "final"));
    assert_eq!(std::fs::read(current.2).unwrap(), [1]);
    let previous: Vec<String> = sqlx::query_scalar(
        "SELECT file_path FROM media_versions WHERE account_id=1 AND chat_id=44
         AND message_id=7 AND telegram_file_id='60' AND downloaded=1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(previous.len(), 1);
    assert_eq!(std::fs::read(&previous[0]).unwrap(), [1, 2, 3]);
}

#[tokio::test]
async fn archived_only_sweep_keeps_history_after_three_short_downloads() {
    let (_, pool, _dir, a) = setup().await;
    let mut first = message(7);
    first.document = Some(Document {
        id: 123,
        name: "scan.bin".into(),
        size: 10,
        mime_type: "application/octet-stream".into(),
    });
    let mut client = Transport::new(vec![first, message(9)]);
    client.archived_only = true;
    a.sweep(&mut client, time(), 2.try_into().unwrap())
        .await
        .unwrap();
    assert_eq!(client.transfers, 3);
    let state:(i64,i64,i32)=sqlx::query_as("SELECT last_message_id,(SELECT COUNT(*) FROM messages),(SELECT downloaded FROM media WHERE message_id=7) FROM sync_status WHERE chat_id=44").fetch_one(&pool).await.unwrap();
    assert_eq!(state, (9, 2, 0));
}

#[tokio::test]
async fn unchanged_and_empty_snapshots_block_delayed_flush_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:///{}/archive.sqlite", dir.path().display());
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    let a = Archive::open(db.clone(), dir.path().join("media"), 33, 1, "Synthetic")
        .await
        .unwrap();
    let mut client = Transport::new(vec![
        Message {
            reactions: Some(vec![("x".into(), 3)]),
            ..message(7)
        },
        message(8),
    ]);
    a.sweep(&mut client, time(), 2.try_into().unwrap())
        .await
        .unwrap();

    let chat = user(44);
    let earlier = time() + TimeDelta::microseconds(1);
    let later = time() + TimeDelta::microseconds(2);
    let mut old = a.listener();
    let mut new = a.listener();
    for (id, counts) in [(7, vec![("x".into(), 3)]), (8, vec![])] {
        old.dispatch(
            &mut client,
            &chat,
            Update::Reactions(id, vec![("x".into(), 2)]),
            earlier,
        )
        .await
        .unwrap();
        new.dispatch(&mut client, &chat, Update::Reactions(id, counts), later)
            .await
            .unwrap();
    }
    new.flush(later).await.unwrap();
    old.flush(later).await.unwrap();
    db.close().await;

    let db = Database::connect(&url).await.unwrap();
    let a = Archive::open(db.clone(), dir.path().join("media"), 33, 1, "Synthetic")
        .await
        .unwrap();
    let mut listener = a.listener();
    for id in [7, 8] {
        listener
            .dispatch(
                &mut client,
                &chat,
                Update::Reactions(id, vec![("x".into(), 1)]),
                earlier,
            )
            .await
            .unwrap();
    }
    listener.flush(later).await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let rows: Vec<(i64, i32)> =
        sqlx::query_as("SELECT message_id,count FROM reactions WHERE removed_at IS NULL")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(rows, [(7, 3)]);
    let history: Vec<(i64, i32, Option<i32>)> =
        sqlx::query_as("SELECT message_id,count,previous_count FROM reaction_history")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(history, [(7, 3, None)]);

    // Equal times still follow delivery order. A change takes over the watermark.
    listener
        .dispatch(&mut client, &chat, Update::Reactions(7, vec![]), later)
        .await
        .unwrap();
    listener.flush(later).await.unwrap();
    let history: Vec<(i32, Option<i32>)> =
        sqlx::query_as("SELECT count,previous_count FROM reaction_history ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(history, [(3, None), (0, Some(3))]);
    let keys: Vec<String> =
        sqlx::query_scalar("SELECT key FROM metadata WHERE key LIKE 'reaction_observed_us:%'")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(keys, ["reaction_observed_us:1:44:8"]);
    db.close().await;
}

#[tokio::test]
async fn buffered_page_cannot_revert_submicrosecond_change_or_confirmation() {
    let (_, pool, _dir, a) = setup().await;
    let mut client = Transport::new(
        [7, 8, 9]
            .map(|id| Message {
                reactions: Some(vec![("x".into(), 2)]),
                ..message(id)
            })
            .into(),
    );
    let page = time() + TimeDelta::nanoseconds(100);
    let live = time() + TimeDelta::nanoseconds(900);
    client.observations = vec![page; 3];
    let mut listener = a.listener();
    let chat = user(44);
    for id in 7..=9 {
        listener
            .dispatch(&mut client, &chat, Update::New(message(id)), time())
            .await
            .unwrap();
    }
    let count = |id, n| Update::Reactions(id, vec![("x".into(), n)]);
    listener
        .dispatch(&mut client, &chat, count(8, 3), time())
        .await
        .unwrap();
    listener.flush(time()).await.unwrap();
    // A change, a confirmation and an empty observation, all after the page.
    for event in [count(7, 3), count(8, 3), Update::Reactions(9, vec![])] {
        listener
            .dispatch(&mut client, &chat, event, live)
            .await
            .unwrap();
    }
    listener.flush(live).await.unwrap();
    a.sweep(&mut client, live, 3.try_into().unwrap())
        .await
        .unwrap();
    let history: Vec<(i64, i32)> =
        sqlx::query_as("SELECT message_id,count FROM reaction_history ORDER BY message_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(history, [(7, 3), (8, 3)]);
    let markers: Vec<String> = sqlx::query_scalar(
        "SELECT value FROM metadata WHERE key GLOB 'reaction_observed_us:1:44:*'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        markers,
        vec![format!("{}.900", time().and_utc().timestamp_micros()); 3]
    );

    // A genuine tie follows delivery order. A whole-microsecond change
    // then supersedes the fractional marker with history alone.
    for (at, n) in [(live, 4), (time() + TimeDelta::microseconds(1), 5)] {
        listener
            .dispatch(&mut client, &chat, count(7, n), at)
            .await
            .unwrap();
        listener.flush(at).await.unwrap();
    }
    let counts: Vec<i32> =
        sqlx::query_scalar("SELECT count FROM reaction_history WHERE message_id=7 ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(counts, [3, 4, 5]);
    assert!(
        sqlx::query("SELECT value FROM metadata WHERE key='reaction_observed_us:1:44:7'")
            .fetch_optional(&pool)
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn checkpoint_orders_buffered_pages_by_receipt_and_rolls_back_on_failure() {
    let (_, pool, _dir, a) = setup().await;
    let mut client = Transport::new(
        [7, 8, 9]
            .map(|id| Message {
                reactions: Some(vec![("x".into(), 4)]),
                ..message(id)
            })
            .into(),
    );
    let mut live = a.listener();
    let chat = user(44);
    let before = time() + TimeDelta::microseconds(1);
    let unchanged = time() + TimeDelta::microseconds(2);
    let after = time() + TimeDelta::microseconds(3);
    for id in 7..=9 {
        live.dispatch(
            &mut client,
            &chat,
            Update::New(Message {
                reactions: Some(vec![("x".into(), 3)]),
                ..message(id)
            }),
            time(),
        )
        .await
        .unwrap();
    }
    live.flush(time()).await.unwrap();
    for id in 7..=9 {
        live.dispatch(
            &mut client,
            &chat,
            Update::Reactions(id, vec![("x".into(), 3)]),
            unchanged,
        )
        .await
        .unwrap();
    }
    live.flush(unchanged).await.unwrap();

    // Rows 7 and 8 were buffered before the listener's no-op. Row 9 came
    // from the next page after it. All three commit in one transaction.
    client.observations = vec![before, before, after];
    sqlx::query("CREATE TRIGGER reject_cursor BEFORE INSERT ON sync_status BEGIN SELECT RAISE(ABORT,'test'); END")
        .execute(&pool).await.unwrap();
    let batch = 3.try_into().unwrap();
    a.sweep(&mut client, time(), batch).await.unwrap();
    let state: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM sync_status), (SELECT COUNT(*) FROM reactions WHERE count=3),
         (SELECT COUNT(*) FROM reaction_history), (SELECT COUNT(*) FROM metadata
         WHERE key GLOB 'reaction_observed_us:1:44:*' AND value=$1)",
    )
    .bind(unchanged.and_utc().timestamp_micros().to_string())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state, (0, 3, 3, 3));
    sqlx::query("DROP TRIGGER reject_cursor")
        .execute(&pool)
        .await
        .unwrap();
    a.sweep(&mut client, time(), batch).await.unwrap();
    assert_eq!(client.starts, [0, 0]);
    let rows: Vec<(i64, i32)> =
        sqlx::query_as("SELECT message_id,count FROM reactions ORDER BY message_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(rows, [(7, 3), (8, 3), (9, 4)]);
    let history: Vec<(i64, i32, NaiveDateTime)> = sqlx::query_as(
        "SELECT message_id,count,observed_at FROM reaction_history WHERE source='backup'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(history, [(9, 4, after)]);
    let markers: Vec<(String, String)> = sqlx::query_as(
        "SELECT key,value FROM metadata WHERE key GLOB 'reaction_observed_us:*' ORDER BY key",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let expected = unchanged.and_utc().timestamp_micros().to_string();
    assert_eq!(
        markers,
        [
            ("reaction_observed_us:1:44:7".into(), expected.clone()),
            ("reaction_observed_us:1:44:8".into(), expected),
        ]
    );
    let cursor: i64 = sqlx::query_scalar("SELECT last_message_id FROM sync_status")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(cursor, 9);
}

#[tokio::test]
async fn deleting_a_chat_removes_only_its_watermarks_and_rolls_back_together() {
    let (db, pool, dir, a) = setup().await;
    let b = Archive::open(db, dir.path().into(), 55, 2, "Second")
        .await
        .unwrap();
    let mut client = Transport::new(vec![]);
    for (archive, chat) in [(&a, 44), (&a, 440), (&b, 44)] {
        let mut live = archive.listener();
        for id in [7, 8] {
            live.dispatch(
                &mut client,
                &user(chat),
                Update::New(Message {
                    reactions: Some(vec![]),
                    ..message(id)
                }),
                time(),
            )
            .await
            .unwrap();
        }
        live.flush(time()).await.unwrap();
    }
    // Underscores must match literally. A LIKE pattern would remove this key.
    sqlx::query("INSERT INTO metadata(key,value) VALUES('reactionXobservedYus:1:44:7','other')")
        .execute(&pool)
        .await
        .unwrap();

    for rollback in [true, false] {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("DELETE FROM messages WHERE account_id=1 AND chat_id=44")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("DELETE FROM chats WHERE account_id=1 AND id=44")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query(ta_backup::PURGE_REACTION_OBSERVATIONS)
            .bind(ta_backup::reaction_prefix(1, 44))
            .execute(&mut *tx)
            .await
            .unwrap();
        let keys: Vec<String> =
            sqlx::query_scalar("SELECT key FROM metadata WHERE key GLOB 'reaction*' ORDER BY key")
                .fetch_all(&mut *tx)
                .await
                .unwrap();
        assert_eq!(
            keys,
            [
                "reactionXobservedYus:1:44:7",
                "reaction_observed_us:1:440:7",
                "reaction_observed_us:1:440:8",
                "reaction_observed_us:2:44:7",
                "reaction_observed_us:2:44:8",
            ]
        );
        if rollback {
            tx.rollback().await.unwrap();
        } else {
            tx.commit().await.unwrap();
        }
        let state: (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT COUNT(*) FROM chats), (SELECT COUNT(*) FROM messages),
             (SELECT COUNT(*) FROM metadata WHERE key GLOB 'reaction_observed_us:*')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(state, if rollback { (3, 6, 6) } else { (2, 4, 4) });
    }
}

#[tokio::test]
async fn only_committed_complete_snapshots_advance_reaction_time() {
    let (_, pool, _dir, a) = setup().await;
    let mut client = Transport::new(vec![
        Message {
            reactions: Some(vec![]),
            ..message(7)
        },
        message(8),
        message(9),
    ]);
    let mut old = a.listener();
    let mut new = a.listener();
    let chat = user(44);
    let later = time() + TimeDelta::seconds(1);
    for id in 7..=9 {
        old.dispatch(
            &mut client,
            &chat,
            Update::Reactions(id, vec![("x".into(), 2)]),
            time(),
        )
        .await
        .unwrap();
    }
    // No parent yet. This observation must not block delivery for message 8.
    new.dispatch(&mut client, &chat, Update::Reactions(8, vec![]), later)
        .await
        .unwrap();
    new.flush(later).await.unwrap();
    client.observations = vec![later; 3];
    a.sweep(&mut client, later, 3.try_into().unwrap())
        .await
        .unwrap();

    // Roll back the first watermark when the second snapshot cannot be written.
    sqlx::raw_sql(
        "CREATE TRIGGER full BEFORE INSERT ON reactions WHEN NEW.message_id=8 AND NEW.count>2
         BEGIN SELECT RAISE(ABORT,'disk full'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    for event in [
        Update::Reactions(9, vec![]),
        Update::Reactions(8, vec![("x".into(), i32::MAX), ("x".into(), 1)]),
    ] {
        new.dispatch(&mut client, &chat, event, later)
            .await
            .unwrap();
    }
    assert!(matches!(new.flush(later).await, Err(Error::Database)));
    old.flush(later).await.unwrap();
    let live = async || -> Vec<(i64, i64)> {
        sqlx::query_as(
            "SELECT message_id,count FROM reactions WHERE removed_at IS NULL ORDER BY message_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    // As in 9.x, message 7's empty backup page left no stamp, so the older
    // listener confirmation still applies there.
    assert_eq!(live().await, [(7, 2), (8, 2), (9, 2)]);

    // The queue is intact. Committed, it advances the time, and the older
    // snapshot no longer counts. As in 9.x, equal emoji are added, and a sum
    // above 32 bits is no error. The limit on SQLite is v10's own: 9.16.2
    // limits the sum on PostgreSQL alone and stores all of it here.
    sqlx::raw_sql("DROP TRIGGER full")
        .execute(&pool)
        .await
        .unwrap();
    new.flush(later).await.unwrap();
    let committed = [(7, 2), (8, i64::from(i32::MAX))];
    assert_eq!(live().await, committed);
    for id in [8, 9] {
        let event = Update::Reactions(id, vec![("x".into(), 2)]);
        old.dispatch(&mut client, &chat, event, time())
            .await
            .unwrap();
    }
    old.flush(later).await.unwrap();
    assert_eq!(live().await, committed);
}

#[tokio::test]
async fn delayed_flush_preserves_newer_history_and_legacy_baseline() {
    let (_, pool, _dir, a) = setup().await;
    let mut client = Transport::new(vec![]);
    let mut old = a.listener();
    let mut new = a.listener();
    let chat = user(44);
    let later = time() + TimeDelta::seconds(1);
    old.dispatch(&mut client, &chat, Update::New(message(7)), time())
        .await
        .unwrap();
    sqlx::query("INSERT INTO reactions(account_id,chat_id,message_id,emoji,count,created_at) VALUES(1,44,7,'x',3,'2024-01-01 01:00:00.000000')").execute(&pool).await.unwrap();
    old.dispatch(
        &mut client,
        &chat,
        Update::Reactions(7, vec![("x".into(), 2)]),
        time(),
    )
    .await
    .unwrap();
    new.dispatch(&mut client, &chat, Update::Reactions(7, vec![]), later)
        .await
        .unwrap();
    new.flush(later).await.unwrap();
    old.flush(later + TimeDelta::seconds(1)).await.unwrap();
    let history: Vec<(i32, Option<i32>, String)> =
        sqlx::query_as("SELECT count,previous_count,source FROM reaction_history ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        history,
        [
            (3, None, "baseline".into()),
            (0, Some(3), "listener".into())
        ]
    );
    let mut incoming = message(8);
    incoming.reactions = Some(vec![("z".into(), 4)]);
    old.dispatch(
        &mut client,
        &chat,
        Update::Reactions(8, vec![("z".into(), 1)]),
        time(),
    )
    .await
    .unwrap();
    old.dispatch(&mut client, &chat, Update::New(incoming), later)
        .await
        .unwrap();
    old.flush(later).await.unwrap();
    let count: i32 = sqlx::query_scalar("SELECT count FROM reactions WHERE message_id=8")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 4);
}

#[cfg(unix)]
#[tokio::test]
async fn restore_broken_managed_link_from_another_shard() {
    let (_, pool, dir, a) = setup().await;
    let root = dir.path();
    for folder in ["44", "_shared/01", "_shared/02"] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    let path = root.join("44/123_scan.bin");
    std::os::unix::fs::symlink("../_shared/01/123_scan.bin", &path).unwrap();
    std::fs::write(root.join("_shared/02/123_scan.bin"), [1, 2, 3]).unwrap();
    let mut first = message(7);
    first.document = Some(Document {
        id: 123,
        name: "scan.bin".into(),
        size: 3,
        mime_type: "application/octet-stream".into(),
    });
    let mut client = Transport::new(vec![first]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    assert_eq!(client.transfers, 0);
    assert_eq!(std::fs::read(path).unwrap(), [1, 2, 3]);
    assert_eq!(
        sqlx::query_scalar::<_, i32>("SELECT downloaded FROM media")
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );
}

#[cfg(unix)]
#[tokio::test]
async fn failed_reuse_still_demotes_a_missing_file() {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;
    let (_, pool, dir, a) = setup().await;
    let root = dir.path();
    // Create the chat with a first page.
    let mut client = Transport::new(vec![message(1)]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    // A downloaded row whose chat link points at a missing shard, while an
    // identical blob sits in another shard that cannot be linked back.
    for folder in ["44", "_shared/01", "_shared/02"] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    std::os::unix::fs::symlink("../_shared/01/123_scan.bin", root.join("44/123_scan.bin")).unwrap();
    std::fs::write(root.join("_shared/02/123_scan.bin"), [1, 2, 3]).unwrap();
    let hash = hex::encode(Sha256::digest([1, 2, 3]));
    sqlx::query(
        "INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
         VALUES (1,44,7,'2025-01-01 00:00:00.000000','',0,0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,telegram_file_id,file_path,
            file_name,file_size,content_hash,downloaded)
         VALUES (1,'44_7_document',44,7,'document','123','44/123_scan.bin','123_scan.bin',3,$1,1)",
    )
    .bind(&hash)
    .execute(&pool)
    .await
    .unwrap();
    let locked = root.join("_shared/01");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let mut seven = message(7);
    seven.document = Some(Document {
        id: 123,
        name: "scan.bin".into(),
        size: 3,
        mime_type: "application/octet-stream".into(),
    });
    let mut client = Transport::new(vec![seven]);
    let result = a.sweep(&mut client, time(), 1.try_into().unwrap()).await;
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    result.unwrap();
    // The file is still gone, so the pending pass must see the row again.
    let downloaded: i32 = sqlx::query_scalar("SELECT downloaded FROM media WHERE message_id=7")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(downloaded, 0);
}

fn attachment(message_id: i64, file: i64) -> Message {
    Message {
        document: Some(Document {
            id: file,
            name: "sample.bin".into(),
            size: 3,
            mime_type: "application/octet-stream".into(),
        }),
        ..message(message_id)
    }
}

fn metadata(file: i64, reason: Option<&'static str>) -> ta_backup::HistoryMetadata {
    ta_backup::HistoryMetadata {
        raw: ta_backup::Formatting::default().raw(),
        media: Some(ta_backup::MediaMetadata {
            kind: "video",
            file_id: Some(file),
            size: Some(3),
            width: Some(12),
            name: Some(format!("{file}_sample.bin")),
            skip_reason: reason,
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[tokio::test]
async fn failed_files_commit_with_history_and_leave_the_pending_budget_intact() {
    let (_, pool, dir, archive) = setup().await;
    let mut client = Transport::new(vec![
        attachment(7, 71),
        attachment(8, 72),
        attachment(9, 73),
        message(10),
    ]);
    client.metadata = Some(metadata(71, None));
    client.downloads.extend([
        Err(Error::Client),
        Err(Error::ShortDownload),
        Ok(vec![1]),
        Ok(vec![1, 2, 3, 4]),
        Err(Error::Storage),
    ]);
    archive
        .sweep(&mut client, time(), 4.try_into().unwrap())
        .await
        .unwrap();
    assert_eq!(client.transfers, 5);
    let state: (i64, i32, i64) = sqlx::query_as(
        "SELECT last_message_id,message_count,(SELECT COUNT(*) FROM messages) FROM sync_status",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state, (10, 4, 4));
    let rows: Vec<(String, String, Option<i32>)> = sqlx::query_as(
        "SELECT telegram_file_id,type,width FROM media WHERE downloaded=0 AND download_attempts=0
         AND file_path IS NULL AND content_hash IS NULL AND skip_reason IS NULL ORDER BY message_id"
    ).fetch_all(&pool).await.unwrap();
    assert_eq!(
        rows,
        [
            ("71".into(), "video".into(), Some(12)),
            ("72".into(), "document".into(), None),
            ("73".into(), "document".into(), None),
        ]
    );
    assert_eq!(std::fs::read_dir(dir.path().join("44")).unwrap().count(), 0);
}

/// 9.16.2's one line for a file that the disk refuses, with the kind of the
/// error. A failure of the client has its line there.
#[tokio::test]
async fn a_file_that_the_disk_refuses_is_one_line_with_its_kind() {
    enum Case {
        Blocked,
        Fails(Error),
        Short,
        Client,
    }
    let kind = |k| Case::Fails(Error::Io(k));
    for (case, cause) in [
        (Case::Blocked, Some("I/O error (AlreadyExists)")),
        (
            kind(std::io::ErrorKind::StorageFull),
            Some("I/O error (StorageFull)"),
        ),
        (Case::Short, Some("incomplete document")),
        (Case::Client, None),
    ] {
        let (_, pool, dir, archive) = setup().await;
        let mut client = Transport::new(vec![attachment(7, 71)]);
        client.metadata = Some(metadata(71, None));
        match case {
            Case::Blocked => std::fs::write(dir.path().join("44"), b"").unwrap(),
            Case::Fails(e) => client.downloads.push_back(Err(e)),
            Case::Client => client.downloads.push_back(Err(Error::Client)),
            Case::Short => client
                .downloads
                .extend((0..4).map(|_| Err(Error::ShortDownload))),
        }
        let log = ta_say::capture();
        archive
            .sweep(&mut client, time(), 1.try_into().unwrap())
            .await
            .unwrap();
        let mut said = log.take();
        said.retain(|line| line.contains("download"));
        let line =
            |c| format!("ERROR - telegram_archive.telegram_backup - Error downloading media: {c}");
        assert_eq!(said, cause.map(line).into_iter().collect::<Vec<_>>());
        let row: (i32, i32) = sqlx::query_as("SELECT downloaded,download_attempts FROM media")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row, (0, 0));
    }
}

/// The line names the folder that this user cannot write, never the file or
/// the chat id in the path of a chat folder.
#[cfg(unix)]
#[tokio::test]
async fn a_folder_that_refuses_a_file_is_named_once() {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let bucket = format!("_shared/{}", &hex::encode(Sha256::digest([1, 2, 3]))[..2]);
    // A first archive tells the name of the shared file.
    let (_, _, dir, archive) = setup().await;
    let mut client = Transport::new(vec![attachment(7, 71)]);
    client.metadata = Some(metadata(71, None));
    archive
        .sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let mut shared = std::fs::read_dir(dir.path().join(&bucket)).unwrap();
    let name = shared.next().unwrap().unwrap().file_name();
    let in_bucket = format!("/{bucket}");
    for (locked, place, short) in [
        ("", "", false),
        ("_shared", "/_shared", false),
        (bucket.as_str(), in_bucket.as_str(), false),
        // The empty file of a killed run is there and cannot be filled.
        (bucket.as_str(), in_bucket.as_str(), true),
        ("44", "", false),
    ] {
        let (_, _, dir, archive) = setup().await;
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(locked)).unwrap();
        if short {
            std::fs::write(root.join(locked).join(&name), b"").unwrap();
        }
        let mode = |n| {
            std::fs::set_permissions(root.join(locked), std::fs::Permissions::from_mode(n)).unwrap()
        };
        mode(0o555);
        let probe = root.join(locked).join("probe");
        if std::fs::write(&probe, b"").is_ok() {
            std::fs::remove_file(probe).unwrap();
            eprintln!("skipped: root can write every folder");
            return;
        }
        let mut client = Transport::new(vec![attachment(7, 71)]);
        client.metadata = Some(metadata(71, None));
        let log = ta_say::capture();
        let swept = archive
            .sweep(&mut client, time(), 1.try_into().unwrap())
            .await;
        mode(0o755);
        swept.unwrap();
        let mut said = log.take();
        said.retain(|line| line.contains("downloading"));
        let place = format!("{}{place}", root.display());
        let place = if locked == "44" {
            format!("a folder in {place}")
        } else {
            place
        };
        let uid = root.metadata().unwrap().uid();
        assert_eq!(
            said,
            [format!(
                "ERROR - telegram_archive.telegram_backup - Error downloading media: I/O error (PermissionDenied) in {place}. This program runs as UID {uid}, and that user must be able to read and write this folder and its files."
            )],
            "{locked} {short}"
        );
    }
}

#[tokio::test]
async fn cancellation_during_download_rolls_back_the_batch() {
    let (_, pool, _dir, archive) = setup().await;
    let mut client = Transport::new(vec![message(6), attachment(7, 71)]);
    client.downloads.push_back(Err(Error::Interrupted));
    assert!(matches!(
        archive
            .sweep(&mut client, time(), 2.try_into().unwrap())
            .await,
        Err(Error::Interrupted)
    ));
    let counts: (i64, i64) =
        sqlx::query_as("SELECT (SELECT COUNT(*) FROM messages),(SELECT COUNT(*) FROM sync_status)")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(counts, (0, 0));
}

#[tokio::test]
async fn failed_recovery_keeps_the_gap_message_and_clears_an_obsolete_skip() {
    let (_, pool, _dir, archive) = setup().await;
    let mut client = Transport::new(vec![message(10)]);
    archive
        .sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let file = attachment(7, 71);
    for reason in [Some("filtered"), Some("oversize"), None] {
        client.metadata = Some(metadata(71, reason));
        if reason.is_none() {
            client.downloads.push_back(Err(Error::Client));
        }
        let prepared = archive
            .prepare_recovery(44, file.clone(), &mut client)
            .await
            .unwrap();
        archive.recover(44, &[prepared], time()).await.unwrap();
        let row: (i64, i32, Option<String>, i32, i32) = sqlx::query_as(
            "SELECT last_message_id,message_count,skip_reason,download_attempts,downloaded
             FROM sync_status JOIN media USING(account_id,chat_id) WHERE message_id=7",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row, (10, 1, reason.map(str::to_owned), 0, 0));
    }
    assert_eq!(client.transfers, 1);
}

#[tokio::test]
async fn delayed_download_fills_only_its_own_version_after_a_filtered_edit() {
    let (_, pool, _dir, archive) = setup().await;
    let mut client = Transport::new(vec![]);
    let mut listener = archive.listener();
    let original = attachment(7, 71);
    client
        .downloads
        .extend([Err(Error::Client), Ok(vec![1, 2, 3])]);
    // A failed gap recovery leaves file 71 pending with a spent budget.
    let mut first = Transport::new(vec![message(1)]);
    archive
        .sweep(&mut first, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let seed = archive
        .prepare_recovery(44, original.clone(), &mut client)
        .await
        .unwrap();
    archive.recover(44, &[seed], time()).await.unwrap();
    let spent = sqlx::query(
        "UPDATE media SET download_attempts=5 WHERE telegram_file_id='71' AND downloaded=0",
    )
    .execute(&pool)
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(spent, 1);
    let late = archive
        .prepare_recovery(44, original, &mut client)
        .await
        .unwrap();
    let later = time() + TimeDelta::seconds(2);
    let mut edit = message(7);
    edit.edit_date = Some(later);
    client.metadata = Some(metadata(72, Some("filtered")));
    listener
        .dispatch(&mut client, &user(44), Update::Edit(edit), later)
        .await
        .unwrap();
    let versions = "SELECT COUNT(*) FROM media_versions WHERE telegram_file_id='71'";
    let kept: (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*),SUM(downloaded) FROM media_versions WHERE telegram_file_id='71'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(kept, (1, 0));
    archive.recover(44, &[late], later).await.unwrap();
    // The late completion filled that same version.
    let count: i64 = sqlx::query_scalar(versions).fetch_one(&pool).await.unwrap();
    assert_eq!(count, 1);
    let row: (String, String, String, i32, i32) = sqlx::query_as(
        "SELECT telegram_file_id,type,skip_reason,downloaded,download_attempts FROM media",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row, ("72".into(), "video".into(), "filtered".into(), 0, 0));
    let path: String = sqlx::query_scalar(
        "SELECT file_path FROM media_versions WHERE telegram_file_id='71' AND downloaded=1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(std::fs::read(path).unwrap(), [1, 2, 3]);
    assert_eq!(client.transfers, 2);
}

#[cfg(unix)]
#[tokio::test]
async fn renamed_file_restores_all_old_links_only_after_hash_validation() {
    let (_, pool, dir, archive) = setup().await;
    let mut client = Transport::new(vec![attachment(7, 71)]);
    archive
        .sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let old = dir.path().join("44/71_sample.bin");
    let link = std::fs::read_link(&old).unwrap();
    let other = dir.path().join("44/alias.bin");
    std::os::unix::fs::symlink(&link, &other).unwrap();
    std::fs::remove_file(old.canonicalize().unwrap()).unwrap();
    let mut renamed = attachment(7, 71);
    renamed.document.as_mut().unwrap().name = "renamed.bin".into();
    client
        .downloads
        .extend([Err(Error::Client), Ok(vec![4, 5, 6]), Ok(vec![1, 2, 3])]);
    for complete in [false, false, true] {
        let prepared = archive
            .prepare_recovery(44, renamed.clone(), &mut client)
            .await
            .unwrap();
        archive.recover(44, &[prepared], time()).await.unwrap();
        let (path, downloaded): (String, i32) =
            sqlx::query_as("SELECT file_path,downloaded FROM media WHERE content_hash IS NOT NULL")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(path.ends_with("44/71_sample.bin"));
        assert_eq!(downloaded, i32::from(complete));
        assert_eq!(std::fs::read_link(&old).unwrap(), link);
        assert_eq!(other.exists(), complete);
    }
    assert_eq!(std::fs::read(other).unwrap(), [1, 2, 3]);
}

#[tokio::test]
async fn inconsistent_transfer_identity_or_size_cannot_publish_bytes() {
    let (_, pool, _dir, archive) = setup().await;
    let mut client = Transport::new(vec![message(10)]);
    archive
        .sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    // Refuse contradictory identities before recording either file as pending.
    client.metadata = Some(metadata(72, None));
    assert!(matches!(
        archive
            .prepare_recovery(44, attachment(7, 71), &mut client)
            .await,
        Err(Error::Invalid)
    ));
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM media")
            .fetch_one(&pool)
            .await
            .unwrap(),
        0
    );
    // A known identity with inconsistent length can be retried safely.

    let mut fields = metadata(71, None);
    fields.media.as_mut().unwrap().size = Some(4);
    client.metadata = Some(fields);
    let prepared = archive
        .prepare_recovery(44, attachment(8, 71), &mut client)
        .await
        .unwrap();
    archive.recover(44, &[prepared], time()).await.unwrap();
    assert_eq!(client.transfers, 0);
    let pending: Vec<(String,i64)> = sqlx::query_as(
        "SELECT telegram_file_id,file_size FROM media WHERE downloaded=0 AND file_path IS NULL ORDER BY message_id"
    ).fetch_all(&pool).await.unwrap();
    assert_eq!(pending, [("71".into(), 4)]);
}

#[tokio::test]
async fn delayed_failure_and_tighter_filter_leave_repaired_file_complete() {
    let (_, pool, _dir, archive) = setup().await;
    let file = attachment(7, 71);
    let mut client = Transport::new(vec![file.clone()]);
    archive
        .sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let path: String = sqlx::query_scalar("SELECT file_path FROM media")
        .fetch_one(&pool)
        .await
        .unwrap();
    std::fs::remove_file(std::fs::canonicalize(&path).unwrap()).unwrap();
    client
        .downloads
        .extend([Err(Error::Client), Ok(vec![1, 2, 3])]);
    let failure = archive
        .prepare_recovery(44, file.clone(), &mut client)
        .await
        .unwrap();
    let repaired = archive
        .prepare_recovery(44, file.clone(), &mut client)
        .await
        .unwrap();
    archive.recover(44, &[repaired], time()).await.unwrap();
    client.metadata = Some(metadata(71, Some("oversize")));
    let skipped = archive
        .prepare_recovery(44, file, &mut client)
        .await
        .unwrap();
    archive
        .recover(44, &[failure, skipped], time())
        .await
        .unwrap();
    let row: (String, i32, Option<String>) =
        sqlx::query_as("SELECT file_path,downloaded,skip_reason FROM media")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row, (path.clone(), 1, None));
    assert_eq!(std::fs::read(path).unwrap(), [1, 2, 3]);
}

#[tokio::test]
async fn short_first_live_download_waits_for_history_to_create_the_attachment() {
    let (_, pool, _dir, archive) = setup().await;
    let mut client = Transport::new(vec![attachment(7, 60)]);
    archive
        .listener()
        .dispatch(
            &mut client,
            &user(44),
            Update::New(attachment(7, 60)),
            time(),
        )
        .await
        .unwrap();
    let rows: (i64, i64) =
        sqlx::query_as("SELECT (SELECT count(*) FROM messages), (SELECT count(*) FROM media)")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows, (1, 0));
    let later = time() + TimeDelta::hours(1);
    archive
        .sweep(&mut client, later, 1.try_into().unwrap())
        .await
        .unwrap();
    let row: (i32, chrono::NaiveDateTime) =
        sqlx::query_as("SELECT downloaded, created_at FROM media WHERE message_id = 7")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row, (1, later));
    assert_eq!(client.transfers, 2);
}

#[tokio::test]
async fn forum_rpc_failures_keep_history_and_retry_short_documents_after_live_insert() {
    let (_, pool, _dir, a) = setup().await;
    let mut row = message(7);
    row.document = Some(Document {
        id: 123,
        name: "scan.bin".into(),
        size: 10,
        mime_type: "application/octet-stream".into(),
    });
    let mut client = Transport::new(vec![row, message(9)]);
    client.forum = true;
    a.listener()
        .dispatch(&mut client, &user(44), Update::New(message(7)), time())
        .await
        .unwrap();
    client.metadata = Some(ta_backup::HistoryMetadata {
        raw: serde_json::json!({"entities":[]}),
        pinned: true,
        ..Default::default()
    });
    a.sweep(&mut client, time(), 2.try_into().unwrap())
        .await
        .unwrap();
    assert_eq!(
        (client.topic_calls, client.pin_calls, client.transfers),
        (2, 1, 3)
    );
    let state: (i64, i64, i32, String) = sqlx::query_as(
        "SELECT s.last_message_id,m.file_size,m.downloaded,m.telegram_file_id FROM sync_status s
         JOIN media m ON m.account_id=s.account_id AND m.chat_id=s.chat_id
         WHERE s.chat_id=44 AND m.message_id=7",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state, (9, 10, 0, "123".into()));
}

#[tokio::test]
async fn live_replacement_retains_video_type_and_dimensions() {
    let (_, pool, _dir, a) = setup().await;
    let video = |id| Message {
        edit_date: (id == 62).then(|| time() + TimeDelta::seconds(5)),
        document: Some(Document {
            id,
            name: "clip.mp4".into(),
            size: 3,
            mime_type: "video/mp4".into(),
        }),
        ..message(7)
    };
    let fields = |id| {
        Some(ta_backup::HistoryMetadata {
            raw: serde_json::json!({"entities":[]}),
            media: Some(ta_backup::MediaMetadata {
                kind: "video",
                file_id: Some(id),
                width: Some(640),
                height: Some(360),
                duration: Some(7),
                ..Default::default()
            }),
            ..Default::default()
        })
    };
    let mut client = Transport::new(vec![video(61)]);
    client.metadata = fields(61);
    a.sweep(&mut client, time(), 2.try_into().unwrap())
        .await
        .unwrap();
    client.metadata = fields(62);
    a.listener()
        .dispatch(
            &mut client,
            &user(44),
            Update::Edit(video(62)),
            time() + TimeDelta::seconds(6),
        )
        .await
        .unwrap();
    let state: (String, String, i32, i32, i32, i32) = sqlx::query_as(
        "SELECT id,type,width,height,duration,downloaded FROM media WHERE telegram_file_id='62'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        state,
        ("44_7_video_v1".into(), "video".into(), 640, 360, 7, 1)
    );
}

#[tokio::test]
async fn unavailable_folders_keep_membership_while_history_advances() {
    let (_db, pool, _dir, archive) = setup().await;
    let batch = 1.try_into().unwrap();
    archive
        .sweep(&mut Transport::new(vec![message(7)]), time(), batch)
        .await
        .unwrap();
    let mut next = Transport::new(vec![message(8)]);
    next.folders_unavailable = true;
    archive.sweep(&mut next, time(), batch).await.unwrap();
    let state: (i64, i64, i64) = sqlx::query_as(
        "SELECT last_message_id,
        (SELECT count(*) FROM chat_folders WHERE id=4),
        (SELECT count(*) FROM chat_folder_members WHERE folder_id=4 AND chat_id=44)
        FROM sync_status WHERE chat_id=44",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(state, (8, 1, 1));
}

// As in 9.x, topics, pins and folders never fail a chat or the backup. Only
// a stop and a rejected session end it there.
#[tokio::test]
async fn an_error_in_topics_pins_or_folders_costs_only_that_step() {
    for step in ["topics", "pins", "folders"] {
        for (error, ends) in [
            ((|| Error::Invalid) as Failure, false),
            (|| Error::Storage, false),
            (|| Error::Flood(4000), false),
            (|| Error::Interrupted, true),
            (|| Error::Unauthorized, true),
        ] {
            let (_db, pool, _dir, a) = setup().await;
            let mut client = Transport::new(vec![message(1), message(2)]);
            client.chats = vec![43, 44];
            client.forum = step == "topics";
            client.step = Some((step, error));
            let result = a.sweep(&mut client, time(), 1.try_into().unwrap()).await;
            assert_eq!(result.is_err(), ends, "{step} {:?}: {result:?}", error());
            if ends {
                continue;
            }
            let state: (i64, i64, i64) = sqlx::query_as(
                "SELECT (SELECT COUNT(*) FROM messages),
                    (SELECT COUNT(*) FROM sync_status WHERE last_message_id=2),
                    (SELECT COUNT(*) FROM metadata WHERE key='cached_stats')",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(state, (4, 2, 1), "{step} {:?}", error());
        }
    }
}

#[tokio::test]
async fn a_folder_icon_is_stored_changed_and_removed() {
    let (_db, pool, _dir, archive) = setup().await;
    let long = "x".repeat(51);
    for (id, icon, stored) in [
        (7, Some("🐱"), Some("🐱")),
        (8, Some("🎓"), Some("🎓")),
        // As in 9.16.2, only PostgreSQL cuts it: `every_text_column_takes_a_bad_value_on_postgres`.
        (9, Some(long.as_str()), Some(long.as_str())),
        (10, None, None),
    ] {
        let mut client = Transport::new(vec![message(id)]);
        client.folder_icon = icon.map(Into::into);
        archive
            .sweep(&mut client, time(), 1.try_into().unwrap())
            .await
            .unwrap();
        let icon: Option<String> = sqlx::query_scalar("SELECT emoticon FROM chat_folders")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(icon.as_deref(), stored);
    }
}

#[tokio::test]
async fn folder_refresh_repairs_an_existing_null_ref() {
    let (_db, pool, _dir, archive) = setup().await;
    let batch = 1.try_into().unwrap();
    archive
        .sweep(&mut Transport::new(vec![message(7)]), time(), batch)
        .await
        .unwrap();
    sqlx::query("UPDATE chat_folders SET ref=NULL WHERE account_id=1 AND id=4")
        .execute(&pool)
        .await
        .unwrap();
    archive
        .sweep(&mut Transport::new(vec![message(8)]), time(), batch)
        .await
        .unwrap();
    let reference: Option<String> =
        sqlx::query_scalar("SELECT ref FROM chat_folders WHERE account_id=1 AND id=4")
            .fetch_one(&pool)
            .await
            .unwrap();
    let reference = reference.unwrap();
    assert_eq!(reference.len(), 22);
    assert!(
        reference
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    );
}

fn fields(raw: serde_json::Value) -> Option<ta_backup::HistoryMetadata> {
    Some(ta_backup::HistoryMetadata {
        raw,
        ..Default::default()
    })
}

fn doc(id: i64, size: u64) -> Document {
    Document {
        id,
        name: "scan.pdf".into(),
        size,
        mime_type: "application/pdf".into(),
    }
}

#[tokio::test]
async fn recovery_keeps_history_metadata_and_rejects_another_scope() {
    let (db, pool, dir, a) = setup().await;
    let mut client = Transport::new(vec![]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    client.metadata = Some(ta_backup::HistoryMetadata {
        raw: serde_json::json!({"entities": []}),
        top: Some(3),
        sender: Some(ta_backup::SenderProfile {
            first: Some("Profiled".into()),
            ..Default::default()
        }),
        ..Default::default()
    });
    let prepared = a
        .prepare_recovery(44, message(7), &mut client)
        .await
        .unwrap();
    // Another chat or another account must not receive the prepared row.
    let b = Archive::open(db, dir.path().into(), 55, 2, "Second")
        .await
        .unwrap();
    for result in [
        a.recover(45, std::slice::from_ref(&prepared), time()).await,
        b.recover(44, std::slice::from_ref(&prepared), time()).await,
    ] {
        assert!(matches!(result, Err(Error::Invalid)));
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    a.recover(44, &[prepared], time()).await.unwrap();
    let row: (Option<i64>, String) = sqlx::query_as(
        "SELECT reply_to_top_id,(SELECT first_name FROM users WHERE id=44) FROM messages WHERE id=7",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row, (Some(3), "Profiled".into()));
}

// As 9.x does, a sender profile that drops a field clears it, and a deleted
// profile keeps the archived identity.
#[tokio::test]
async fn a_sender_profile_clears_a_removed_field_and_a_deleted_one_keeps_it() {
    let (_, pool, _dir, a) = setup().await;
    let mut client = Transport::new(vec![]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let name = |v: &str| Some(v.to_owned());
    let full = ta_backup::SenderProfile {
        first: name("Example"),
        last: name("Person"),
        username: name("example"),
        phone: name("100"),
        ..Default::default()
    };
    let deleted = ta_backup::SenderProfile {
        deleted: true,
        ..Default::default()
    };
    let partial = ta_backup::SenderProfile {
        first: name("Example"),
        ..Default::default()
    };
    let read = async || -> (String, Option<String>, Option<String>, Option<String>) {
        sqlx::query_as("SELECT first_name,last_name,username,phone FROM users WHERE id=44")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    for (id, profile) in [(7, full), (8, deleted), (9, partial)] {
        client.metadata = Some(ta_backup::HistoryMetadata {
            raw: serde_json::json!({"entities": []}),
            sender: Some(profile),
            ..Default::default()
        });
        let prepared = a
            .prepare_recovery(44, message(id), &mut client)
            .await
            .unwrap();
        a.recover(44, &[prepared], time()).await.unwrap();
        let expected = match id {
            9 => ("Example".into(), None, None, None),
            _ => (
                "Example".into(),
                name("Person"),
                name("example"),
                name("100"),
            ),
        };
        assert_eq!(read().await, expected, "after message {id}");
    }
}

#[tokio::test]
async fn partial_live_reactions_never_remove_omitted_reactions() {
    let (_, pool, _dir, a) = setup().await;
    let mut client = Transport::new(vec![Message {
        reactions: Some(vec![("x".into(), 2)]),
        ..message(7)
    }]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let chat = user(44);
    let mut live = a.listener();
    let partial = |reactions: Vec<(String, i32)>, sec| {
        let message = Message {
            reactions: Some(reactions),
            edit_date: Some(time() + TimeDelta::seconds(sec)),
            ..message(7)
        };
        if sec == 1 {
            Update::New(message)
        } else {
            Update::Edit(message)
        }
    };
    for (reactions, sec) in [(vec![], 1), (vec![("y".into(), 1)], 2)] {
        client.metadata = Some(ta_backup::HistoryMetadata {
            raw: serde_json::json!({"entities": []}),
            reactions_min: true,
            ..Default::default()
        });
        let at = time() + TimeDelta::seconds(sec);
        live.dispatch(&mut client, &chat, partial(reactions, sec), at)
            .await
            .unwrap();
        live.flush(at).await.unwrap();
    }
    let active = || {
        sqlx::query_as::<_, (String, i32)>(
            "SELECT emoji,count FROM reactions WHERE removed_at IS NULL ORDER BY emoji",
        )
        .fetch_all(&pool)
    };
    assert_eq!(active().await.unwrap(), [("x".into(), 2)]);
    // A complete empty snapshot still clears the set.
    let at = time() + TimeDelta::seconds(3);
    live.dispatch(&mut client, &chat, Update::Reactions(7, vec![]), at)
        .await
        .unwrap();
    live.flush(at).await.unwrap();
    assert!(active().await.unwrap().is_empty());
}

#[tokio::test]
async fn live_custom_reactions_register_their_documents() {
    let (_, pool, _dir, a) = setup().await;
    let mut client = Transport::new(vec![]);
    let chat = user(44);
    let mut live = a.listener();
    let edited = Message {
        reactions: Some(vec![("custom_124".into(), 1)]),
        edit_date: Some(time() + TimeDelta::seconds(1)),
        ..message(7)
    };
    for event in [
        Update::New(Message {
            reactions: Some(vec![("custom_123".into(), 1)]),
            ..message(7)
        }),
        Update::Edit(edited),
        Update::Reactions(7, vec![("custom_125".into(), 2)]),
    ] {
        live.dispatch(&mut client, &chat, event, time())
            .await
            .unwrap();
        live.flush(time()).await.unwrap();
    }
    let ids: Vec<i64> = sqlx::query_scalar("SELECT document_id FROM custom_emoji ORDER BY 1")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(ids, [123, 124, 125]);
}

#[tokio::test]
async fn live_edit_adds_the_first_attachment_without_a_media_version() {
    let (_, pool, _dir, a) = setup().await;
    let mut client = Transport::new(vec![message(7)]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    client.transfers = 1; // The next transfer is complete.
    a.listener()
        .dispatch(
            &mut client,
            &user(44),
            Update::Edit(Message {
                document: Some(doc(70, 3)),
                edit_date: Some(time() + TimeDelta::seconds(1)),
                ..message(7)
            }),
            time() + TimeDelta::seconds(2),
        )
        .await
        .unwrap();
    let row: (String, i32, i64) = sqlx::query_as(
        "SELECT telegram_file_id,downloaded,(SELECT COUNT(*) FROM media_versions) FROM media",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row, ("70".into(), 1, 0));
    assert_eq!(client.transfers, 2);
}

#[tokio::test]
async fn redelivered_replacement_completes_a_pending_transfer_once() {
    let (_, pool, _dir, a) = setup().await;
    let attachment = |id, sec| Message {
        edit_date: (sec != 0).then(|| time() + TimeDelta::seconds(sec)),
        document: Some(doc(id, 3)),
        ..message(7)
    };
    let mut client = Transport::new(vec![attachment(60, 0)]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    client.transfers = 0; // The first transfer is short.
    let mut live = a.listener();
    for _ in 0..3 {
        live.dispatch(
            &mut client,
            &user(44),
            Update::Edit(attachment(61, 10)),
            time() + TimeDelta::hours(1),
        )
        .await
        .unwrap();
    }
    assert_eq!(client.transfers, 2);
    let row: (String, i32, i64) = sqlx::query_as(
        "SELECT telegram_file_id,downloaded,(SELECT COUNT(*) FROM media_versions) FROM media",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row, ("61".into(), 1, 1));
}

#[tokio::test]
async fn replacement_completion_keys_metadata_by_the_document() {
    let (_, pool, _dir, a) = setup().await;
    let media = |file_id| ta_backup::HistoryMetadata {
        raw: serde_json::json!({"entities": []}),
        media: Some(ta_backup::MediaMetadata {
            kind: "document",
            file_id,
            ..Default::default()
        }),
        ..Default::default()
    };
    let attachment = |id, sec| Message {
        edit_date: (sec != 0).then(|| time() + TimeDelta::seconds(sec)),
        document: Some(doc(id, 1)),
        ..message(7)
    };
    let mut client = Transport::new(vec![attachment(61, 0)]);
    client.metadata = Some(media(Some(61)));
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let mut live = a.listener();
    // An explicit metadata ID must name the transferred document.
    client.metadata = Some(media(Some(99)));
    assert!(matches!(
        live.dispatch(
            &mut client,
            &user(44),
            Update::Edit(attachment(62, 5)),
            time()
        )
        .await,
        Err(Error::Invalid)
    ));
    client.metadata = Some(media(None));
    client.downloads.push_back(Ok(vec![2]));
    live.dispatch(
        &mut client,
        &user(44),
        Update::Edit(attachment(62, 5)),
        time(),
    )
    .await
    .unwrap();
    let row: (String, i32) =
        sqlx::query_as("SELECT telegram_file_id,downloaded FROM media WHERE message_id=7")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row, ("62".into(), 1));
}

#[tokio::test]
async fn stored_names_reuse_files_only_for_the_same_document() {
    let (_, pool, _dir, a) = setup().await;
    let named = |name: &str| ta_backup::HistoryMetadata {
        raw: serde_json::json!({"entities": []}),
        media: Some(ta_backup::MediaMetadata {
            kind: "document",
            name: Some(name.into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut client = Transport::new(vec![]);
    client.transfers = 1; // Every transfer below is complete.
    for (id, name) in [
        (80, "80_legacy.pdf"),
        (81, "80_legacy.pdf"),
        (82, "scan.pdf"),
        (83, "83_bad\0name.pdf"),
    ] {
        client.messages.push(Message {
            document: Some(doc(id, 3)),
            ..message(id)
        });
        client.metadata = Some(named(name));
        a.sweep(&mut client, time(), 1.try_into().unwrap())
            .await
            .unwrap();
    }
    // Each document has its own transfer. None reuses another's bytes.
    assert_eq!(client.transfers, 5);
    let names: Vec<String> = sqlx::query_scalar("SELECT file_name FROM media ORDER BY message_id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(
        names,
        ["80_legacy.pdf", "81_scan.pdf", "82_scan.pdf", "83_scan.pdf"]
    );
}

#[tokio::test]
async fn hidden_replacements_keep_every_distinct_block_tree() {
    let (_, pool, _dir, a) = setup().await;
    let tree = |n: i32| serde_json::json!({"entities": [], "rich_message": {"blocks": [{"type": "text", "n": n}]}});
    let hidden = |n| ta_backup::HistoryMetadata {
        raw: tree(n),
        hidden: true,
        ..Default::default()
    };
    let attachment = |id, sec| Message {
        edit_date: (sec != 0).then(|| time() + TimeDelta::seconds(sec)),
        document: Some(doc(id, 1)),
        ..message(7)
    };
    let mut client = Transport::new(vec![attachment(60, 0)]);
    client.metadata = Some(hidden(0));
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let mut live = a.listener();
    for n in 1..=3 {
        client.metadata = Some(hidden(n));
        live.dispatch(
            &mut client,
            &user(44),
            Update::Edit(attachment(60 + i64::from(n), i64::from(n))),
            time() + TimeDelta::hours(1),
        )
        .await
        .unwrap();
    }
    let trees: Vec<String> =
        sqlx::query_scalar("SELECT rich_message FROM message_versions ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let trees: Vec<serde_json::Value> = trees
        .iter()
        .map(|t| serde_json::from_str(t).unwrap())
        .collect();
    assert_eq!(
        trees,
        (0..3)
            .map(|n| tree(n)["rich_message"].clone())
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn delayed_history_preview_never_becomes_the_latest_snapshot() {
    let (_, pool, _dir, a) = setup().await;
    let preview = |url: &str| fields(serde_json::json!({"entities": [], "webpage": {"url": url}}));
    let mut client = Transport::new(vec![message(7)]);
    let mut live = a.listener();
    let chat = user(44);
    client.metadata = preview("x");
    live.dispatch(&mut client, &chat, Update::New(message(7)), time())
        .await
        .unwrap();
    let newer = time() + TimeDelta::seconds(10);
    client.metadata = preview("b");
    live.dispatch(
        &mut client,
        &chat,
        Update::Edit(Message {
            edit_date: Some(newer),
            ..message(7)
        }),
        newer,
    )
    .await
    .unwrap();
    // The sweep buffered preview A before the listener stored B.
    client.observations = vec![time() + TimeDelta::seconds(5)];
    client.metadata = preview("a");
    a.sweep(
        &mut client,
        time() + TimeDelta::seconds(20),
        1.try_into().unwrap(),
    )
    .await
    .unwrap();
    let payloads: Vec<String> =
        sqlx::query_scalar("SELECT payload FROM message_snapshots ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    let urls: Vec<serde_json::Value> = payloads
        .iter()
        .map(|p| serde_json::from_str::<serde_json::Value>(p).unwrap()["url"].clone())
        .collect();
    assert_eq!(urls, ["b"]);
}

#[tokio::test]
async fn empty_backup_snapshot_without_reactions_writes_no_observation_key() {
    let (_, pool, _dir, a) = setup().await;
    let mut client = Transport::new(vec![
        Message {
            reactions: Some(vec![]),
            ..message(7)
        },
        Message {
            reactions: Some(vec![("✨".into(), 2)]),
            ..message(8)
        },
    ]);
    a.sweep(&mut client, time(), 2.try_into().unwrap())
        .await
        .unwrap();
    let keys = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT key FROM metadata WHERE key LIKE 'reaction_observed_us:%' ORDER BY key",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
    };
    // Matches 9.x: no reactions, no prior key and an empty list leave no key.
    assert!(keys().await.is_empty());
    // A listener confirmation is ordered against later pages, so an empty
    // live snapshot does keep its receipt, as in 9.x.
    let mut live = a.listener();
    let at = time() + TimeDelta::seconds(2);
    live.dispatch(&mut client, &user(44), Update::Reactions(7, vec![]), at)
        .await
        .unwrap();
    live.flush(at).await.unwrap();
    assert_eq!(keys().await, ["reaction_observed_us:1:44:7"]);
}

// An older release recorded a cut download as complete, sized and hashed
// from the short file. The next pass downloads the whole file and completes
// the old one in place, both a shared blob behind a chat link and a plain
// file at the chat path.
#[cfg(unix)]
#[tokio::test]
async fn a_cut_download_recorded_as_complete_is_completed_in_place() {
    use sha2::{Digest, Sha256};
    let (_, pool, dir, a) = setup().await;
    let root = dir.path();
    // Create the chat with a first page.
    let mut client = Transport::new(vec![message(1)]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let cut = hex::encode(Sha256::digest([1]));
    let bucket = format!("_shared/{}", &cut[..2]);
    for folder in ["44", &bucket] {
        std::fs::create_dir_all(root.join(folder)).unwrap();
    }
    let blob = root.join(&bucket).join("123_scan.bin");
    std::fs::write(&blob, [1]).unwrap();
    std::os::unix::fs::symlink(
        format!("../{bucket}/123_scan.bin"),
        root.join("44/123_scan.bin"),
    )
    .unwrap();
    std::fs::write(root.join("44/124_scan.bin"), [1]).unwrap();
    for (id, file) in [(7, 123), (8, 124)] {
        sqlx::query(
            "INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
             VALUES (1,44,$1,'2025-01-01 00:00:00.000000','',0,0)",
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO media(account_id,id,chat_id,message_id,type,telegram_file_id,file_path,
                file_name,file_size,content_hash,downloaded)
             VALUES (1,$1,44,$2,'document',$3,$4,$5,1,$6,1)",
        )
        .bind(format!("44_{id}_document"))
        .bind(id)
        .bind(file.to_string())
        .bind(format!("44/{file}_scan.bin"))
        .bind(format!("{file}_scan.bin"))
        .bind(&cut)
        .execute(&pool)
        .await
        .unwrap();
    }
    let page = [(7, 123), (8, 124)].map(|(id, file)| Message {
        document: Some(Document {
            id: file,
            name: "scan.bin".into(),
            size: 3,
            mime_type: "application/octet-stream".into(),
        }),
        ..message(id)
    });
    let mut client = Transport::new(page.into());
    client.downloads = [Ok(vec![1, 2, 3]), Ok(vec![1, 2, 3])].into();
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    assert_eq!(client.transfers, 2);
    let rows: Vec<(i64, i64, i64, String)> = sqlx::query_as(
        "SELECT message_id,downloaded,file_size,content_hash FROM media
         WHERE message_id IN (7,8) ORDER BY message_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    let whole = hex::encode(Sha256::digest([1, 2, 3]));
    assert_eq!(rows, [(7, 1, 3, whole.clone()), (8, 1, 3, whole)]);
    // The chat link still points at the old blob, which is now whole.
    assert_eq!(
        std::fs::read_link(root.join("44/123_scan.bin")).unwrap(),
        std::path::Path::new(&format!("../{bucket}/123_scan.bin"))
    );
    assert_eq!(std::fs::read(&blob).unwrap(), [1, 2, 3]);
    assert_eq!(
        std::fs::read(root.join("44/124_scan.bin")).unwrap(),
        [1, 2, 3]
    );
}

type LegacyRow = (
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
    i32,
    Option<String>,
);

// A downloaded media row for message 7 in chat 44, from before file IDs
// were recorded, with its file at 44/<name>.
async fn legacy_row(
    a: &Archive,
    pool: &sqlx::SqlitePool,
    root: &std::path::Path,
    name: &str,
    recorded: (i64, Option<String>),
    bytes: &[u8],
) {
    // Create the chat with a first page.
    let mut client = Transport::new(vec![message(1)]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    std::fs::create_dir_all(root.join("44")).unwrap();
    std::fs::write(root.join("44").join(name), bytes).unwrap();
    sqlx::query(
        "INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
         VALUES (1,44,7,'2024-02-03 04:05:06.000000','item 7',0,0)",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,file_path,file_name,file_size,
            content_hash,download_date,downloaded)
         VALUES (1,'44_7_document',44,7,'document',$1,$2,$3,$4,'2025-01-01 00:00:00.000000',1)",
    )
    .bind(format!("44/{name}"))
    .bind(name)
    .bind(recorded.0)
    .bind(recorded.1)
    .execute(pool)
    .await
    .unwrap();
}

async fn legacy_state(pool: &sqlx::SqlitePool) -> LegacyRow {
    sqlx::query_as(
        "SELECT file_path,file_name,file_size,content_hash,CAST(download_date AS TEXT),downloaded,
            telegram_file_id FROM media WHERE message_id=7",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

fn scan(id: i64, edit_date: Option<NaiveDateTime>) -> Message {
    Message {
        document: Some(Document {
            id,
            name: "scan.bin".into(),
            size: 3,
            mime_type: "application/octet-stream".into(),
        }),
        edit_date,
        ..message(7)
    }
}

// A row from before file IDs were recorded keeps its file when the ID in
// its file name is this file's. The sweep reuses it as the row names it,
// with no second download or copy, and records the ID.
#[tokio::test]
async fn a_downloaded_row_named_for_this_file_keeps_its_file() {
    let (_, pool, dir, a) = setup().await;
    let root = dir.path();
    let name = "123456789012345_scan.bin";
    legacy_row(&a, &pool, root, name, (3, None), &[1, 2, 3]).await;
    let mut client = Transport::new(vec![scan(123456789012345, None)]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    assert_eq!(client.transfers, 0);
    let row = legacy_state(&pool).await;
    assert_eq!(
        (row.0.as_deref(), row.5, row.6.as_deref()),
        (
            Some("44/123456789012345_scan.bin"),
            1,
            Some("123456789012345")
        )
    );
    assert_eq!(row.4.as_deref(), Some("2025-01-01 00:00:00.000000"));
}

// As in 9.x, an ID guessed from an old file name never certifies a row
// (db/adapter.py:6138-6142, telegram_backup.py:5319-5327). A row whose name
// has no ID, or another file's ID, with no edit to the message, stays
// exactly as it is: no download, and no ID is recorded.
#[tokio::test]
async fn a_downloaded_row_not_named_for_this_file_stays_as_it_is() {
    for (name, current) in [
        ("7_scan.bin", 123),
        ("123456789012345_scan.bin", 223456789012345),
    ] {
        let (_, pool, dir, a) = setup().await;
        let root = dir.path();
        legacy_row(&a, &pool, root, name, (3, None), &[1, 2, 3]).await;
        let before = legacy_state(&pool).await;
        let mut client = Transport::new(vec![scan(current, None)]);
        a.sweep(&mut client, time(), 1.try_into().unwrap())
            .await
            .unwrap();
        assert_eq!(client.transfers, 0, "{name}");
        assert_eq!(legacy_state(&pool).await, before, "{name}");
        assert_eq!(before.6, None, "{name}");
        let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_versions")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(versions, 0, "{name}");
        assert_eq!(
            std::fs::read(root.join("44").join(name)).unwrap(),
            [1, 2, 3]
        );
    }
}

// As in 9.x (telegram_backup.py:5372-5385), an unproven row whose file is
// gone or short, under a media root that is visibly there, downloads this
// file into its own place. The row then records this file. The old short
// file is never replaced.
#[tokio::test]
async fn an_unproven_row_whose_file_is_gone_or_short_downloads_this_file() {
    for (name, current, old) in [
        ("7_scan.bin", 123, None),
        ("123456789012345_scan.bin", 223456789012345, None),
        ("7_scan.bin", 123, Some(&[1][..])),
    ] {
        let (_, pool, dir, a) = setup().await;
        let root = dir.path();
        legacy_row(&a, &pool, root, name, (3, None), &[1, 2, 3]).await;
        let file = root.join("44").join(name);
        match old {
            Some(bytes) => std::fs::write(&file, bytes).unwrap(),
            None => std::fs::remove_file(&file).unwrap(),
        }
        let mut client = Transport::new(vec![scan(current, None)]);
        client.downloads.push_back(Ok(vec![4, 5, 6]));
        a.sweep(&mut client, time(), 1.try_into().unwrap())
            .await
            .unwrap();
        assert_eq!(client.transfers, 1, "{name}");
        // Recorded below the media folder as configured, as 9.x does.
        let new = root.join("44").join(format!("{current}_scan.bin"));
        let row = legacy_state(&pool).await;
        let id = current.to_string();
        assert_eq!(
            (row.0.as_deref(), row.5, row.6.as_deref()),
            (new.to_str(), 1, Some(id.as_str())),
            "{name}"
        );
        assert_eq!(std::fs::read(&new).unwrap(), [4, 5, 6], "{name}");
        match old {
            Some(bytes) => assert_eq!(std::fs::read(&file).unwrap(), bytes),
            None => assert!(!file.exists()),
        }
    }
}

// While the media root is not visibly there, a missing file is no evidence
// that it is gone. The unproven row stays as it is, with no download.
#[tokio::test]
async fn an_unproven_row_stays_as_it_is_while_the_media_root_is_not_there() {
    let (_, pool, dir, a) = setup().await;
    let root = dir.path();
    legacy_row(&a, &pool, root, "7_scan.bin", (3, None), &[1, 2, 3]).await;
    let before = legacy_state(&pool).await;
    // The root cannot be listed: here a plain file stands where it was.
    std::fs::remove_dir_all(root).unwrap();
    std::fs::write(root, b"").unwrap();
    let mut client = Transport::new(vec![scan(123, None)]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    std::fs::remove_file(root).unwrap();
    assert_eq!(client.transfers, 0);
    assert_eq!(legacy_state(&pool).await, before);
}

// An unproven row whose link points into a _shared folder that is gone
// entirely counts as a file that is gone: this file downloads into its own
// place, and the old link is left as it is.
#[cfg(unix)]
#[tokio::test]
async fn an_unproven_link_into_a_lost_shared_folder_downloads_this_file() {
    let (_, pool, dir, a) = setup().await;
    let root = dir.path();
    legacy_row(&a, &pool, root, "7_scan.bin", (3, None), &[1, 2, 3]).await;
    let old = root.join("44/7_scan.bin");
    std::fs::remove_file(&old).unwrap();
    let target = std::path::Path::new("../_shared/ab/7_scan.bin");
    std::os::unix::fs::symlink(target, &old).unwrap();
    let _ = std::fs::remove_dir_all(root.join("_shared"));
    let mut client = Transport::new(vec![scan(123, None)]);
    client.downloads.push_back(Ok(vec![4, 5, 6]));
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    assert_eq!(client.transfers, 1);
    let new = root.join("44").join("123_scan.bin");
    let row = legacy_state(&pool).await;
    assert_eq!(
        (row.0.as_deref(), row.5, row.6.as_deref()),
        (new.to_str(), 1, Some("123"))
    );
    assert_eq!(std::fs::read(&new).unwrap(), [4, 5, 6]);
    assert_eq!(std::fs::read_link(&old).unwrap(), target);
}

// A kept file whose message is deleted while the batch still runs is written
// again with its path, never as downloaded with no path.
#[tokio::test]
async fn a_kept_file_whose_row_is_deleted_meanwhile_keeps_its_path() {
    let (_, pool, dir, a) = setup().await;
    let root = dir.path();
    let name = "123456789012345_scan.bin";
    legacy_row(&a, &pool, root, name, (3, None), &[1, 2, 3]).await;
    let mut client = Transport::new(vec![scan(123456789012345, None), attachment(8, 555)]);
    client.downloads = [Ok(vec![4, 5, 6])].into();
    // The listener hard-deletes message 7 while message 8 downloads.
    client.race_sql = Some((
        pool.clone(),
        "DELETE FROM messages WHERE chat_id=44 AND id=7",
    ));
    a.sweep(&mut client, time(), 2.try_into().unwrap())
        .await
        .unwrap();
    assert_eq!(client.transfers, 1, "message 7 is kept, not downloaded");
    let row = legacy_state(&pool).await;
    let path = row.0.expect("a downloaded row has its path");
    assert_eq!(row.5, 1);
    assert_eq!(std::fs::read(root.join(path)).unwrap(), [1, 2, 3]);
}

// A kept file is bound to the row this sweep inspected. When that row
// changes before the batch is written, the newer state stays: no row ends
// downloaded with no path, and a cleared or moved file is not put back.
#[tokio::test]
async fn a_kept_file_never_overrides_a_row_that_changed_meanwhile() {
    for (change, expected) in [
        // The verifier found the file lost: path cleared, row pending.
        (
            "UPDATE media SET file_path=NULL,downloaded=0 WHERE chat_id=44 AND message_id=7",
            (None, 0),
        ),
        // A listener edit away and back: a fresh pending row for this file.
        (
            "UPDATE media SET file_path=NULL,downloaded=0,telegram_file_id='123456789012345'
             WHERE chat_id=44 AND message_id=7",
            (None, 0),
        ),
        // Another writer moved the row to another file of its own.
        (
            "UPDATE media SET file_path='44/other.bin' WHERE chat_id=44 AND message_id=7",
            (Some("44/other.bin"), 1),
        ),
    ] {
        let (_, pool, dir, a) = setup().await;
        let root = dir.path();
        let name = "123456789012345_scan.bin";
        legacy_row(&a, &pool, root, name, (3, None), &[1, 2, 3]).await;
        let mut client = Transport::new(vec![scan(123456789012345, None), attachment(8, 555)]);
        client.downloads = [Ok(vec![4, 5, 6])].into();
        client.race_sql = Some((pool.clone(), change));
        a.sweep(&mut client, time(), 2.try_into().unwrap())
            .await
            .unwrap();
        assert_eq!(client.transfers, 1, "{change}");
        let row = legacy_state(&pool).await;
        assert_eq!(
            (row.0.as_deref(), row.5),
            (expected.0, expected.1),
            "{change}"
        );
        assert_eq!(
            std::fs::read(root.join("44").join(name)).unwrap(),
            [1, 2, 3]
        );
    }
}

// An edit that names another file than the old file name's ID replaces the
// row, as in 9.x (db/adapter.py:6127-6135). The old row and file stay in
// media_versions; the new attachment is not marked downloaded without a file.
#[tokio::test]
async fn an_edit_to_another_file_keeps_the_legacy_row_as_a_version() {
    let (_, pool, dir, a) = setup().await;
    let root = dir.path();
    let name = "123456789012345_scan.bin";
    legacy_row(&a, &pool, root, name, (3, None), &[1, 2, 3]).await;
    let edited = time() + TimeDelta::hours(1);
    let mut client = Transport::new(vec![scan(223456789012345, Some(edited))]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let old: (String, Option<String>, i32) = sqlx::query_as(
        "SELECT file_path,telegram_file_id,downloaded FROM media_versions WHERE message_id=7",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        old,
        (
            "44/123456789012345_scan.bin".into(),
            Some("123456789012345".into()),
            1
        )
    );
    let current: (Option<String>, i32, Option<String>) = sqlx::query_as(
        "SELECT file_path,downloaded,telegram_file_id FROM media WHERE message_id=7",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    // The new attachment waits for its download; it is never marked
    // downloaded without a file.
    assert_eq!(current, (None, 0, Some("223456789012345".into())));
    assert_eq!(
        std::fs::read(root.join("44").join(name)).unwrap(),
        [1, 2, 3]
    );
}

// A kept file's row records the hash just verified. A hash recorded for a
// shorter file would refuse the whole file on the next run.
#[tokio::test]
async fn a_kept_file_replaces_a_hash_recorded_for_a_shorter_file() {
    use sha2::{Digest, Sha256};
    let (_, pool, dir, a) = setup().await;
    let root = dir.path();
    let name = "123456789012345_scan.bin";
    let short = hex::encode(Sha256::digest([1]));
    legacy_row(&a, &pool, root, name, (1, Some(short)), &[1, 2, 3]).await;
    for _ in 0..2 {
        let mut client = Transport::new(vec![scan(123456789012345, None)]);
        a.sweep(&mut client, time(), 1.try_into().unwrap())
            .await
            .unwrap();
        assert_eq!(client.transfers, 0);
        let row = legacy_state(&pool).await;
        assert_eq!(
            (row.0.as_deref(), row.2, row.3, row.5),
            (
                Some("44/123456789012345_scan.bin"),
                Some(3),
                Some(hex::encode(Sha256::digest([1, 2, 3]))),
                1
            )
        );
    }
}

// Without deduplication, a chat link from before whose _shared file is gone
// gets that file back under its old name. This holds with or without a
// recorded row, and when the whole _shared folder is gone too.
#[cfg(unix)]
#[tokio::test]
async fn a_dangling_link_is_restored_without_deduplication() {
    for (shared, recorded) in [(true, false), (false, false), (true, true), (false, true)] {
        let (_, pool, dir, a) = setup().await;
        let a = a.deduplicate_media(false);
        let root = dir.path();
        // Create the chat with a first page.
        let mut client = Transport::new(vec![message(1)]);
        a.sweep(&mut client, time(), 1.try_into().unwrap())
            .await
            .unwrap();
        std::fs::create_dir_all(root.join("44")).unwrap();
        if shared {
            std::fs::create_dir_all(root.join("_shared")).unwrap();
        }
        let link = root.join("44/223456789012345_scan.bin");
        let target = std::path::Path::new("../_shared/ab/223456789012345_scan.bin");
        std::os::unix::fs::symlink(target, &link).unwrap();
        if recorded {
            recorded_row(&pool, "44/223456789012345_scan.bin", "223456789012345").await;
        }
        let mut client = Transport::new(vec![scan(223456789012345, None)]);
        client.downloads = [Ok(vec![1, 2, 3])].into();
        a.sweep(&mut client, time(), 1.try_into().unwrap())
            .await
            .unwrap();
        let case = format!("shared {shared}, recorded {recorded}");
        assert_eq!(client.transfers, 1, "{case}");
        // The warning at the end of a run counts recorded files only.
        assert_eq!(a.broken_links(), usize::from(recorded), "{case}");
        assert_eq!(std::fs::read_link(&link).unwrap(), target, "{case}");
        assert_eq!(std::fs::read(&link).unwrap(), [1, 2, 3], "{case}");
        let row: (Option<String>, i32) =
            sqlx::query_as("SELECT file_path,downloaded FROM media WHERE message_id=7")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(row.1, 1, "{case}");
        if !recorded {
            assert_eq!(row.0, link.to_str().map(str::to_owned), "{case}");
        }
    }
}

// A downloaded media row for message 7 in chat 44 that records file `file`
// at `path`.
#[cfg(unix)]
async fn recorded_row(pool: &sqlx::SqlitePool, path: &str, file: &str) {
    sqlx::query(
        "INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
         VALUES (1,44,7,'2024-02-03 04:05:06.000000','item 7',0,0)",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,telegram_file_id,file_path,
            file_name,file_size,download_date,downloaded)
         VALUES (1,'44_7_document',44,7,'document',$1,$2,$3,3,'2025-01-01 00:00:00.000000',1)",
    )
    .bind(file)
    .bind(path)
    .bind(path.rsplit('/').next())
    .execute(pool)
    .await
    .unwrap();
}

// Another writer can publish the same file first. Its identical bytes are
// accepted on every publication path; other bytes are refused and left as
// they are.
#[tokio::test]
async fn a_file_another_writer_published_first_is_accepted_only_when_identical() {
    for dedup in [false, true] {
        for (bytes, accepted) in [(vec![1, 2, 3], true), (vec![7, 8, 9], false)] {
            let (_, pool, dir, a) = setup().await;
            let a = a.deduplicate_media(dedup);
            let mut client = Transport::new(vec![attachment(1, 123)]);
            client.downloads = [Ok(vec![1, 2, 3])].into();
            let chat = dir.path().join("44/123_sample.bin");
            client.race_file = Some((chat.clone(), bytes.clone()));
            a.sweep(&mut client, time(), 1.try_into().unwrap())
                .await
                .unwrap();
            let downloaded: i32 =
                sqlx::query_scalar("SELECT downloaded FROM media WHERE message_id=1")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            let case = format!("dedup {dedup}, bytes {bytes:?}");
            assert_eq!(downloaded, i32::from(accepted), "{case}");
            assert_eq!(std::fs::read(&chat).unwrap(), bytes, "{case}");
        }
    }
}

// The same holds when the other writer restores a dangling link's target
// first.
#[cfg(unix)]
#[tokio::test]
async fn a_target_another_writer_restored_first_is_accepted_only_when_identical() {
    for (bytes, accepted) in [(vec![1, 2, 3], true), (vec![7, 8, 9], false)] {
        let (_, pool, dir, a) = setup().await;
        let a = a.deduplicate_media(false);
        let root = dir.path();
        let mut client = Transport::new(vec![message(1)]);
        a.sweep(&mut client, time(), 1.try_into().unwrap())
            .await
            .unwrap();
        std::fs::create_dir_all(root.join("44")).unwrap();
        std::fs::create_dir_all(root.join("_shared")).unwrap();
        let link = root.join("44/223456789012345_scan.bin");
        let target = std::path::Path::new("../_shared/ab/223456789012345_scan.bin");
        std::os::unix::fs::symlink(target, &link).unwrap();
        let mut client = Transport::new(vec![scan(223456789012345, None)]);
        client.downloads = [Ok(vec![1, 2, 3])].into();
        let blob = root.join("_shared/ab/223456789012345_scan.bin");
        client.race_file = Some((blob.clone(), bytes.clone()));
        a.sweep(&mut client, time(), 1.try_into().unwrap())
            .await
            .unwrap();
        let downloaded: i32 = sqlx::query_scalar("SELECT downloaded FROM media WHERE message_id=7")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(downloaded, i32::from(accepted), "{bytes:?}");
        assert_eq!(std::fs::read(&blob).unwrap(), bytes);
    }
}

// The avatar writer makes its own folders. A media root where they cannot
// be made costs only the avatars, never the history.
#[tokio::test]
async fn an_unwritable_avatar_folder_does_not_stop_the_history() {
    let (_, pool, dir, a) = setup().await;
    std::fs::write(dir.path().join("avatars"), b"").unwrap();
    let mut client = Transport::new(vec![message(1)]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

// DEDUPLICATE_MEDIA=false keeps each file at its chat path, with no shared
// copy and no link, as 9.x writes it.
#[tokio::test]
async fn without_deduplication_a_file_stays_at_its_chat_path() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = db.clone() else {
        unreachable!()
    };
    let dir = tempfile::tempdir().unwrap();
    let a = Archive::open(db, dir.path().into(), 33, 1, "Synthetic")
        .await
        .unwrap()
        .deduplicate_media(false);
    let mut client = Transport::new(vec![attachment(1, 123)]);
    client.downloads = [Ok(vec![1, 2, 3])].into();
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let (path, downloaded): (String, i32) =
        sqlx::query_as("SELECT file_path,downloaded FROM media WHERE message_id=1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(downloaded, 1);
    let path = dir.path().join(path);
    assert!(path.symlink_metadata().unwrap().is_file(), "{path:?}");
    assert_eq!(std::fs::read(&path).unwrap(), [1, 2, 3]);
    assert!(!dir.path().join("_shared").exists());
    // Nothing is left of the download's staging folder.
    let left: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, [path.file_name().unwrap().to_os_string()]);
}

// An empty raw_data holds nothing, and one that is not an object is kept
// as it is. Neither stops an edit from applying.
#[tokio::test]
async fn an_empty_or_non_object_raw_data_still_takes_an_edit() {
    let (_, pool, _dir, a) = setup().await;
    // Create the chat with a first page.
    let mut client = Transport::new(vec![message(1)]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    for (id, raw) in [(7, ""), (8, "[1]")] {
        sqlx::query(
            "INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned,raw_data)
             VALUES (1,44,$1,'2025-01-01 00:00:00.000000','old',0,0,$2)",
        )
        .bind(id)
        .bind(raw)
        .execute(&pool)
        .await
        .unwrap();
    }
    let page = [7, 8].map(|id| Message {
        edit_date: Some(time()),
        ..message(id)
    });
    let mut client = Transport::new(page.into());
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let rows: Vec<(i64, String, String)> =
        sqlx::query_as("SELECT id,text,raw_data FROM messages WHERE id IN (7,8) ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(rows[0].1, "item 7");
    assert!(
        serde_json::from_str::<serde_json::Value>(&rows[0].2)
            .unwrap()
            .is_object(),
        "{}",
        rows[0].2
    );
    assert_eq!((rows[1].1.as_str(), rows[1].2.as_str()), ("item 8", "[1]"));
}

#[tokio::test]
async fn an_empty_metadata_mime_keeps_the_document_type() {
    let (_, pool, _dir, archive) = setup().await;
    let mut client = Transport::new(vec![attachment(7, 71)]);
    client.metadata = Some(ta_backup::HistoryMetadata {
        raw: ta_backup::Formatting::default().raw(),
        media: Some(ta_backup::MediaMetadata {
            kind: "document",
            file_id: Some(71),
            mime: Some(String::new()),
            ..Default::default()
        }),
        ..Default::default()
    });
    client.downloads.push_back(Err(Error::Client));
    archive
        .sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let mime: Option<String> = sqlx::query_scalar("SELECT mime_type FROM media WHERE message_id=7")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(mime.as_deref(), Some("application/octet-stream"));
}

#[tokio::test]
async fn a_failed_enrichment_leaves_the_recovered_rows_unstored() {
    let (_, pool, _dir, a) = setup().await;
    let mut client = Transport::new(vec![message(10)]);
    a.sweep(&mut client, time(), 2.try_into().unwrap())
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER no_topic BEFORE UPDATE OF reply_to_top_id ON messages
         BEGIN SELECT RAISE(ABORT, 'enrichment failed'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let prepared = a
        .prepare_recovery(44, message(7), &mut client)
        .await
        .unwrap();
    let extra = ta_backup::Extra {
        id: 7,
        top: Some(5),
        quote: None,
        hidden: false,
        media: None,
    };
    assert!(
        a.recover_enriched(44, &[prepared], &[extra], time())
            .await
            .is_err()
    );
    let (count,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM messages WHERE account_id=1 AND chat_id=44 AND id=7")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        count, 0,
        "message 7 must stay eligible for the next gap fill"
    );
}

fn jpeg(w: u32, h: u32) -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image::RgbImage::new(w, h))
        .write_to(&mut out, image::ImageFormat::Jpeg)
        .unwrap();
    out.into_inner()
}

/// The 320 px stills saved for chat 44.
fn stills(root: &std::path::Path) -> Vec<(String, (u32, u32))> {
    let Ok(dir) = std::fs::read_dir(root.join(".thumbs/320/44")) else {
        return vec![];
    };
    dir.map(|entry| {
        let entry = entry.unwrap();
        let still = image::load_from_memory(&std::fs::read(entry.path()).unwrap()).unwrap();
        (
            entry.file_name().into_string().unwrap(),
            (still.width(), still.height()),
        )
    })
    .collect()
}

fn attached(name: &str, mime: &str, bytes: &[u8]) -> Message {
    Message {
        document: Some(Document {
            id: 60,
            name: name.into(),
            size: bytes.len() as u64,
            mime_type: mime.into(),
        }),
        ..message(7)
    }
}

// 9.x saves the 320 px still right after a download (telegram_backup.py:5537-5549),
// so the viewer serves it from its cache on first view.
#[tokio::test]
async fn a_stored_photo_gets_its_still_in_the_viewers_cache() {
    let (_, pool, dir, a) = setup().await;
    let bytes = jpeg(640, 480);
    let mut client = Transport::new(vec![attached("photo.jpg", "image/jpeg", &bytes)]);
    client.downloads.push_back(Ok(bytes));
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let name: String = sqlx::query_scalar("SELECT file_name FROM media WHERE downloaded=1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stills(dir.path()), [(format!("{name}.webp"), (320, 240))]);
}

// The stored path comes from the canonical media root. A media folder
// below a symlinked folder must still get the still, below the real path.
#[cfg(unix)]
#[tokio::test]
async fn a_media_folder_below_a_symlink_still_gets_the_still() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir_all(real.join("media")).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let a = Archive::open(db, link.join("media"), 33, 1, "Synthetic")
        .await
        .unwrap();
    let bytes = jpeg(640, 480);
    let mut client = Transport::new(vec![attached("photo.jpg", "image/jpeg", &bytes)]);
    client.downloads.push_back(Ok(bytes));
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    assert_eq!(stills(&real.join("media")).len(), 1);
}

// A chat folder may be a link: to another disk, or to another chat's
// folder. The still keeps the chat's own cache key, which the viewer asks
// for, whatever the link points at.
#[cfg(unix)]
#[tokio::test]
async fn a_linked_chat_folder_keeps_the_chats_cache_key() {
    for target in ["elsewhere/44", "media/55"] {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("media");
        std::fs::create_dir_all(&media).unwrap();
        std::fs::create_dir_all(dir.path().join(target)).unwrap();
        std::os::unix::fs::symlink(dir.path().join(target), media.join("44")).unwrap();
        let a = Archive::open(db, media.clone(), 33, 1, "Synthetic")
            .await
            .unwrap();
        let bytes = jpeg(640, 480);
        let mut client = Transport::new(vec![attached("photo.jpg", "image/jpeg", &bytes)]);
        client.downloads.push_back(Ok(bytes));
        a.sweep(&mut client, time(), 1.try_into().unwrap())
            .await
            .unwrap();
        assert_eq!(stills(&media).len(), 1, "{target}");
        assert!(!media.join(".thumbs/320/55").exists(), "{target}");
    }
}

// Telegram's own thumbnail comes first for a video (telegram_backup.py:282).
// Once a still is there, a later sweep neither asks again nor replaces it.
#[tokio::test]
async fn a_stored_video_gets_telegrams_thumbnail_once() {
    let (_, _pool, dir, a) = setup().await;
    let mut client = Transport::new(vec![attached("clip.mp4", "video/mp4", b"video")]);
    client.downloads.push_back(Ok(b"video".to_vec()));
    client.thumb = Some(jpeg(640, 360));
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let saved = stills(dir.path());
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].1, (320, 180));
    assert_eq!(client.thumb_calls, 1);
    client.thumb = Some(jpeg(100, 100));
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    assert_eq!(client.thumb_calls, 1);
    assert_eq!(stills(dir.path()), saved);
}

// A still that cannot be made changes nothing else: the file and its row
// are stored as without it.
#[tokio::test]
async fn a_failed_still_leaves_the_download_and_its_row() {
    let (_, pool, dir, a) = setup().await;
    let mut client = Transport::new(vec![attached("photo.jpg", "image/jpeg", b"not a jpeg")]);
    client.downloads.push_back(Ok(b"not a jpeg".to_vec()));
    client.thumb = Some(b"not a thumbnail".to_vec());
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let (downloaded, path): (i32, String) =
        sqlx::query_as("SELECT downloaded,file_path FROM media")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(downloaded, 1);
    assert_eq!(std::fs::read(path).unwrap(), b"not a jpeg");
    assert!(stills(dir.path()).is_empty());
}

/// The stored file_path of the one downloaded row of chat 44.
async fn recorded(pool: &sqlx::SqlitePool) -> (String, String) {
    sqlx::query_as("SELECT file_name,file_path FROM media WHERE chat_id=44 AND downloaded=1")
        .fetch_one(pool)
        .await
        .unwrap()
}

// 9.14.2 stores os.path.join(MEDIA_PATH, chat, name) with MEDIA_PATH an
// abspath of the setting (config.py:728,1000; telegram_backup.py:5401-5406),
// never the resolved path. On Windows that is `C:\...`, not `\\?\C:\...`
// with long names for 8.3 ones.
#[tokio::test]
async fn a_download_is_recorded_below_the_media_folder_as_configured() {
    let (_, pool, dir, a) = setup().await;
    let mut client = Transport::new(vec![attached("note.txt", "text/plain", b"abc")]);
    client.downloads.push_back(Ok(b"abc".to_vec()));
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let (name, path) = recorded(&pool).await;
    assert_eq!(path, dir.path().join("44").join(&name).to_str().unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), b"abc");
}

// A media folder below a linked folder (BACKUP_PATH=/data/backups with /data
// a link to a disk): 9.x kept the link in every row, so a row written by
// either version still resolves after the link moves to another disk.
#[cfg(unix)]
#[tokio::test]
async fn a_linked_backup_folder_keeps_its_spelling_in_the_rows() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = db.clone() else {
        unreachable!()
    };
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let linked = dir.path().join("linked");
    std::os::unix::fs::symlink(&real, &linked).unwrap();
    let media = linked.join("media");
    let a = Archive::open(db.clone(), media.clone(), 33, 1, "Synthetic")
        .await
        .unwrap();
    let mut client = Transport::new(vec![attached("note.txt", "text/plain", b"abc")]);
    client.downloads.push_back(Ok(b"abc".to_vec()));
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let (name, path) = recorded(&pool).await;
    assert_eq!(path, media.join("44").join(&name).to_str().unwrap());
    assert_eq!(std::fs::read(&path).unwrap(), b"abc");
}

/// Sweep one attachment into a media folder, twice, with `link` making the
/// media folder or chat 44's folder a link to another disk. 9.14.2 follows
/// both (telegram_backup.py:5401-5406); it confines only links into _shared.
#[cfg(unix)]
async fn linked(linked_root: bool, dedup: bool) {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = db.clone() else {
        unreachable!()
    };
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    let media = dir.path().join("media");
    if linked_root {
        std::os::unix::fs::symlink(&disk, &media).unwrap();
    } else {
        std::fs::create_dir(&media).unwrap();
        std::os::unix::fs::symlink(&disk, media.join("44")).unwrap();
    }
    let a = Archive::open(db.clone(), media.clone(), 33, 1, "Synthetic")
        .await
        .unwrap()
        .deduplicate_media(dedup);
    let case = format!("linked root {linked_root}, dedup {dedup}");
    let mut client = Transport::new(vec![attached("note.txt", "text/plain", b"abc")]);
    client.downloads.push_back(Ok(b"abc".to_vec()));
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT file_name,file_path FROM media WHERE chat_id=44 AND downloaded=1")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(rows.len(), 1, "{case}");
    let (name, path) = &rows[0];
    assert_eq!(std::fs::read(path).unwrap(), b"abc", "{case}");
    assert_eq!(
        std::fs::read(media.join("44").join(name)).unwrap(),
        b"abc",
        "{case}"
    );
    // The next sweep adopts the stored file and downloads nothing.
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    assert_eq!(client.transfers, 1, "{case}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_linked_media_folder_takes_the_download() {
    linked(true, true).await;
    linked(true, false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_linked_chat_folder_takes_the_download() {
    linked(false, true).await;
    linked(false, false).await;
}

#[cfg(unix)]
#[tokio::test]
async fn statistics_counts_ordinary_and_linked_chat_folders() {
    const MIB: usize = 1024 * 1024;
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = db.clone() else {
        unreachable!()
    };
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk");
    std::fs::create_dir(&disk).unwrap();
    let media = dir.path().join("media");
    std::fs::create_dir_all(media.join("10")).unwrap();
    std::fs::write(media.join("10").join("1_ordinary.bin"), vec![1u8; MIB]).unwrap();
    std::os::unix::fs::symlink(&disk, media.join("44")).unwrap();
    let a = Archive::open(db.clone(), media.clone(), 33, 1, "Synthetic")
        .await
        .unwrap()
        .deduplicate_media(false);
    let payload = vec![2u8; MIB];
    let mut client = Transport::new(vec![attached(
        "linked.bin",
        "application/octet-stream",
        &payload,
    )]);
    client.downloads.push_back(Ok(payload));
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let raw: String = sqlx::query_scalar("SELECT value FROM metadata WHERE key='cached_stats'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let stats: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(stats["total_size_mb"].as_f64(), Some(2.0));
}

/// 9.x counts after SQLite has copied everything into the database file and
/// removed the files beside it. This program counts while they are there.
#[tokio::test]
async fn statistics_count_the_database_file_as_it_is_when_closed() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("telegram_backup.db");
    let db = Database::connect(&format!("sqlite:///{}", file.display()))
        .await
        .unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = db.clone() else {
        unreachable!()
    };
    sqlx::raw_sql("CREATE TABLE filler (x); INSERT INTO filler VALUES (zeroblob(3000000))")
        .execute(&pool)
        .await
        .unwrap();
    let wal = dir.path().join("telegram_backup.db-wal");
    assert!(wal.metadata().unwrap().len() > 3_000_000);
    let before = file.metadata().unwrap().len();
    let a = Archive::open(db.clone(), dir.path().join("media"), 33, 1, "Synthetic")
        .await
        .unwrap()
        .backup_path(dir.path().to_owned());
    let mut client = Transport::new(vec![message(1)]);
    a.sweep(&mut client, time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let raw: String = sqlx::query_scalar("SELECT value FROM metadata WHERE key='cached_stats'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let stats: serde_json::Value = serde_json::from_str(&raw).unwrap();
    drop((a, pool));
    db.close().await;
    assert!(!wal.exists());
    let closed = file.metadata().unwrap().len();
    assert!(closed > before + 3_000_000);
    let (shown, closed) = (
        stats["total_size_mb"].as_f64().unwrap(),
        closed as f64 / 1048576.0,
    );
    // The figure itself is stored after the count.
    assert!((shown - closed).abs() < 0.05, "{shown} MB, file {closed}");
}

#[tokio::test]
async fn statistics_are_dated_when_counted() {
    let (_db, pool, _dir, archive) = setup().await;
    let before = chrono::Utc::now().timestamp_micros();
    archive
        .sweep(&mut Transport::new(vec![]), time(), 1.try_into().unwrap())
        .await
        .unwrap();
    let stamps: Vec<String> = sqlx::query_scalar("SELECT value FROM metadata WHERE key IN ('last_backup_time','stats_calculated_at') ORDER BY key")
        .fetch_all(&pool).await.unwrap();
    assert_eq!(stamps[0], format!("{}Z", time().format("%FT%T")));
    let counted = stamps[1].parse::<NaiveDateTime>().unwrap().and_utc();
    assert!(
        counted.timestamp_micros() >= before,
        "stale statistics: {stamps:?}"
    );
}

/// The folders are counted after they are stored, and a failed write is not.
#[tokio::test]
async fn a_backup_logs_how_many_folders_it_stored() {
    for (refuse, count) in [(false, 1), (true, 0)] {
        let (_, pool, _dir, a) = setup().await;
        if refuse {
            sqlx::raw_sql("CREATE TRIGGER full BEFORE INSERT ON chat_folders BEGIN SELECT RAISE(ABORT,'full'); END;")
                .execute(&pool)
                .await
                .unwrap();
        }
        let mut client = Transport::new(vec![message(1)]);
        let log = ta_say::capture();
        a.sweep(&mut client, time(), 1.try_into().unwrap())
            .await
            .unwrap();
        let said = log.take();
        let line = "INFO - telegram_archive.telegram_backup - Backed up 1 chat folders";
        assert_eq!(
            said.iter().filter(|l| *l == line).count(),
            count,
            "{said:?}"
        );
    }
}

/// The count of a large archive takes long. Stop it in the middle: another
/// program still writes at once, and the count keeps the state it began with.
#[tokio::test]
async fn the_count_does_not_hold_up_another_writer() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:///{}/archive.sqlite", dir.path().display());
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    // The count gets a pool with one connection, which can be stopped. The
    // other program gives up at once when it finds the archive locked.
    let options = pool.connect_options().as_ref().clone();
    let one = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1);
    let counting = one.clone().connect_with(options.clone()).await.unwrap();
    let options = options.busy_timeout(std::time::Duration::ZERO);
    let other = one.connect_with(options).await.unwrap();
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&other)
        .await
        .unwrap();
    assert_eq!(mode, "wal");

    let held = Database::Sqlite(counting.clone());
    let a = Archive::open(held, dir.path().join("media"), 33, 1, "Synthetic")
        .await
        .unwrap();
    let mut running = a.begin(time()).await.unwrap();
    let two = 2.try_into().unwrap();
    a.run(&mut running, &mut three_chats(), time(), two)
        .await
        .unwrap();
    // Only a statement that walks rows reaches 40 steps. The first one is the
    // count of the messages: BEGIN and the count of three chats are shorter.
    let (reached, stopped) = tokio::sync::oneshot::channel();
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let mut reached = Some(reached);
    let mut conn = counting.acquire().await.unwrap();
    conn.lock_handle()
        .await
        .unwrap()
        .set_progress_handler(40, move || {
            if let Some(reached) = reached.take() {
                let _ = reached.send(());
                let _ = wait.recv();
            }
            true
        });
    drop(conn);
    let mut count = Box::pin(running.statistics(time));
    tokio::select! {
        r = &mut count => panic!("the count was not stopped: {r:?}"),
        r = stopped => r.unwrap(),
    }
    let write = sqlx::query("DELETE FROM messages WHERE chat_id=46 AND id=5")
        .execute(&other)
        .await;
    drop(go);
    count.await.unwrap();
    write.expect("the count held up another writer");
    assert_eq!(counted(&db).await, 15);
    running.statistics(time).await.unwrap();
    assert_eq!(counted(&db).await, 14);
    running.end().await;
}

/// The same on PostgreSQL, where a writer first locks the row of its account.
#[cfg(unix)]
async fn the_count_leaves_the_account_free(pool: &sqlx::PgPool, db: &Database, a: &Archive) {
    empty(db).await;
    let mut running = a.begin(time()).await.unwrap();
    let two = 2.try_into().unwrap();
    a.run(&mut running, &mut three_chats(), time(), two)
        .await
        .unwrap();
    // Stops the count at its last statement.
    let mut block = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE media IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *block)
        .await
        .unwrap();
    let mut count = Box::pin(running.statistics(time));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        tokio::select! {
            r = &mut count => panic!("the count was not stopped: {r:?}"),
            waiting = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT FROM pg_locks
                 WHERE NOT granted AND relation='media'::regclass)",
            ).fetch_one(&mut *block) => {
                if waiting.unwrap() {
                    break;
                }
                assert!(std::time::Instant::now() < deadline, "the count never reached media");
            }
        }
    }
    let write = sqlx::raw_sql(
        "SELECT id FROM accounts WHERE id=1 FOR UPDATE NOWAIT;
         UPDATE chats SET title=title WHERE id=44",
    )
    .execute(pool)
    .await;
    block.rollback().await.unwrap();
    count.await.unwrap();
    write.expect("the count held up another writer");
    assert_eq!(counted(db).await, 15);
    running.end().await;
    empty(db).await;
}

/// Run statements that have no result, on either backend.
async fn sql(db: &Database, text: String) {
    let text = sqlx::AssertSqlSafe(text);
    match db {
        Database::Sqlite(pool) => sqlx::raw_sql(text).execute(pool).await.map(|_| ()),
        Database::Postgres(pool) => sqlx::raw_sql(text).execute(pool).await.map(|_| ()),
    }
    .unwrap();
}

/// Per chat: rows, highest id, cursor and counted messages. Then the messages
/// in the stored statistics and the in-progress flag.
async fn saved(db: &Database) -> (Vec<(i64, i64, i64, i64, i32)>, i64, String) {
    let chats = "SELECT c.id,
        (SELECT COUNT(*) FROM messages m WHERE m.account_id=1 AND m.chat_id=c.id),
        (SELECT COALESCE(MAX(m.id),0) FROM messages m WHERE m.account_id=1 AND m.chat_id=c.id),
        COALESCE(s.last_message_id,0),COALESCE(s.message_count,0)
        FROM chats c LEFT JOIN sync_status s ON s.account_id=c.account_id AND s.chat_id=c.id
        WHERE c.account_id=1 AND c.id BETWEEN 44 AND 46 ORDER BY c.id";
    let meta = "SELECT value FROM metadata WHERE key=$1";
    let (chats, stats, flag): (_, String, String) = match db {
        Database::Sqlite(p) => (
            sqlx::query_as(chats).fetch_all(p).await.unwrap(),
            sqlx::query_scalar(meta)
                .bind("cached_stats")
                .fetch_one(p)
                .await
                .unwrap(),
            sqlx::query_scalar(meta)
                .bind("backup_in_progress")
                .fetch_one(p)
                .await
                .unwrap(),
        ),
        Database::Postgres(p) => (
            sqlx::query_as(chats).fetch_all(p).await.unwrap(),
            sqlx::query_scalar(meta)
                .bind("cached_stats")
                .fetch_one(p)
                .await
                .unwrap(),
            sqlx::query_scalar(meta)
                .bind("backup_in_progress")
                .fetch_one(p)
                .await
                .unwrap(),
        ),
    };
    let stats: serde_json::Value = serde_json::from_str(&stats).unwrap();
    (chats, stats["messages"].as_i64().unwrap(), flag)
}

async fn empty(db: &Database) {
    sql(db, "DELETE FROM messages; DELETE FROM sync_status".into()).await;
}

fn three_chats() -> Transport {
    let mut client = Transport::new((1..=5).map(message).collect());
    client.chats = vec![44, 45, 46];
    client
}

/// Three chats with five messages, in pages of two. The database refuses the
/// rows of some chats from one id on.
async fn one_chat_fails(db: &Database, a: &Archive) {
    let two = 2.try_into().unwrap();
    for (name, broken) in [
        ("on the first page", &[(44, 1)][..]),
        ("after a stored page", &[(44, 3)]),
        ("in the last chat", &[(46, 3)]),
        ("in two chats", &[(44, 1), (45, 3)]),
    ] {
        empty(db).await;
        for (chat, from) in broken {
            let when = format!("WHEN (NEW.chat_id={chat} AND NEW.id>={from})");
            sql(
                db,
                match db {
                    Database::Sqlite(_) => format!(
                        "CREATE TRIGGER reject_{chat} BEFORE INSERT ON messages {when}
                     BEGIN SELECT RAISE(ABORT,'synthetic'); END"
                    ),
                    Database::Postgres(_) => format!(
                        "CREATE OR REPLACE FUNCTION reject() RETURNS trigger LANGUAGE plpgsql
                     AS 'BEGIN RAISE EXCEPTION ''synthetic''; END';
                     CREATE TRIGGER reject_{chat} BEFORE INSERT ON messages FOR EACH ROW {when}
                     EXECUTE FUNCTION reject()"
                    ),
                },
            )
            .await;
        }
        let mut client = three_chats();
        a.sweep(&mut client, time(), two).await.unwrap();
        assert_eq!(client.starts, [0, 0, 0], "refused rows are not tried again");
        let expected: Vec<_> = [44_i64, 45, 46]
            .map(|chat| {
                let from = broken.iter().find(|b| b.0 == chat).map_or(6, |b| b.1);
                let kept: i64 = from - 1;
                (chat, kept, kept, kept, kept as i32)
            })
            .into();
        let total = expected.iter().map(|c| c.1).sum();
        assert_eq!(
            saved(db).await,
            (expected.clone(), total, "0".into()),
            "{name}"
        );
        for (chat, _) in broken {
            let on = if matches!(db, Database::Postgres(_)) {
                "ON messages"
            } else {
                ""
            };
            sql(db, format!("DROP TRIGGER reject_{chat} {on}")).await;
        }
        // The next sweep goes on at the cursor. It loses and doubles nothing.
        client.starts.clear();
        a.sweep(&mut client, time(), two).await.unwrap();
        assert_eq!(
            client.starts,
            expected.iter().map(|c| c.3).collect::<Vec<_>>(),
            "{name}"
        );
        let full = [44, 45, 46].map(|chat| (chat, 5, 5, 5, 5)).to_vec();
        assert_eq!(saved(db).await, (full, 15, "0".into()), "{name}");
    }
    empty(db).await;
}

#[tokio::test]
async fn an_error_in_one_chat_leaves_the_others() {
    let (db, _, _dir, a) = setup().await;
    one_chat_fails(&db, &a).await;
    a_long_wait_costs_one_chat(&db, &a).await;
}

/// The old version of message 2 can never be stored. That costs no message
/// and does not hold the chat at its cursor.
async fn a_version_that_fails_costs_only_itself(db: &Database, a: &Archive) {
    empty(db).await;
    sql(db, "DELETE FROM message_versions".into()).await;
    let two = 2.try_into().unwrap();
    let mut client = three_chats();
    client.chats = vec![44];
    a.sweep(&mut client, time(), two).await.unwrap();
    let refuse = match db {
        Database::Sqlite(_) => {
            "CREATE TRIGGER no_version BEFORE INSERT ON message_versions WHEN NEW.message_id=2
             BEGIN SELECT RAISE(ABORT,'synthetic'); END"
        }
        Database::Postgres(_) => {
            "CREATE FUNCTION no_version() RETURNS trigger LANGUAGE plpgsql
             AS 'BEGIN RAISE EXCEPTION ''synthetic''; END';
             CREATE TRIGGER no_version BEFORE INSERT ON message_versions FOR EACH ROW
             WHEN (NEW.message_id=2) EXECUTE FUNCTION no_version()"
        }
    };
    sql(db, refuse.into()).await;
    sql(db, "UPDATE sync_status SET last_message_id=0".into()).await;
    let mut edited: Vec<Message> = (1..=5).map(message).collect();
    for m in &mut edited[..3] {
        m.text = format!("edited {}", m.id);
        m.edit_date = Some(time() + TimeDelta::hours(1));
    }
    let mut client = Transport::new(edited);
    a.sweep(&mut client, time() + TimeDelta::hours(2), two)
        .await
        .unwrap();
    // Changed or new texts, the saved position, versions of 1 and 3, all versions.
    const READ: &str = "SELECT
        (SELECT COUNT(*) FROM messages WHERE chat_id=44 AND text=CASE WHEN id<=3
            THEN 'edited ' ELSE 'item ' END || CAST(id AS TEXT)),
        (SELECT MAX(last_message_id) FROM sync_status WHERE chat_id=44),
        (SELECT COUNT(*) FROM message_versions WHERE message_id IN (1,3)),
        (SELECT COUNT(*) FROM message_versions)";
    let row: (i64, i64, i64, i64) = match db {
        Database::Sqlite(p) => sqlx::query_as(READ).fetch_one(p).await.unwrap(),
        Database::Postgres(p) => sqlx::query_as(READ).fetch_one(p).await.unwrap(),
    };
    assert_eq!(row, (5, 5, 2, 2));
    let on = if matches!(db, Database::Postgres(_)) {
        "ON message_versions"
    } else {
        ""
    };
    sql(db, format!("DROP TRIGGER no_version {on}")).await;
    sql(db, "DELETE FROM message_versions".into()).await;
    empty(db).await;
}

#[tokio::test]
async fn a_failed_message_version_costs_only_itself() {
    let (db, _, _dir, a) = setup().await;
    a_version_that_fails_costs_only_itself(&db, &a).await;
}

async fn counted(db: &Database) -> i64 {
    let (_, messages, _) = saved(db).await;
    messages
}

/// The flag stays set after the messages, until the caller has done the later
/// steps of the backup. The statistics count what is there at that time.
async fn the_flag_outlives_the_messages(db: &Database, a: &Archive) {
    empty(db).await;
    let two = 2.try_into().unwrap();
    a.sweep(&mut three_chats(), time(), two).await.unwrap();
    assert_eq!((counted(db).await, flag(db).await), (15, "0".into()));
    let later = || time() + TimeDelta::days(1);
    let mut running = a.begin(later()).await.unwrap();
    a.run(&mut running, &mut three_chats(), later(), two)
        .await
        .unwrap();
    assert_eq!(flag(db).await, "1");
    sql(db, "DELETE FROM messages WHERE chat_id=44 AND id>1".into()).await;
    assert_eq!(counted(db).await, 15);
    running.statistics(later).await.unwrap();
    assert_eq!((counted(db).await, flag(db).await), (11, "1".into()));
    running.end().await;
    assert_eq!(flag(db).await, "0");

    // A later step that fails or panics drops it. The exit waits for the reset.
    let dropped = a.begin(later()).await.unwrap();
    drop(dropped);
    ta_backup::resets().await;
    assert_eq!(flag(db).await, "0");

    // An older backup that ends late leaves the flag of a newer one.
    let older = a.begin(later()).await.unwrap();
    let newer = a.begin(later()).await.unwrap();
    older.end().await;
    assert_eq!(flag(db).await, "1");
    newer.end().await;
    assert_eq!(flag(db).await, "0");
    empty(db).await;
}

#[tokio::test]
async fn the_in_progress_flag_outlives_the_messages() {
    let (db, _, _dir, a) = setup().await;
    the_flag_outlives_the_messages(&db, &a).await;
}

/// A killed backup leaves its flag. The next one, good or failed, clears it.
#[tokio::test]
async fn the_next_backup_clears_the_flag_of_a_killed_one() {
    let (db, pool, _dir, a) = setup().await;
    for stop in [None, Some(3)] {
        a.sweep(&mut three_chats(), time(), 2.try_into().unwrap())
            .await
            .unwrap();
        sqlx::query("UPDATE metadata SET value='1' WHERE key='backup_in_progress'")
            .execute(&pool)
            .await
            .unwrap();
        empty(&db).await;
        let mut client = three_chats();
        client.interrupt = stop;
        let result = a.sweep(&mut client, time(), 2.try_into().unwrap()).await;
        assert_eq!(result.is_err(), stop.is_some());
        assert_eq!(flag(&db).await, "0");
    }
}

/// As 9.x, whose `finally` covers the start too. The mark of a newer backup stays.
#[tokio::test]
async fn a_failed_start_clears_the_flag_of_a_killed_backup() {
    let (db, pool, _dir, a) = setup().await;
    let killed = a.begin(time()).await.unwrap();
    std::mem::forget(killed);
    assert_eq!(flag(&db).await, "1");
    sqlx::query(
        "CREATE TRIGGER no_start BEFORE UPDATE ON metadata WHEN NEW.key='owner_id'
         BEGIN SELECT RAISE(ABORT,'synthetic'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    a.begin(time()).await.unwrap_err();
    assert_eq!(flag(&db).await, "0");
}

/// A database that does not answer holds up the exit for 3 seconds only.
#[tokio::test]
async fn a_blocked_reset_does_not_hold_up_the_exit() {
    let (db, pool, _dir, a) = setup().await;
    let running = a.begin(time()).await.unwrap();
    let held = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    drop(running);
    let start = std::time::Instant::now();
    ta_backup::resets().await;
    let waited = start.elapsed().as_secs_f64();
    assert!((2.9..6.0).contains(&waited), "{waited}");
    held.rollback().await.unwrap();
    a.settle().await;
    assert_eq!(flag(&db).await, "0");
}

/// 9.x only logs a flag that it cannot clear. A good backup stays good.
#[tokio::test]
async fn a_failed_reset_does_not_fail_the_sweep() {
    let (_db, pool, _dir, a) = setup().await;
    sqlx::query(
        "CREATE TRIGGER keep_flag BEFORE UPDATE ON metadata
         WHEN NEW.key='backup_in_progress' AND NEW.value='0' BEGIN SELECT RAISE(ABORT,'stuck'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    a.sweep(&mut three_chats(), time(), 2.try_into().unwrap())
        .await
        .unwrap();
    assert_eq!(in_progress(&pool).await, "1");
}

/// The first chat gets a long wait on every run. The others are still saved.
async fn a_long_wait_costs_one_chat(db: &Database, a: &Archive) {
    empty(db).await;
    let mut client = three_chats();
    client.refused = Some(44);
    for _ in 0..2 {
        a.sweep(&mut client, time(), 2.try_into().unwrap())
            .await
            .unwrap();
        let (chats, total, flag) = saved(db).await;
        assert_eq!(chats[1..], [(45, 5, 5, 5, 5), (46, 5, 5, 5, 5)]);
        assert_eq!((chats[0].1, total, flag), (0, 10, "0".into()));
    }
    assert_eq!(
        Error::Flood(4000).to_string(),
        "a wait of 4000 seconds is required"
    );
    empty(db).await;
}

/// Telegram rejects the session: `status` must not call that run finished.
/// The statistics stay older than its start.
#[tokio::test]
async fn a_rejected_session_leaves_the_run_unfinished() {
    let (db, pool, _dir, a) = setup().await;
    let two = 2.try_into().unwrap();
    a.sweep_with_clock(&mut three_chats(), time(), two, time)
        .await
        .unwrap();
    let mut client = Transport::new(vec![message(1), attachment(2, 71)]);
    client.chats = vec![47, 48];
    client.downloads.push_back(Err(Error::Unauthorized));
    let result = a
        .sweep(&mut client, time() + TimeDelta::hours(1), two)
        .await;
    assert!(matches!(result, Err(Error::Unauthorized)), "{result:?}");
    assert_eq!(client.starts, [0], "the next chat did start");
    let (started, calculated): (String, String) = sqlx::query_as(
        "SELECT (SELECT value FROM metadata WHERE key='last_backup_time'),
         (SELECT value FROM metadata WHERE key='stats_calculated_at')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let at = |s: &str| NaiveDateTime::parse_from_str(s.trim_end_matches('Z'), "%FT%T%.f").unwrap();
    assert!(at(&calculated) < at(&started), "{calculated} {started}");
    assert_eq!(flag(&db).await, "0");
}

/// The server ends the connection at the third message of the first chat. As in
/// 9.x, one cut costs no chat: it is tried once more after the others.
#[cfg(unix)]
async fn a_cut_connection_costs_no_chat(pool: &sqlx::PgPool, db: &Database, a: &Archive) {
    let two = 2.try_into().unwrap();
    let full = |chat| (chat, 5, 5, 5, 5);
    let first_row = "BEFORE INSERT ON messages FOR EACH ROW WHEN (NEW.chat_id=44 AND NEW.id=3)";
    // The moment, how often the server cuts, and what the first chat keeps.
    for (moment, cuts, kept) in [
        (first_row, 1, 5),
        (
            "BEFORE INSERT ON messages FOR EACH ROW WHEN (NEW.chat_id=44 AND NEW.id=4)",
            1,
            5,
        ),
        (
            "BEFORE INSERT OR UPDATE ON sync_status FOR EACH ROW WHEN (NEW.chat_id=44 AND NEW.last_message_id=4)",
            1,
            5,
        ),
        (
            "AFTER INSERT ON messages DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.chat_id=44 AND NEW.id=4)",
            1,
            5,
        ),
        // A second failure is final until the next backup.
        (first_row, 2, 2),
    ] {
        empty(db).await;
        let constraint = if moment.contains("DEFERRED") {
            "CONSTRAINT"
        } else {
            ""
        };
        sql(
            db,
            format!(
                "CREATE SEQUENCE cuts;
                CREATE FUNCTION cut() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN
                    IF nextval(''cuts'')<={cuts} THEN PERFORM pg_terminate_backend(pg_backend_pid()); END IF;
                    RETURN NEW; END';
                CREATE {constraint} TRIGGER cut {moment} EXECUTE FUNCTION cut()"
            ),
        )
        .await;
        let mut client = three_chats();
        a.sweep(&mut client, time(), two).await.unwrap();
        let reached: i64 = sqlx::query_scalar("SELECT last_value FROM cuts")
            .fetch_one(pool)
            .await
            .unwrap();
        assert!(reached >= cuts, "{moment}");
        // One more try, from the last stored page.
        assert_eq!(client.starts, [0, 0, 0, 2], "{moment}");
        let first = (44, kept, kept, kept, kept as i32);
        assert_eq!(
            saved(db).await,
            (vec![first, full(45), full(46)], kept + 10, "0".into()),
            "{moment}"
        );
        a.sweep(&mut client, time(), two).await.unwrap();
        assert_eq!(
            saved(db).await,
            ([44, 45, 46].map(full).to_vec(), 15, "0".into())
        );
        let table = if moment.contains("sync_status") {
            "sync_status"
        } else {
            "messages"
        };
        sql(
            db,
            format!("DROP TRIGGER cut ON {table}; DROP FUNCTION cut(); DROP SEQUENCE cuts"),
        )
        .await;
    }
    empty(db).await;
}

/// A locked SQLite file is not a lost connection. As in 9.x it costs the chat,
/// with no second wait for the same lock in this backup.
#[tokio::test]
async fn a_locked_file_costs_the_chat_and_no_second_try() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:///{}/archive.sqlite", dir.path().display());
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let options = pool.connect_options().as_ref().clone();
    let short = options.busy_timeout(std::time::Duration::from_millis(500));
    let short = sqlx::SqlitePool::connect_with(short).await.unwrap();
    let a = Archive::open(
        Database::Sqlite(short.clone()),
        dir.path().join("media"),
        33,
        1,
        "Synthetic",
    )
    .await
    .unwrap();
    let two = 2.try_into().unwrap();
    let mut client = three_chats();
    client.locks = Some(pool.clone());
    a.sweep(&mut client, time(), two).await.unwrap();
    assert_eq!(client.starts, [0, 0, 0]);
    let full = |chat| (chat, 5, 5, 5, 5);
    let (chats, stats, flag) = saved(&db).await;
    assert_eq!(chats[1..], [full(45), full(46)]);
    assert_eq!((chats[0].1, stats, flag), (0, 10, "0".into()));
    let held = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let busy = short.begin_with("BEGIN IMMEDIATE").await.err().unwrap();
    assert!(matches!(Error::from(busy), Error::Locked));
    held.rollback().await.unwrap();
    a.sweep(&mut client, time(), two).await.unwrap();
    assert_eq!(saved(&db).await.0, [44, 45, 46].map(full));
}

#[tokio::test]
async fn a_lost_database_ends_the_sweep_at_its_first_chat() {
    let (db, _, _dir, a) = setup().await;
    let mut client = three_chats();
    client.lost = Some(db);
    let result = a.sweep(&mut client, time(), 2.try_into().unwrap()).await;
    assert!(matches!(result, Err(Error::Disconnected)), "{result:?}");
    assert_eq!(client.starts, [0], "the next chat did start");
}

#[tokio::test]
async fn a_stop_in_one_chat_ends_the_sweep() {
    let (db, _, _dir, a) = setup().await;
    let mut client = three_chats();
    client.interrupt = Some(3);
    let result = a.sweep(&mut client, time(), 2.try_into().unwrap()).await;
    assert!(matches!(result, Err(Error::Interrupted)), "{result:?}");
    assert_eq!(client.starts, [0], "the next chat did start");
    assert_eq!(flag(&db).await, "0");
}
