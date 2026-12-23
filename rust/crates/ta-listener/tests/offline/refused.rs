// SPDX-License-Identifier: GPL-3.0-or-later
//! Live updates with a value that PostgreSQL refuses. Such an update costs only
//! that value, at every start. An error about anything else keeps the update.
use super::delivery::{bodies, endpoints, viewer};
use super::*;
use cluster::{Cluster, accept, list, refuse, run, sqlite, texts};
use serde_json::json;
use std::time::Duration;
use ta_telegram::tl::{Deserializable, Serializable};
use values::{CASES, Z, check, message, title, user};

#[path = "../../../ta-backup/tests/refused/cluster.rs"]
mod cluster;
#[path = "../../../ta-capture/src/tests/values.rs"]
mod values;

const BAD: i64 = -9;
const GOOD: i64 = -10;

/// Every file downloads.
struct Files;
impl Client for Files {
    async fn dialogs(&mut self, _: bool) -> Result<Vec<User>> {
        panic!()
    }
    async fn history(&mut self, _: i64, _: i64) -> Result<()> {
        panic!()
    }
    fn history_observed_at(&self) -> chrono::NaiveDateTime {
        unreachable!()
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
        Ok(vec![1, 2, 3])
    }
}

/// As the real journal: an envelope comes again at each start until its ack.
struct Wire(Feed);
impl Source for Wire {
    const TIMED_REACTIONS: bool = true;
    async fn batch(&mut self) -> ta_telegram::Result<&UpdateAndPeers> {
        self.0.batch().await
    }
    fn pending_id(&self) -> u64 {
        self.0.pending_id()
    }
    async fn ack(&mut self) -> ta_telegram::Result<()> {
        self.0.ack().await
    }
}

fn wire(envelopes: impl IntoIterator<Item = UpdateAndPeers>) -> Wire {
    Wire(Feed {
        queue: envelopes.into_iter().collect(),
        acks: 0,
        fail_ack: false,
        held: None,
    })
}

fn group(id: i64, title: String) -> e::Chat {
    let mut bytes: Vec<u8> = 0i32.to_bytes();
    bytes.extend(id.to_bytes());
    bytes.extend(title.to_bytes());
    bytes.extend(e::ChatPhoto::Empty.to_bytes());
    bytes.extend([3, 1, 1].iter().flat_map(|v: &i32| v.to_bytes()));
    t::Chat::from_bytes(&bytes).unwrap().into()
}

/// One message with its sender and its chat. Only the bad chat has the case.
fn one(chat: i64, id: i32, case: &str) -> UpdateAndPeers {
    let case = if chat == BAD { case } else { "" };
    let peer = PeerId::from_bot_api_dialog_id(chat).unwrap().into();
    let (updates, _, _) = batch(vec![new(message(peer, id, Some(case)))]);
    let mut people = vec![user(20, "").into()];
    // No later update brings a good name over the bad one.
    if !case.is_empty() {
        people.push(user(21, case).into());
    }
    (updates, people, vec![group(-chat, title(case))])
}

/// One start of the process. It ends when the feed is empty, or with an error.
async fn start(db: &Database, feed: &mut Wire) -> String {
    start_as(db, feed, false).await
}

/// `queued`: files download beside the updates, as in the real program. Then a
/// file row commits with its message. Without it, the row comes after it.
async fn start_as(db: &Database, feed: &mut Wire, queued: bool) -> String {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", dir.path().to_str().unwrap())]);
    let account = cfg.for_account(1).unwrap();
    let mut l = Listener::open(db.clone(), account, 100).await.unwrap();
    let _held = queued.then(|| l.file_downloads());
    let mut files = Files;
    let end = l.drive(feed, &mut files, pending());
    let end = tokio::time::timeout(Duration::from_secs(60), end).await;
    end.unwrap()
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default()
}

async fn ids(db: &Database, chat: i64) -> String {
    let sql =
        format!("SELECT CAST(id AS TEXT) FROM messages WHERE chat_id={chat} ORDER BY messages.id");
    list(db, &sql).await
}

const JOURNAL: &str =
    "SELECT CAST(count(*) AS TEXT) FROM metadata WHERE key LIKE 'listener:reaction:%'";

