// SPDX-License-Identifier: GPL-3.0-or-later
//! Values that PostgreSQL refuses. The backup stores what is left of them, and
//! one row that cannot be stored costs no other row.
#[path = "refused/cluster.rs"]
mod cluster;
use cluster::{Cluster, accept, huge, list, refuse, run, sqlite, texts};

use chrono::NaiveDateTime;
use serde_json::json;
use std::num::NonZeroUsize;
use ta_backup::{
    Archive, Client, Document, Folder, ForumTopic, HistoryMetadata, MediaMetadata, Message, Result,
    SenderProfile, SharedDialog, SharedKind, User,
};
use ta_db::Database;

const BAD: i64 = -1_000_000_000_007;
const GOOD: i64 = -9;

fn time() -> NaiveDateTime {
    "2024-02-03T04:05:06".parse().unwrap()
}

/// Longer than every limited column, with a zero character near the start.
fn wide(first: char) -> String {
    format!("{first}\0{}", "ñ".repeat(700))
}

/// Messages 1 to 5 in two chats. Message 3 of the first chat has `text`, and
/// every other value of it is bad when `wide` is set.
#[derive(Clone)]
struct Feed {
    text: String,
    wide: bool,
    edited: bool,
    last: i64,
    queue: Vec<i64>,
    chat: i64,
    /// Messages in a batch, and full batches between two saved positions.
    batches: (usize, i64),
}

impl Feed {
    fn new(text: &str) -> Self {
        Self {
            text: text.into(),
            wide: false,
            edited: false,
            last: 5,
            queue: vec![],
            chat: 0,
            batches: (100, 1),
        }
    }

    fn title(&self) -> String {
        if self.wide { wide('t') } else { "Room".into() }
    }
}

impl Client for Feed {
    fn checkpoint_interval(&self) -> i64 {
        self.batches.1
    }
    fn shared_dialog(&self, peer: i64) -> Option<SharedDialog<'_>> {
        let bad = self.wide && peer == BAD;
        Some(SharedDialog {
            kind: SharedKind::Group,
            title: if bad { self.title().leak() } else { "Room" },
            username: bad.then(|| &*wide('u').leak()),
            participants: Some(3),
            forum: bad,
        })
    }
    async fn topics(&mut self, _: i64) -> Result<Vec<ForumTopic>> {
        Ok(vec![ForumTopic {
            id: 1,
            title: wide('t'),
            date: time(),
            icon_color: 1,
            icon_emoji_id: Some(5),
            icon_emoji: Some(wide('i')),
            closed: false,
            pinned: false,
            hidden: false,
        }])
    }
    fn take_metadata(&mut self) -> Option<HistoryMetadata> {
        let id = self.queue.first().map_or(self.last, |next| next - 1);
        let bad = self.wide && self.chat == BAD && id == 3;
        let text = |c: char| if bad { wide(c) } else { c.to_string() };
        Some(HistoryMetadata {
            raw: json!({"entities": [{"type": "text_link", "offset": 0, "length": 1, "url": text('h')}],
                "poll": {"id": 9, "question": text('q'), "closed": bad && self.edited}}),
            sender: Some(SenderProfile {
                first: Some(text('f')),
                last: Some(text('l')),
                username: Some(text('u')),
                phone: Some(text('p')),
                ..Default::default()
            }),
            quote: Some(text('q')),
            media: Some(MediaMetadata {
                kind: "document",
                file_id: Some(900 + id),
                name: Some(text('n')),
                size: Some(3),
                mime: Some(text('m')),
                ..Default::default()
            }),
            ..Default::default()
        })
    }
    async fn dialogs(&mut self, archived: bool) -> Result<Vec<User>> {
        let chats = if archived { vec![] } else { vec![BAD, GOOD] };
        Ok(chats
            .into_iter()
            .map(|id| User {
                id,
                first_name: "Room".into(),
            })
            .collect())
    }
    async fn history(&mut self, peer: i64, after: i64) -> Result<()> {
        self.chat = peer;
        self.queue = (after + 1..=self.last).collect();
        Ok(())
    }
    async fn next_message(&mut self) -> Result<Option<Message>> {
        if self.queue.is_empty() {
            return Ok(None);
        }
        let id = self.queue.remove(0);
        let bad = self.chat == BAD && id == 3;
        let reactions = match (bad, self.wide) {
            // The first two are one reaction after the cut.
            (true, true) => vec![
                (wide('e'), i32::MAX),
                (wide('e') + "2", 7),
                ("\0".into(), 1),
            ],
            _ => vec![("ok".into(), 1)],
        };
        Ok(Some(Message {
            id,
            date: time(),
            sender: User {
                id: if bad { 21 } else { 20 },
                first_name: if bad && self.wide {
                    wide('s')
                } else {
                    "S".into()
                },
            },
            text: if bad {
                self.text.clone()
            } else {
                format!("m{id}")
            },
            reply_to: None,
            edit_date: (bad && self.edited).then(time),
            document: None,
            reactions: Some(reactions),
        }))
    }
    fn history_observed_at(&self) -> NaiveDateTime {
        time()
    }
    async fn download(&mut self, _: i64, _: i64, _: &Document) -> Result<Vec<u8>> {
        unreachable!()
    }
    async fn pinned(&mut self, _: i64, _: usize) -> Result<Vec<i64>> {
        Ok(vec![])
    }
    async fn folders(&mut self) -> Result<Vec<Folder>> {
        Ok(vec![Folder {
            id: 2,
            title: if self.wide { wide('t') } else { "F".into() },
            emoticon: self.wide.then(|| wide('e')),
            chat_ids: vec![],
        }])
    }
}

/// A new process: it knows only what the archive holds.
async fn sweep(db: &Database, feed: &Feed) {
    let dir = tempfile::tempdir().unwrap();
    let archive = Archive::open(db.clone(), dir.path().into(), 71, 1, "A")
        .await
        .unwrap();
    let batch = NonZeroUsize::new(feed.batches.0).unwrap();
    archive
        .sweep(&mut feed.clone(), time(), batch)
        .await
        .unwrap();
}

async fn ids(db: &Database, table: &str, chat: i64) -> String {
    let id = if table == "messages" {
        "id"
    } else {
        "message_id"
    };
    let sql = format!(
        "SELECT CAST({id} AS TEXT) FROM {table} WHERE chat_id={chat} GROUP BY {id} ORDER BY {id}"
    );
    list(db, &sql).await
}

async fn cursors(db: &Database) -> String {
    let sql = "SELECT CAST(last_message_id AS TEXT) FROM sync_status ORDER BY chat_id";
    list(db, sql).await
}

/// Walks every text column of the schema. A limited one that Telegram fills
/// must be filled to its limit here. A new column fails this test until it is
/// cleaned or named among those that hold our own words.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn every_text_column_takes_a_bad_value_on_postgres() {
    let cluster = Cluster::new();
    let db = cluster.database("walk").await;
    let mut feed = Feed::new(&wide('x'));
    feed.wide = true;
    sweep(&db, &feed).await;
    assert_eq!(ids(&db, "messages", BAD).await, "1,2,3,4,5");
    assert_eq!(ids(&db, "messages", GOOD).await, "1,2,3,4,5");
    // Message 3 with another file and text, so that both version tables fill.
    feed.edited = true;
    feed.text.push('y');
    feed.last = 6;
    run(
        &db,
        "UPDATE sync_status SET last_message_id=2;
         UPDATE media SET telegram_file_id='1' WHERE message_id=3",
    )
    .await;
    sweep(&db, &feed).await;
    let ours = [
        "chats.ref",
        "chats.type",
        "chat_folders.ref",
        "media.id",
        "media.type",
        "media.content_hash",
        "media.skip_reason",
        "media.telegram_file_id",
        "media_versions.media_id",
        "media_versions.type",
        "media_versions.telegram_file_id",
        "media_versions.content_hash",
        "media_versions.skip_reason",
        "media_versions.source",
        "message_versions.change_hash",
        "message_versions.source",
        "message_snapshots.kind",
        "message_snapshots.source",
        "reaction_history.source",
        "metadata.key",
        // Not written by the backup.
        "chats.first_name",
        "chats.last_name",
        "chats.phone",
        "custom_emoji.file_name",
        "custom_emoji.mime_type",
        "custom_emoji.alt",
        "custom_emoji.skip_reason",
    ];
    let columns = texts(
        &db,
        "SELECT table_name||'.'||column_name||' '||COALESCE(character_maximum_length,0)
         FROM information_schema.columns WHERE table_schema='public'
         AND data_type IN ('character varying','text') AND table_name IN ('chats','users','messages',
         'media','media_versions','message_versions','message_snapshots','reactions',
         'reaction_history','forum_topics','chat_folders','custom_emoji','metadata')
         ORDER BY 1",
    )
    .await;
    assert!(columns.len() > 50, "{}", columns.len());
    for column in columns.into_iter().flatten() {
        let (name, limit) = column.split_once(' ').unwrap();
        let (table, field) = name.split_once('.').unwrap();
        if ours.contains(&name) || limit == "0" {
            continue;
        }
        let sql = format!(
            "SELECT CAST(max(char_length({field})) AS TEXT) FROM {table} WHERE {field} LIKE '_\u{fffd}%'"
        );
        assert_eq!(list(&db, &sql).await, limit, "{name}");
    }
    // The columns without a limit, and the numbers.
    for (sql, value) in [
        (
            "SELECT text FROM messages WHERE chat_id<-9 AND id=3",
            format!("x\u{fffd}{}y", "ñ".repeat(700)),
        ),
        (
            "SELECT text FROM message_versions",
            format!("x\u{fffd}{}", "ñ".repeat(700)),
        ),
        (
            "SELECT substr(sender_name,1,2)||substr(reply_to_text,1,2) FROM messages WHERE chat_id<-9 AND id=3",
            "s\u{fffd}q\u{fffd}".into(),
        ),
        (
            "SELECT CAST(raw_data::jsonb->'poll'->>'question' LIKE '_\u{fffd}%' AS TEXT) FROM messages WHERE chat_id<-9 AND id=3",
            "true".into(),
        ),
        (
            "SELECT CAST(entities::jsonb->0->>'url' LIKE '_\u{fffd}%' AS TEXT) FROM message_versions",
            "true".into(),
        ),
        (
            "SELECT DISTINCT CAST(payload::jsonb->>'question' LIKE '_\u{fffd}%' AS TEXT) FROM message_snapshots WHERE chat_id<-9 AND message_id=3",
            "true".into(),
        ),
        (
            "SELECT CAST(count AS TEXT) FROM reactions WHERE chat_id<-9 AND message_id=3 ORDER BY count",
            "1,2147483647".into(),
        ),
    ] {
        assert_eq!(list(&db, sql).await, value, "{sql}");
    }
    db.close().await;
}