async fn each_case(db: &Database, case: &str) {
    let mut feed = wire([
        one(BAD, 1, case),
        one(GOOD, 1, case),
        one(BAD, 3, case),
        one(BAD, 4, case),
        one(GOOD, 2, case),
    ]);
    start(db, &mut feed).await;
    assert_eq!(feed.0.queue.len(), 0, "{case}: the first start stopped");
    // A restart meets nothing of it again.
    feed.0.queue.extend([one(BAD, 5, ""), one(GOOD, 3, "")]);
    start(db, &mut feed).await;
    assert_eq!(feed.0.queue.len(), 0, "{case}: the second start stopped");
    // Too big to search: the message is set aside.
    let aside = case == "text_huge" && db.is_postgres();
    let stored = if aside { "1,4,5" } else { "1,3,4,5" };
    assert_eq!(ids(db, BAD).await, stored, "{case}");
    assert_eq!(ids(db, GOOD).await, "1,2,3", "{case}");
    // As in 9.x, the live row has no quote, and a file above the size limit no row.
    if !case.starts_with("title") && !matches!(case, "size_big" | "quote_nul") {
        check(db, case, BAD).await;
    }
    assert_eq!(list(db, JOURNAL).await, "0", "{case}");
}

fn cases() -> impl Iterator<Item = &'static str> {
    // A group of this kind has no user name.
    CASES.iter().copied().filter(|c| *c != "username_chat_300")
}

#[tokio::test]
async fn sqlite_stores_each_value_as_it_came() {
    for case in cases() {
        each_case(&sqlite().await, case).await;
    }
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn postgres_stores_each_value_as_9x_does() {
    let cluster = Cluster::new();
    for case in cases() {
        let db = cluster.database(case).await;
        each_case(&db, case).await;
        db.close().await;
    }
}

/// The title comes with the bad message alone, so that no later one hides it.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_refused_title_is_stored_clean() {
    let cluster = Cluster::new();
    for case in ["title_nul", "title_300"] {
        let db = cluster.database(case).await;
        let mut feed = wire([one(BAD, 3, case), one(GOOD, 1, "")]);
        start(&db, &mut feed).await;
        assert_eq!(ids(&db, BAD).await + &ids(&db, GOOD).await, "31", "{case}");
        check(&db, case, BAD).await;
        db.close().await;
    }
}

/// What the rules do not know. The message stays whenever it can.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_refused_row_costs_only_itself() {
    let cluster = Cluster::new();
    for (table, when, code, stored) in [
        ("chats", "NEW.title='Room'", "22P05", "1,3,4"),
        ("media", "NEW.message_id=3", "22001", "1,3,4"),
        ("messages", "NEW.chat_id=-9 AND NEW.id=3", "22021", "1,4"),
        ("messages", "NEW.chat_id=-9 AND NEW.id=3", "54000", "1,4"),
        ("reactions", "NEW.message_id=3", "22003", "1,3,4"),
    ] {
        let name: &'static str = format!("{table}{code}").leak();
        let db = cluster.database(name).await;
        refuse(&db, table, when, code).await;
        let case = if table == "reactions" {
            "emoji_60"
        } else {
            "control_doc"
        };
        let mut feed = wire([
            one(BAD, 1, case),
            one(BAD, 3, case),
            one(BAD, 4, case),
            one(GOOD, 1, case),
        ]);
        start(&db, &mut feed).await;
        assert_eq!(feed.0.queue.len(), 0, "{name}");
        assert_eq!(ids(&db, BAD).await, stored, "{name}");
        assert_eq!(ids(&db, GOOD).await, "1", "{name}");
        assert_eq!(list(&db, JOURNAL).await, "0", "{name}");
        // Nothing of it waits for the next start.
        feed.0.queue.push_back(one(GOOD, 2, ""));
        start(&db, &mut feed).await;
        assert_eq!(ids(&db, GOOD).await, "1,2", "{name}");
        db.close().await;
    }
}

/// A full disk, a lock or a broken rule of ours says nothing about the value.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn any_other_error_keeps_the_update_for_the_next_start() {
    let cluster = Cluster::new();
    for code in ["53100", "40001", "55P03", "23502", "XX000", "2200H"] {
        let name: &'static str = format!("other{code}").leak();
        let db = cluster.database(name).await;
        refuse(&db, "messages", "NEW.chat_id=-9 AND NEW.id=3", code).await;
        let mut feed = wire([one(BAD, 1, ""), one(BAD, 3, ""), one(GOOD, 1, "")]);
        for _ in 0..2 {
            assert_ne!(start(&db, &mut feed).await, "", "{code}");
            assert_eq!(feed.0.queue.len(), 2, "{code}: the update is gone");
        }
        accept(&db, "messages").await;
        start(&db, &mut feed).await;
        assert_eq!(ids(&db, BAD).await, "1,3", "{code}");
        assert_eq!(ids(&db, GOOD).await, "1", "{code}");
        db.close().await;
    }
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_database_that_is_away_loses_no_update() {
    let cluster = Cluster::new();
    let db = cluster.database("away").await;
    let mut feed = wire([one(BAD, 1, "")]);
    start(&db, &mut feed).await;
    feed.0
        .queue
        .extend([one(BAD, 3, "text_nul"), one(GOOD, 1, "")]);
    let cfg = config(&[]);
    let mut l = Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap();
    cluster.stop();
    let mut files = Files;
    let end = l.drive(&mut feed, &mut files, pending());
    // An error or a wait. Never an acknowledged update.
    if let Ok(end) = tokio::time::timeout(Duration::from_secs(5), end).await {
        assert!(end.is_err());
    }
    assert_eq!(feed.0.queue.len(), 2);
    drop(l);
    cluster.start();
    start(&db, &mut feed).await;
    assert_eq!(feed.0.queue.len(), 0);
    assert_eq!(ids(&db, BAD).await, "1,3");
    check(&db, "text_nul", BAD).await;
}

/// [Wire] with new tries, as the real receiver makes them.
struct Again(Wire);
impl Source for Again {
    const TIMED_REACTIONS: bool = true;
    const PAUSES: &'static [f64] = &[0.05; 1000];
    async fn batch(&mut self) -> ta_telegram::Result<&UpdateAndPeers> {
        self.0.batch().await
    }
    fn pending_id(&self) -> u64 {
        self.0.pending_id()
    }
    async fn ack(&mut self) -> ta_telegram::Result<()> {
        self.0.ack().await
    }
}

/// Message 3 is refused. Then the disk is full for message 4 of the same
/// envelope, and the new tries must not meet message 3 again.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_new_try_does_not_meet_a_refused_update_again() {
    let lines = ["The database refused a message, set aside: message 3, 22021"];
    let name = "refused::a_new_try_does_not_meet_a_refused_update_again";
    if !cluster::logged_again(name, &lines) {
        return;
    }
    let cluster = Cluster::new();
    let db = cluster.database("again").await;
    refuse(&db, "messages", "NEW.id=3", "22021").await;
    refuse(&db, "media", "NEW.message_id=4", "53100").await;
    let mut envelope = one(BAD, 3, "");
    for next in [one(BAD, 4, "control_doc"), one(BAD, 5, "")] {
        envelope.0.extend(next.0);
    }
    let mut feed = Again(wire([envelope]));
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", dir.path().to_str().unwrap())]);
    let mut l = Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap();
    let _held = l.file_downloads();
    let mut files = Files;
    let repair = async {
        // Each try sends its insert of message 4 to the server.
        while cluster.log().matches("synthetic").count() < 5 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(ids(&db, BAD).await, "");
        accept(&db, "media").await;
    };
    let both = async { tokio::join!(l.drive(&mut feed, &mut files, pending()), repair) };
    let end = tokio::time::timeout(Duration::from_secs(60), both).await;
    assert!(end.unwrap().0.is_err(), "the feed is empty");
    assert_eq!(feed.0.0.queue.len(), 0);
    assert_eq!(ids(&db, BAD).await, "4,5");
}