#[tokio::test]
async fn sqlite_keeps_every_value_as_it_came() {
    let db = sqlite().await;
    let mut feed = Feed::new(&wide('x'));
    feed.wide = true;
    sweep(&db, &feed).await;
    for (sql, first) in [
        ("SELECT title FROM chats WHERE id<-9", 't'),
        ("SELECT phone FROM users WHERE id=21", 'p'),
        (
            "SELECT mime_type FROM media WHERE chat_id<-9 AND message_id=3",
            'm',
        ),
        ("SELECT text FROM messages WHERE chat_id<-9 AND id=3", 'x'),
        ("SELECT title FROM chat_folders", 't'),
        ("SELECT icon_emoji FROM forum_topics", 'i'),
    ] {
        assert_eq!(list(&db, sql).await, wide(first), "{sql}");
    }
    let emoji = "SELECT CAST(count(*) AS TEXT) FROM reactions WHERE chat_id<-9 AND message_id=3";
    assert_eq!(list(&db, emoji).await, "3");
}

/// The database refuses each row in turn, also after the cleaning. Each costs
/// only itself, the chat gets complete, and the next start does not repeat it.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_refused_row_costs_only_itself_on_postgres() {
    let cluster = Cluster::new();
    let all = "1,2,3,4,5";
    let but = "1,2,4,5";
    for (name, table, when, stored) in [
        (
            "messages",
            "messages",
            "NEW.id=3 AND NEW.chat_id<-9",
            [but, but, but],
        ),
        (
            "media",
            "media",
            "NEW.message_id=3 AND NEW.chat_id<-9",
            [all, but, but],
        ),
        (
            "reactions",
            "reactions",
            "NEW.message_id=3 AND NEW.chat_id<-9",
            [all, but, but],
        ),
        // The files and reactions of this person's one message go with the name.
        ("users", "users", "NEW.id=21", [all, but, but]),
        ("chats", "chats", "NEW.title IS NOT NULL", [all; 3]),
    ] {
        for code in ["22021", "22001", "54000"] {
            let db = cluster.database(format!("{name}{code}").leak()).await;
            refuse(&db, table, when, code).await;
            let feed = Feed::new("m3");
            sweep(&db, &feed).await;
            for (table, ids_stored) in ["messages", "media", "reactions"].iter().zip(stored) {
                assert_eq!(
                    ids(&db, table, BAD).await,
                    ids_stored,
                    "{name} {code} {table}"
                );
                assert_eq!(ids(&db, table, GOOD).await, all, "{name} {code} {table}");
            }
            assert_eq!(cursors(&db).await, "5,5", "{name} {code}");
            // The next start asks only for what is new.
            sweep(&db, &Feed { last: 6, ..feed }).await;
            assert_eq!(cursors(&db).await, "6,6", "{name} {code}");
            assert_eq!(ids(&db, "messages", BAD).await, format!("{},6", stored[0]));
            db.close().await;
        }
    }
}