#[tokio::test]
async fn a_failing_sqlite_write_loses_no_update() {
    let db = sqlite().await;
    run(
        &db,
        "CREATE TRIGGER full BEFORE INSERT ON messages WHEN NEW.id=3
         BEGIN SELECT RAISE(ABORT,'disk full'); END",
    )
    .await;
    let mut feed = wire([one(BAD, 1, ""), one(BAD, 3, "text_nul"), one(GOOD, 1, "")]);
    for _ in 0..2 {
        assert_ne!(start(&db, &mut feed).await, "");
        assert_eq!(feed.0.queue.len(), 2);
    }
    run(&db, "DROP TRIGGER full").await;
    start(&db, &mut feed).await;
    assert_eq!(ids(&db, BAD).await + &ids(&db, GOOD).await, "1,31");
    check(&db, "text_nul", BAD).await;
}

/// Reactions that an earlier process stored and did not write.
async fn journaled(db: &Database, case: &str) {
    let mut feed = wire([one(BAD, 1, ""), one(GOOD, 1, "")]);
    start(db, &mut feed).await;
    let prefix = ta_backup::listener_reaction_prefix(1);
    let at = 1_700_000_000_000_000_i64;
    let good = json!([at, [["ok", 1]]]).to_string();
    let one_of = |emoji: &str, count: i64| json!([at, [[emoji, count]]]).to_string();
    let key = format!("{prefix}{BAD}:1");
    let mut rows = vec![(format!("{prefix}{GOOD}:1"), good.clone())];
    match case {
        "good" => rows.push((key, good)),
        "emoji_60" => rows.push((key, one_of(&"e".repeat(60), 1))),
        "emoji_nul" => rows.push((key, one_of(Z, 1))),
        "count_big" => rows.push((key, one_of("ok", 1_000_000_000_000))),
        "not_json" => rows.push((key, "broken".into())),
        "bad_key" => rows.push((format!("{prefix}{BAD}"), good)),
        "rows_513" => rows.extend((2..=513).map(|i| (format!("{prefix}{BAD}:{i}"), good.clone()))),
        _ => unreachable!(),
    }
    for (key, value) in rows {
        let value = value.replace('\'', "''");
        run(
            db,
            &format!("INSERT INTO metadata(key,value) VALUES('{key}','{value}')"),
        )
        .await;
    }
    feed.0.queue.extend([one(BAD, 5, ""), one(GOOD, 2, "")]);
    start(db, &mut feed).await;
    assert_eq!(feed.0.queue.len(), 0, "{case}");
    assert_eq!(ids(db, BAD).await, "1,5", "{case}");
    assert_eq!(ids(db, GOOD).await, "1,2", "{case}");
    assert_eq!(list(db, JOURNAL).await, "0", "{case}");
    let reactions = |chat: i64| {
        format!("SELECT emoji||' '||count FROM reactions WHERE chat_id={chat} AND message_id=1")
    };
    assert_eq!(list(db, &reactions(GOOD)).await, "ok 1", "{case}");
    let pg = db.is_postgres();
    let bad = match case {
        "good" => "ok 1".into(),
        "emoji_60" => format!("{} 1", "e".repeat(if pg { 50 } else { 60 })),
        "emoji_nul" => format!("{} 1", if pg { "a\u{fffd}b" } else { Z }),
        // The others cannot be read, a count above 32 bits included.
        _ => String::new(),
    };
    assert_eq!(list(db, &reactions(BAD)).await, bad, "{case}");
}

const STORED: [&str; 7] = [
    "good",
    "emoji_60",
    "emoji_nul",
    "count_big",
    "not_json",
    "bad_key",
    "rows_513",
];

#[tokio::test]
async fn stored_reactions_never_stop_a_start_on_sqlite() {
    for case in STORED {
        journaled(&sqlite().await, case).await;
    }
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn stored_reactions_never_stop_a_start_on_postgres() {
    let cluster = Cluster::new();
    for case in STORED {
        let db = cluster.database(case).await;
        journaled(&db, case).await;
        db.close().await;
    }
}

/// A link with a bad address after a bad character: its place must still fit.
fn linked(mut m: t::Message) -> t::Message {
    m.entities = Some(vec![
        t::MessageEntityTextUrl {
            offset: 2,
            length: 1,
            url: Z.into(),
        }
        .into(),
    ]);
    m
}

type Frames = Vec<(String, Value)>;

/// New messages, a caption, an edit and a reaction, and what was sent of them.
async fn notices(db: &Database, server: &wiremock::MockServer, last: &str) -> (Frames, Vec<Value>) {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&[
        ("BACKUP_PATH", dir.path().to_str().unwrap()),
        ("EVENT_WEBHOOK_ENABLED", "true"),
        ("EVENT_WEBHOOK_METHOD", "PUT"),
        ("EVENT_WEBHOOK_URL", &format!("{}/events", server.uri())),
    ]);
    let mut l = Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap()
        .with_delivery(viewer(server))
        .unwrap();
    let mut pg = match db {
        Database::Postgres(pool) => {
            let mut pg = sqlx::postgres::PgListener::connect_with(pool)
                .await
                .unwrap();
            pg.listen("telegram_updates").await.unwrap();
            Some(pg)
        }
        _ => None,
    };
    let mut caption = linked(msg(7, 3, Z));
    caption.media = Some(values::file(901, "a/b", "f.bin", 3, None));
    let emoji = t::MessageReactions {
        min: false,
        can_see_list: false,
        reactions_as_tags: false,
        recent_reactions: None,
        top_reactors: None,
        results: vec![
            t::ReactionCount {
                chosen_order: None,
                reaction: t::ReactionEmoji { emoticon: Z.into() }.into(),
                count: 1,
            }
            .into(),
        ],
    };
    let react = t::UpdateMessageReactions {
        peer: t::PeerUser { user_id: 7 }.into(),
        msg_id: 2,
        top_msg_id: None,
        saved_peer_id: None,
        reactions: emoji.into(),
    };
    for update in [
        new(linked(msg(7, 2, Z))),
        new(caption),
        edit(linked(msg(7, 2, last)), 55),
        react.into(),
    ] {
        l.apply(&mut Files, &batch(vec![update])).await.unwrap();
    }
    l.close_delivery().await;
    let mut frames = Vec::new();
    if let Some(pg) = &mut pg {
        while let Ok(next) = tokio::time::timeout(Duration::from_millis(500), pg.recv()).await {
            frames.push(serde_json::from_str(next.unwrap().payload()).unwrap());
        }
    } else {
        frames = bodies(server, "/internal/push").await;
    }
    let kind = |f: Value| (f["type"].as_str().unwrap().to_owned(), f["data"].clone());
    let frames = frames.into_iter().map(kind).collect();
    (frames, bodies(server, "/events").await)
}

fn frame<'a>(frames: &'a Frames, kind: &str, id: i64) -> &'a Value {
    let of = |(k, d): &&(String, Value)| {
        k == kind && (d["message_id"] == id || d["message"]["id"] == id)
    };
    &frames
        .iter()
        .find(of)
        .unwrap_or_else(|| panic!("no {kind} {id}"))
        .1
}

/// The text and the entities the archive holds of this message.
async fn held(db: &Database, id: i64) -> (String, Value) {
    let sql = format!("SELECT text FROM messages WHERE chat_id=7 AND id={id}");
    let raw = list(db, &sql.replace("text", "raw_data")).await;
    let raw: Value = serde_json::from_str(&raw).unwrap();
    (list(db, &sql).await, raw["entities"].clone())
}

async fn notices_say_what_is_stored(db: Database) {
    let server = endpoints(200).await;
    let last = format!("{Z}!");
    let (frames, events) = notices(&db, &server, &last).await;
    let clean = |s: &str| {
        if db.is_postgres() {
            s.replace('\0', "\u{fffd}")
        } else {
            s.into()
        }
    };
    let (text, entities) = held(&db, 2).await;
    assert_eq!(text, clean(&last));
    assert_eq!(entities[0]["url"], clean(Z));
    assert_eq!(
        (&entities[0]["offset"], &entities[0]["length"]),
        (&json!(2), &json!(1))
    );
    let edited = frame(&frames, "edit", 2);
    assert_eq!(edited["new_text"], text);
    assert_eq!(edited["entities"], entities);
    let event = events
        .iter()
        .find(|e| e["event"] == "message_edited")
        .unwrap();
    assert_eq!(event["new_text"], text);
    assert_eq!(event["old_text"], clean(Z));
    for id in [2, 3] {
        let row = &frame(&frames, "new_message", id)["message"];
        assert_eq!(row["text"], clean(Z), "{id}");
        assert_eq!(row["raw_data"]["entities"][0]["url"], clean(Z), "{id}");
    }
    let (text, entities) = held(&db, 3).await;
    let caption = &frame(&frames, "new_message", 3)["message"];
    assert_eq!(caption["text"], text);
    assert_eq!(caption["raw_data"]["entities"], entities);
    let emoji = list(&db, "SELECT emoji FROM reactions WHERE message_id=2").await;
    assert_eq!(emoji, clean(Z));
    let reactions = &frame(&frames, "reaction", 2)["reactions"];
    assert_eq!(reactions, &json!([{"emoji":emoji,"count":1}]));
}