/// Any other error keeps the message: the position stays before it, and a
/// later start stores it.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn any_other_error_keeps_the_message_for_the_next_run_on_postgres() {
    let cluster = Cluster::new();
    // Disk full, a lock that is not available, a serialization failure, a
    // missing value, a broken constraint, an unknown error, no number left.
    for code in [
        "53100", "55P03", "40001", "23502", "23514", "P0001", "2200H",
    ] {
        for table in ["messages", "media", "reactions"] {
            let db = cluster.database(format!("{table}{code}").leak()).await;
            let id = if table == "messages" {
                "id"
            } else {
                "message_id"
            };
            refuse(&db, table, &format!("NEW.{id}=3 AND NEW.chat_id<-9"), code).await;
            let feed = Feed::new("m3");
            sweep(&db, &feed).await;
            assert_eq!(ids(&db, "messages", BAD).await, "", "{table} {code}");
            assert_eq!(ids(&db, "messages", GOOD).await, "1,2,3,4,5");
            assert_eq!(cursors(&db).await, "5", "{table} {code}");
            accept(&db, table).await;
            sweep(&db, &feed).await;
            for table in ["messages", "media", "reactions"] {
                assert_eq!(ids(&db, table, BAD).await, "1,2,3,4,5", "{table} {code}");
            }
            db.close().await;
        }
    }
}

/// The table has no number left for a new row. That is no fault of the value.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_used_up_sequence_keeps_the_messages_for_the_next_run_on_postgres() {
    let cluster = Cluster::new();
    let db = cluster.database("used_up").await;
    run(&db, "ALTER SEQUENCE reactions_id_seq MAXVALUE 2").await;
    let feed = Feed::new("m3");
    sweep(&db, &feed).await;
    assert_eq!(ids(&db, "messages", BAD).await, "");
    assert_eq!(cursors(&db).await, "");
    run(&db, "ALTER SEQUENCE reactions_id_seq NO MAXVALUE").await;
    sweep(&db, &feed).await;
    assert_eq!(ids(&db, "reactions", BAD).await, "1,2,3,4,5");
    assert_eq!(cursors(&db).await, "5,5");
    db.close().await;
}

/// The count of a chat holds only what is stored, and its position passes what
/// is set aside, also when that was a whole batch.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_message_set_aside_is_passed_and_not_counted_on_postgres() {
    let cluster = Cluster::new();
    // Messages in a batch, batches between two positions, refused, stored.
    for (name, batches, when, stored) in [
        ("one", (100, 1), "NEW.id=3", "1,2,4,5"),
        ("whole", (2, 1), "NEW.id IN (3,4)", "1,2,5"),
        ("late", (2, 100), "NEW.id IN (3,4)", "1,2,5"),
        ("tail", (5, 100), "NEW.id<6", ""),
        ("last", (1, 100), "NEW.id=5", "1,2,3,4"),
    ] {
        let db = cluster.database(name).await;
        let when = format!("NEW.chat_id<-9 AND {when}");
        refuse(&db, "messages", &when, "22021").await;
        let mut feed = Feed::new("m3");
        feed.batches = batches;
        let status = "SELECT last_message_id||' '||message_count FROM sync_status ORDER BY chat_id";
        let count = stored.split(',').filter(|id| !id.is_empty()).count();
        // The second start finds nothing new. It changes nothing.
        for _ in 0..2 {
            sweep(&db, &feed).await;
            assert_eq!(ids(&db, "messages", BAD).await, stored, "{name}");
            let expected = format!("5 {count},5 5");
            assert_eq!(list(&db, status).await, expected, "{name}");
        }
        feed.last = 6;
        sweep(&db, &feed).await;
        let expected = format!("6 {},6 6", count + 1);
        assert_eq!(list(&db, status).await, expected, "{name}");
        db.close().await;
    }
}