#[tokio::test]
async fn notices_say_what_sqlite_holds() {
    notices_say_what_is_stored(sqlite().await).await;
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn notices_say_what_postgres_holds() {
    let cluster = Cluster::new();
    notices_say_what_is_stored(cluster.database("notices").await).await;
}

/// No notice of an edit that the archive could not store.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_refused_edit_sends_no_notice() {
    let cluster = Cluster::new();
    let db = cluster.database("unsaid").await;
    refuse(&db, "messages", "NEW.text='refused'", "22021").await;
    let server = endpoints(200).await;
    let (frames, events) = notices(&db, &server, "refused").await;
    assert_eq!(held(&db, 2).await.0, "a\u{fffd}b");
    let kinds: Vec<_> = frames.iter().map(|f| f.0.as_str()).collect();
    assert_eq!(kinds, ["new_message", "new_message", "reaction"]);
    assert!(events.iter().all(|e| e["event"] != "message_edited"));
}

/// The rest of a long text comes later, and the archive refuses it.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_late_text_that_is_refused_leaves_the_cut_one() {
    let cluster = Cluster::new();
    let db = cluster.database("late").await;
    refuse(&db, "messages", "NEW.text='The north lot'", "22021").await;
    let mut files = files::Slow::new(9);
    files.texts = vec![
        files::rich(2, "The north lot", false, None),
        files::rich(3, "The south\0lot", false, None),
    ];
    let cfg = config(&[]);
    let mut l = Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap();
    let feed = [
        vec![new(files::rich(2, "The north", true, None))],
        vec![new(files::rich(3, "The south", true, None))],
    ];
    files::beside(&mut l, &files, feed, async {
        for _ in 0..200 {
            let left = "SELECT key FROM metadata WHERE key LIKE 'listener_rich:%'";
            let south = "SELECT text FROM messages WHERE id=3 AND text LIKE '%lot'";
            if texts(&db, left).await.is_empty() && !texts(&db, south).await.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    let stored = list(&db, "SELECT text FROM messages ORDER BY id").await;
    assert_eq!(stored, "The north,The south\u{fffd}lot");
    assert_eq!(l.stats().errors, 1);
    let left = "SELECT CAST(count(*) AS TEXT) FROM metadata WHERE key LIKE 'listener_rich:%'";
    assert_eq!(list(&db, left).await, "0");
}

/// What the viewer is told of these updates.
async fn told(db: &Database, updates: Vec<e::Update>, queued: bool) -> Frames {
    let server = endpoints(200).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", dir.path().to_str().unwrap())]);
    let mut l = Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap()
        .with_delivery(viewer(&server))
        .unwrap();
    let _held = queued.then(|| l.file_downloads());
    let Database::Postgres(pool) = db else {
        unreachable!()
    };
    let mut pg = sqlx::postgres::PgListener::connect_with(pool)
        .await
        .unwrap();
    pg.listen("telegram_updates").await.unwrap();
    for update in updates {
        l.apply(&mut Files, &batch(vec![update])).await.unwrap();
    }
    l.close_delivery().await;
    let mut frames = Frames::new();
    while let Ok(next) = tokio::time::timeout(Duration::from_millis(500), pg.recv()).await {
        let f: Value = serde_json::from_str(next.unwrap().payload()).unwrap();
        frames.push((f["type"].as_str().unwrap().to_owned(), f["data"].clone()));
    }
    frames
}

/// The edit has committed when its poll cannot be kept as an old state.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_refused_snapshot_does_not_hold_back_the_notice() {
    let cluster = Cluster::new();
    let db = cluster.database("states").await;
    refuse(&db, "message_snapshots", "NEW.message_id=3", "22021").await;
    let peer = PeerId::from_bot_api_dialog_id(7).unwrap().into();
    let first = message(peer, 3, Some("poll_nul"));
    let mut second = first.clone();
    second.message = "closed".into();
    let Some(e::MessageMedia::Poll(v)) = &mut second.media else {
        unreachable!()
    };
    let e::Poll::Poll(poll) = &mut v.poll;
    poll.closed = true;
    let frames = told(&db, vec![new(first), edit(second, 55)], false).await;
    assert_eq!(held(&db, 3).await.0, "closed");
    assert_eq!(frame(&frames, "edit", 3)["new_text"], "closed");
    let states = "SELECT CAST(count(*) AS TEXT) FROM message_snapshots";
    assert_eq!(list(&db, states).await, "0");
}

/// The message is stored, so the viewer hears of it without its file.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_refused_file_row_does_not_hold_back_the_notice() {
    let cluster = Cluster::new();
    for (name, queued) in [("inline", false), ("queued", true)] {
        let db = cluster.database(name).await;
        refuse(&db, "media", "NEW.message_id=3", "22001").await;
        let peer = PeerId::from_bot_api_dialog_id(7).unwrap().into();
        let file = message(peer, 3, Some("control_doc"));
        let frames = told(&db, vec![new(file)], queued).await;
        assert_eq!(held(&db, 3).await.0, "m3", "{name}");
        let sent = &frame(&frames, "new_message", 3)["message"];
        assert_eq!(sent["text"], "m3", "{name}");
        assert_eq!(sent["media"], Value::Null, "{name}");
        db.close().await;
    }
}

/// The settings choose a file by the type it came with. The archive then
/// stores what fits of that type.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn the_download_filter_reads_the_type_as_it_came() {
    let cluster = Cluster::new();
    let db = cluster.database("types").await;
    let fits = format!("a/{}", "x".repeat(98));
    let long = format!("b/{}", "x".repeat(108));
    let dir = tempfile::tempdir().unwrap();
    let cfg = config(&[
        ("BACKUP_PATH", dir.path().to_str().unwrap()),
        ("DOWNLOAD_DOCUMENT_MIME_TYPES", &format!("{fits},{long}")),
    ]);
    let mut l = Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap();
    // The second one is another type. Only its cut form is a chosen one.
    let kinds = [fits.clone(), format!("{fits}y"), long.clone()];
    for (id, mime) in (1..).zip(&kinds) {
        let mut m = msg(7, id, "file");
        m.media = Some(values::file(900 + i64::from(id), mime, "f.bin", 3, None));
        l.apply(&mut Files, &batch(vec![new(m)])).await.unwrap();
    }
    let rows =
        "SELECT message_id||' '||downloaded||' '||length(mime_type) FROM media ORDER BY message_id";
    // As in 9.x, a file that the settings leave out has no row.
    assert_eq!(list(&db, rows).await, "1 1 100,3 1 100");
    assert_eq!(ids(&db, 7).await, "1,2,3");
}

/// Message 5 with this file, new or as an edit of it.
fn five(file: i64, edited: bool) -> UpdateAndPeers {
    let peer = PeerId::from_bot_api_dialog_id(BAD).unwrap().into();
    let mut m = message(peer, 5, None);
    m.media = Some(values::file(file, "a/b", "f.bin", 3, None));
    let mut envelope = one(BAD, 5, "");
    envelope.0 = if edited {
        m.message = "changed".into();
        batch(vec![edit(m, 1_700_000_100)]).0
    } else {
        batch(vec![new(m)]).0
    };
    envelope
}