/// One line for each loss, and it says what is lost.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn each_loss_is_one_line_on_postgres() {
    if !cluster::logged_again(
        "each_loss_is_one_line_on_postgres",
        &[
            "The database refused a detail (22001). Retried message 2 without the sender profile, file download details or reaction counts.",
            "The database refused a message, set aside: message 3, 22021",
        ],
    ) {
        return;
    }
    let cluster = Cluster::new();
    let db = cluster.database("lines").await;
    refuse(
        &db,
        "media",
        "NEW.message_id IN (2,3) AND NEW.chat_id<-9",
        "22001",
    )
    .await;
    refuse(&db, "messages", "NEW.id=3 AND NEW.chat_id<-9", "22021").await;
    sweep(&db, &Feed::new("m3")).await;
    assert_eq!(ids(&db, "messages", BAD).await, "1,2,4,5");
}

/// A refused value in a batch must not hide that the database failed while the
/// messages were written one by one.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn an_error_after_a_refusal_still_keeps_the_later_messages_on_postgres() {
    let cluster = Cluster::new();
    let db = cluster.database("mixed").await;
    refuse(&db, "messages", "NEW.id=3 AND NEW.chat_id<-9", "22021").await;
    refuse(&db, "media", "NEW.message_id=4 AND NEW.chat_id<-9", "53100").await;
    let feed = Feed::new("m3");
    sweep(&db, &feed).await;
    assert_eq!(ids(&db, "messages", BAD).await, "1,2");
    assert_eq!(cursors(&db).await, "5");
    accept(&db, "media").await;
    sweep(&db, &feed).await;
    assert_eq!(ids(&db, "messages", BAD).await, "1,2,4,5");
    assert_eq!(cursors(&db).await, "5,5");
    db.close().await;
}

/// PostgreSQL refuses this text for its search column alone.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_text_too_big_to_search_is_set_aside_on_postgres() {
    let cluster = Cluster::new();
    let db = cluster.database("big").await;
    sweep(&db, &Feed::new(&huge())).await;
    assert_eq!(ids(&db, "messages", BAD).await, "1,2,4,5");
    assert_eq!(cursors(&db).await, "5,5");
    db.close().await;
}

/// Rows from before the cleaning hold an escaped U+0000. Reading the message
/// again is no change, and an edit finds the version stored before.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_row_from_before_the_cleaning_gets_no_false_version_on_postgres() {
    let cluster = Cluster::new();
    let db = cluster.database("before").await;
    let mut feed = Feed::new("m3");
    feed.wide = true;
    sweep(&db, &feed).await;
    // The closed poll is a new state. Nothing else changes.
    let again = "UPDATE sync_status SET last_message_id=0";
    run(&db, again).await;
    feed.edited = true;
    sweep(&db, &feed).await;
    let count = "SELECT CAST((SELECT count(*) FROM message_versions)*10+(SELECT count(*)
        FROM message_snapshots WHERE chat_id<-9 AND message_id=3) AS TEXT)";
    assert_eq!(list(&db, count).await, "1");
    run(
        &db,
        r"UPDATE messages SET raw_data=replace(raw_data,'\ufffd','\u0000') WHERE id=3;
          UPDATE message_snapshots SET payload=replace(payload,'\ufffd','\u0000') WHERE message_id=3",
    )
    .await;
    let old = r"SELECT CAST((SELECT count(*) FROM messages WHERE raw_data LIKE '%\\u0000%')*10+(SELECT count(*)
        FROM message_snapshots WHERE payload LIKE '%\\u0000%') AS TEXT)";
    assert_eq!(list(&db, old).await, "11");
    run(&db, again).await;
    sweep(&db, &feed).await;
    assert_eq!(list(&db, count).await, "1");
    db.close().await;
}

/// The checks above run only after a refusal. A normal run has no extra
/// statement for them.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_normal_run_writes_each_message_once_on_postgres() {
    let cluster = Cluster::new();
    let db = cluster.database("normal").await;
    let written = || {
        let log = cluster.log();
        let sent = log.lines().filter(|l| l.contains("execute "));
        sent.filter(|l| l.contains("INSERT INTO messages(")).count()
    };
    sweep(&db, &Feed::new("m3")).await;
    let sent = cluster.log().matches("execute ").count();
    println!("statements of a normal run: {sent}");
    assert_eq!(written(), 10);
    // The control: in each chat, one batch of two, then the refused message
    // twice and the other one once.
    refuse(&db, "messages", "NEW.id=6", "22021").await;
    let feed = Feed::new("m3");
    sweep(&db, &Feed { last: 7, ..feed }).await;
    assert_eq!(ids(&db, "messages", GOOD).await, "1,2,3,4,5,7");
    assert_eq!(written(), 18);
    db.close().await;
}