/// The database refuses the file row of message 3, all of message 4, and the
/// row of the file that an edit of message 5 brings in place of the first one.
/// Only message 4 is lost.
async fn losses(queued: bool) {
    let cluster = Cluster::new();
    let db = cluster.database("lines").await;
    // Without the queue, the row of the new file waits first, and its download
    // writes it after the edit has committed.
    let written = if queued { "" } else { " AND NEW.downloaded=1" };
    let files = format!("NEW.message_id=3 OR NEW.telegram_file_id='905'{written}");
    refuse(&db, "media", &files, "22001").await;
    refuse(&db, "messages", "NEW.id=4", "22021").await;
    let mut feed = wire([
        one(BAD, 1, ""),
        one(BAD, 3, "control_doc"),
        one(BAD, 4, ""),
        five(904, false),
        five(905, true),
    ]);
    start_as(&db, &mut feed, queued).await;
    assert_eq!(feed.0.queue.len(), 0);
    let rows = "SELECT id||' '||sender_id||' '||text FROM messages ORDER BY id";
    assert_eq!(list(&db, rows).await, "1 20 m1,3 21 m3,5 20 changed");
    let files = "SELECT message_id||' '||telegram_file_id||' '||downloaded FROM media";
    let left = if queued { "5 904 0" } else { "5 905 0" };
    assert_eq!(list(&db, files).await, left);
    // With the queue, the names that came with message 3 are lost too.
    let person = "SELECT CAST(count(*) AS TEXT) FROM users WHERE id=21";
    assert_eq!(list(&db, person).await, if queued { "0" } else { "1" });
}

/// One line for each loss, and it says what is lost.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn each_loss_is_one_line() {
    let lines = [
        "The database refused a file row, set aside: message 3, 22001",
        "The database refused a message, set aside: message 4, 22021",
        "The database refused a file row, set aside: message 5, 22001",
    ];
    if cluster::logged_again("refused::each_loss_is_one_line", &lines) {
        losses(false).await;
    }
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn each_loss_is_one_line_with_a_download_queue() {
    let detail = |id| {
        format!(
            "The database refused a detail (22001). Retried message {id} without the attachment or sender and chat profiles."
        )
    };
    let (three, five) = (detail(3), detail(5));
    let lines = [
        three.as_str(),
        "The database refused a message, set aside: message 4, 22021",
        five.as_str(),
    ];
    if cluster::logged_again(
        "refused::each_loss_is_one_line_with_a_download_queue",
        &lines,
    ) {
        losses(true).await;
    }
}

/// The file has arrived, and only then the database fails to record it. The
/// next backup finds the row still pending.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_download_that_is_not_recorded_is_one_line() {
    // A refused value, and a full disk.
    let codes = ["22001", "53100"];
    let lines = codes.map(|code| {
        format!(
            "Could not confirm recording the downloaded file for message 3, DatabaseError (code {code})"
        )
    });
    if !cluster::logged_again(
        "refused::a_download_that_is_not_recorded_is_one_line",
        &lines.each_ref().map(String::as_str),
    ) {
        return;
    }
    let server = endpoints(200).await;
    for code in codes {
        let cluster = Cluster::new();
        let db = cluster.database("late_file").await;
        refuse(&db, "media", "NEW.downloaded=1", code).await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = config(&[("BACKUP_PATH", dir.path().to_str().unwrap())]);
        let mut l = Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100)
            .await
            .unwrap()
            .with_delivery(viewer(&server))
            .unwrap();
        let Database::Postgres(pool) = &db else {
            unreachable!()
        };
        let mut pg = sqlx::postgres::PgListener::connect_with(pool)
            .await
            .unwrap();
        pg.listen("telegram_updates").await.unwrap();
        let peer = PeerId::from_bot_api_dialog_id(7).unwrap().into();
        let feed = [vec![new(message(peer, 3, Some("control_doc")))]];
        let kinds = files::beside(&mut l, &files::Slow::new(9), feed, async {
            while !cluster.log().contains("ERROR:  synthetic") {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            // The worker goes on meanwhile: a second notice would come here.
            let mut kinds = vec![];
            while let Ok(next) = tokio::time::timeout(Duration::from_secs(1), pg.recv()).await {
                let f: Value = serde_json::from_str(next.unwrap().payload()).unwrap();
                kinds.push(f["type"].as_str().unwrap().to_owned());
            }
            kinds
        })
        .await;
        assert_eq!(kinds, ["new_message"], "{code}");
        assert_eq!(held(&db, 3).await.0, "m3", "{code}");
        let rows = "SELECT message_id||' '||downloaded||' '||(file_path IS NULL) FROM media";
        assert_eq!(list(&db, rows).await, "3 0 true", "{code}");
    }
}
