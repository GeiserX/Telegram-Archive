// SPDX-License-Identifier: GPL-3.0-or-later
//! The `message_new` webhook (#1040). The expected bodies are those that the
//! 9.x listener sent for the same updates, with Telethon's own dispatch.
use super::files::{Open, Slow as Files, preview, rich};
use super::names::{from, joined, user};
use super::*;
use serde_json::json;
use std::{
    collections::HashSet,
    sync::Mutex,
    time::{Duration, Instant},
};
use ta_listener::{RealtimeConfig, SenderLookup, Senders};
use ta_telegram::tl::{Deserializable, Serializable};
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};

const GROUP: i64 = -9;
const USER: i64 = 123_456_789;
const ALL: &str = "message_new,message_edited,message_deleted";

/// The tests that send about 100 events at once take turns. Each holds about
/// 200 sockets, and macOS allows 256 open files per process by default. The
/// mock server stops for good when it cannot open one more. Windows has no such
/// limit, and there each of these tests takes minutes.
#[cfg(unix)]
static MANY_SOCKETS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn sqlite() -> Database {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    db
}

/// Each scenario runs on both databases.
macro_rules! scenarios {
    ($($name:ident)*) => {
        mod on_sqlite {
            $(#[tokio::test] async fn $name() { super::$name(super::sqlite().await).await })*
        }
        #[cfg(unix)]
        mod on_postgres {
            use super::super::postgres::cluster;
            $(#[tokio::test] #[ignore = "needs initdb, pg_ctl and pg_trgm"] async fn $name() {
                let (_cluster, db) = cluster().await;
                super::$name(db.clone()).await;
                db.close().await;
            })*
        }
    };
}
scenarios! {
    a_new_message_sends_its_event_once_as_9x_does
    every_kind_of_message_sends_the_body_9x_sends
    the_default_events_leave_new_messages_out
    only_the_chosen_chats_send_events
    a_failed_insert_sends_nothing
    a_message_the_archive_holds_sends_nothing
    a_message_a_backup_stores_meanwhile_sends_nothing
    each_album_item_sends_its_own_event
    an_old_message_stored_from_an_edit_sends_nothing
    an_edit_before_its_own_new_message_sends_one_event
    a_service_message_sends_nothing
    a_refused_event_changes_nothing_for_the_message
    edits_and_deletions_say_whose_message_it_was
    a_replay_after_a_failed_media_write_sends_no_second_event
    a_late_name_is_in_the_one_event
    a_lookup_without_a_name_still_sends_the_event
    a_name_stored_during_the_lookup_is_in_the_event
    an_edit_and_a_deletion_wait_behind_their_new_message
    a_failed_lookup_releases_every_waiting_event_in_order
    a_lookup_that_ends_at_its_limit_releases_them_too
    a_waiting_edit_follows_even_the_retry_of_its_new_message
    message_new_alone_keeps_waiting_through_an_edit
    an_edit_behind_one_hundred_waiting_events_keeps_order_and_name
    a_lookup_that_hangs_delays_only_its_own_event
    a_long_download_delays_no_event
    event_101_waits_and_arrives_with_its_name
    a_stop_sends_every_waiting_event
}

async fn hook(status: u16) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/events"))
        .respond_with(ResponseTemplate::new(status))
        .mount(&server)
        .await;
    server
}

fn settings(server: &MockServer, events: &str, more: &[(&str, &str)]) -> Config {
    let url = format!("{}/events", server.uri());
    let mut pairs = vec![
        ("EVENT_WEBHOOK_ENABLED", "true"),
        ("EVENT_WEBHOOK_URL", &url),
        ("LISTEN_DELETIONS", "true"),
        ("LISTEN_CHAT_ACTIONS", "true"),
    ];
    if !events.is_empty() {
        pairs.push(("EVENT_WEBHOOK_EVENTS", events));
    }
    pairs.extend(more);
    config(&pairs)
}

async fn live<'a>(db: &Database, cfg: &'a Config) -> Listener<'a> {
    // No viewer listens there. A refused push is no error.
    let viewer = RealtimeConfig {
        viewer_host: "127.0.0.1".into(),
        viewer_port: 9,
        ..Default::default()
    };
    Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap()
        .with_delivery(viewer)
        .unwrap()
}

/// Closes the delivery on a clock that stands still, so that a slow machine
/// does not reach the 2 seconds the listener gives it.
async fn stop(l: &mut Listener<'_>) {
    let (done, wait) = std::sync::mpsc::channel::<()>();
    // Tokio moves a paused clock forward only while no blocking task runs.
    let hold = tokio::task::spawn_blocking(move || wait.recv_timeout(Duration::from_secs(60)));
    tokio::time::pause();
    l.close_delivery().await;
    tokio::time::resume();
    drop(done);
    let _ = hold.await;
}

/// The events so far. It waits until there are `count`, then a little longer
/// for one too many.
async fn events(server: &MockServer, count: usize) -> Vec<Value> {
    let limit = Instant::now() + Duration::from_secs(10);
    loop {
        let requests = server.received_requests().await.unwrap();
        if requests.len() >= count || Instant::now() > limit {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let requests = server.received_requests().await.unwrap();
    let events: Vec<Value> = requests.iter().map(|r| r.body_json().unwrap()).collect();
    assert_eq!(events.len(), count, "{events:#?}");
    events
}

fn ids(events: &[Value]) -> Vec<(&str, i64)> {
    let id = |e: &'_ Value| e["message_id"].as_i64().unwrap();
    let mut ids: Vec<_> = events
        .iter()
        .map(|e| (e["event"].as_str().unwrap(), id(e)))
        .collect();
    ids.sort_by_key(|e| e.1);
    ids
}

/// The body 9.x sends for message `id` in the group, with these changes.
fn body(id: i64, name: &str, changes: Value) -> Value {
    let mut body = json!({"event":"message_new","account_id":1,"chat_id":GROUP,
        "chat_title":"Test Group","message_id":id,"sender_id":USER.to_string(),
        "sender_name":name,"date":"1970-01-01T00:00:40+00:00","text":"hello","old_text":"",
        "new_text":"","media_type":"","is_outgoing":0});
    for (key, value) in changes.as_object().unwrap() {
        body[key] = value.clone();
    }
    body
}

fn hello(id: i32, sender: i64) -> t::Message {
    let mut m = from(id, sender);
    m.message = "hello".into();
    m
}

fn chat_bytes(head: &[i32], id: i64, title: &str, tail: &[i32]) -> Vec<u8> {
    let mut bytes: Vec<u8> = head.iter().flat_map(|v| v.to_bytes()).collect();
    bytes.extend(id.to_bytes());
    bytes.extend(title.to_owned().to_bytes());
    bytes.extend(e::ChatPhoto::Empty.to_bytes());
    bytes.extend(tail.iter().flat_map(|v| v.to_bytes()));
    bytes
}

/// An envelope with the group, a channel and these people.
fn envelope(updates: Vec<e::Update>, people: Vec<t::User>) -> UpdateAndPeers {
    let group = chat_bytes(&[0], 9, "Test Group", &[3, 1, 1]);
    // Bit 5 makes it a broadcast channel.
    let channel = chat_bytes(&[1 << 5, 0], 8, "Test Channel", &[1]);
    let (updates, _, _) = batch(updates);
    (
        updates,
        people.into_iter().map(Into::into).collect(),
        vec![
            t::Chat::from_bytes(&group).unwrap().into(),
            t::Channel::from_bytes(&channel).unwrap().into(),
        ],
    )
}

fn bare(id: i32, sender: i64) -> UpdateAndPeers {
    envelope(vec![new(hello(id, sender))], vec![])
}

/// Names each person after the id, except those whose request hangs until the
/// test ends it as a request ends at its limit.
#[derive(Default)]
struct People {
    hang: HashSet<i64>,
    end: tokio::sync::Notify,
    unknown: HashSet<i64>,
    asked: Mutex<Vec<i64>>,
}

impl People {
    /// Waits until so many requests are out.
    async fn asked_for(&self, count: usize) {
        let limit = Instant::now() + Duration::from_secs(10);
        while self.asked.lock().unwrap().len() < count {
            assert!(Instant::now() < limit, "fewer than {count} requests");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

impl Senders for People {
    async fn sender(&self, _: i64, _: i32, id: i64) -> ta_telegram::Result<Option<t::User>> {
        self.asked.lock().unwrap().push(id);
        if self.hang.contains(&id) {
            self.end.notified().await;
            return Err(ta_telegram::Error::Invalid("no answer"));
        }
        let known = !self.unknown.contains(&id);
        Ok(known.then(|| user(id, &format!("Test User{}", id - USER))))
    }

    async fn title(&self, id: i64) -> ta_telegram::Result<Option<String>> {
        self.asked.lock().unwrap().push(id);
        self.end.notified().await;
        Err(ta_telegram::Error::Rpc {
            code: 400,
            name: "CHANNEL_PRIVATE".into(),
            value: None,
        })
    }
}

/// Telegram gives a name only to the first request.
#[derive(Default)]
struct Once(People);

impl Senders for Once {
    async fn sender(&self, c: i64, m: i32, id: i64) -> ta_telegram::Result<Option<t::User>> {
        let first = self.0.asked.lock().unwrap().is_empty();
        let name = self.0.sender(c, m, id).await?;
        Ok(name.filter(|_| first))
    }
}

/// Runs the lookup beside `work`, as `run` does.
async fn beside<T>(
    lookup: SenderLookup,
    people: &impl Senders,
    work: impl Future<Output = T>,
) -> T {
    tokio::select! {
        () = lookup.run(people) => unreachable!(),
        done = work => done,
    }
}

async fn execute(db: &Database, sqlite: &'static str, postgres: &'static str) {
    match db {
        Database::Sqlite(p) => drop(sqlx::raw_sql(sqlite).execute(p).await.unwrap()),
        Database::Postgres(p) => drop(sqlx::raw_sql(postgres).execute(p).await.unwrap()),
    }
}

async fn stored(db: &Database) -> i64 {
    const COUNT: &str = "SELECT count(*) FROM messages";
    match db {
        Database::Sqlite(p) => sqlx::query_scalar(COUNT).fetch_one(p).await.unwrap(),
        Database::Postgres(p) => sqlx::query_scalar(COUNT).fetch_one(p).await.unwrap(),
    }
}

async fn a_new_message_sends_its_event_once_as_9x_does(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, "message_new", &[]);
    let mut l = live(&db, &cfg).await;
    let mut m = hello(1, USER);
    m.message = "say \"hi\"\n🎉".into();
    let update = envelope(vec![new(m)], vec![user(USER, "Test Carried")]);
    l.apply(&mut Offline, &update).await.unwrap();
    // Telegram delivers it twice.
    l.apply(&mut Offline, &update).await.unwrap();
    let text = json!({"text":"say \"hi\"\n🎉"});
    assert_eq!(events(&server, 1).await, [body(1, "Test Carried", text)]);
    stop(&mut l).await;
    assert_eq!(l.webhook_stats().webhook_sent, 1);
}

async fn every_kind_of_message_sends_the_body_9x_sends(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, ALL, &[("LISTEN_NEW_MESSAGES_MEDIA", "false")]);
    let mut l = live(&db, &cfg).await;
    let media = |id, media: e::MessageMedia| {
        let mut m = hello(id, USER);
        m.message.clear();
        m.media = Some(media);
        new(m)
    };
    let point = t::GeoPoint {
        long: 2.0,
        lat: 1.0,
        access_hash: 0,
        accuracy_radius: None,
    };
    let contact = t::MessageMediaContact {
        phone_number: "+10000000000".into(),
        first_name: "Test".into(),
        last_name: String::new(),
        vcard: String::new(),
        user_id: 0,
    };
    let mut own = hello(30, 100);
    own.out = true;
    let mut anonymous = hello(31, USER);
    anonymous.from_id = None;
    let mut post = msg(-1_000_000_000_008, 34, "hello");
    post.post = true;
    let updates = vec![
        media(20, t::MessageMediaGeo { geo: point.into() }.into()),
        media(22, doc(12345).media.unwrap()),
        media(24, contact.into()),
        new(own),
        new(anonymous),
        new(msg(7, 32, "hello")),
        t::UpdateNewChannelMessage {
            message: post.into(),
            pts: 2,
            pts_count: 1,
        }
        .into(),
    ];
    let people = vec![
        user(USER, "Test Carried"),
        user(100, "Owner"),
        user(7, "Peer Name"),
    ];
    l.apply(&mut Offline, &envelope(updates, people))
        .await
        .unwrap();
    let kind = |id, kind| body(id, "Test Carried", json!({"text":"","media_type":kind}));
    let channel = -1_000_000_000_008_i64;
    let expected = [
        kind(20, "geo"),
        kind(22, "document"),
        kind(24, "contact"),
        body(30, "Owner", json!({"sender_id":"100","is_outgoing":1})),
        body(31, "Test Group", json!({"sender_id":"-9"})),
        body(
            32,
            "Peer Name",
            json!({"chat_id":7,"chat_title":"Peer Name","sender_id":"7"}),
        ),
        body(
            34,
            "Test Channel",
            json!({"chat_id":channel,"chat_title":"Test Channel","sender_id":channel.to_string()}),
        ),
    ];
    let mut sent = events(&server, expected.len()).await;
    sent.sort_by_key(|e| e["message_id"].as_i64());
    assert_eq!(sent, expected);
}

async fn the_default_events_leave_new_messages_out(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, "", &[]);
    let mut l = live(&db, &cfg).await;
    l.apply(&mut Offline, &bare(1, USER)).await.unwrap();
    // Nothing waits either: the lookup's end sends nothing.
    let people = People::default();
    l.sender_lookup().unwrap().settle(&people).await;
    assert_eq!(stored(&db).await, 1);
    events(&server, 0).await;
}

async fn only_the_chosen_chats_send_events(db: Database) {
    let server = hook(204).await;
    let only = [("EVENT_WEBHOOK_CHAT_IDS", "7")];
    let cfg = settings(&server, "message_new", &only);
    let mut l = live(&db, &cfg).await;
    let updates = vec![new(hello(1, USER)), new(msg(7, 2, "hello"))];
    let people = vec![user(USER, "Test User"), user(7, "Peer")];
    l.apply(&mut Offline, &envelope(updates, people))
        .await
        .unwrap();
    assert_eq!(stored(&db).await, 2);
    assert_eq!(ids(&events(&server, 1).await), [("message_new", 2)]);
}

async fn a_failed_insert_sends_nothing(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, "message_new", &[]);
    let mut l = live(&db, &cfg).await;
    refuse(&db, "messages").await;
    assert!(l.apply(&mut Offline, &bare(1, USER)).await.is_err());
    stop(&mut l).await;
    events(&server, 0).await;
}

/// Makes every insert into the table fail.
async fn refuse(db: &Database, table: &str) {
    let sqlite = format!(
        "CREATE TRIGGER refuse BEFORE INSERT ON {table} BEGIN SELECT RAISE(ABORT,'refused'); END"
    );
    let postgres = format!(
        "CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN RAISE EXCEPTION 'refused'; END $$;
         CREATE TRIGGER refuse BEFORE INSERT ON {table} FOR EACH ROW EXECUTE FUNCTION refuse()"
    );
    match db {
        Database::Sqlite(p) => {
            let sql = sqlx::AssertSqlSafe(sqlite);
            sqlx::raw_sql(sql).execute(p).await.unwrap();
        }
        Database::Postgres(p) => {
            let sql = sqlx::AssertSqlSafe(postgres);
            sqlx::raw_sql(sql).execute(p).await.unwrap();
        }
    }
}

async fn a_message_the_archive_holds_sends_nothing(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, "message_new", &[]);
    // Another writer stores the message before the live listener meets it.
    let mut first = Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap();
    first.apply(&mut Offline, &bare(1, USER)).await.unwrap();
    let mut l = live(&db, &cfg).await;
    l.apply(&mut Offline, &bare(1, USER)).await.unwrap();
    let mut lookup = l.sender_lookup().unwrap();
    lookup.settle(&People::default()).await;
    stop(&mut l).await;
    assert_eq!(stored(&db).await, 1);
    events(&server, 0).await;
}

/// The backup stores the message after the listener found that it is new.
async fn a_message_a_backup_stores_meanwhile_sends_nothing(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, "message_new", &[]);
    let mut l = live(&db, &cfg).await;
    // The listener writes the chat just before the message.
    execute(
        &db,
        "CREATE TRIGGER backup AFTER INSERT ON chats BEGIN
         INSERT INTO messages(account_id,chat_id,id,date,text,created_at,is_outgoing,is_pinned,is_deleted)
         VALUES(NEW.account_id,NEW.id,2,'1970-01-01 00:00:40.000000','hello','1970-01-01 00:00:40.000000',0,0,0); END",
        "CREATE FUNCTION backup() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
         INSERT INTO messages(account_id,chat_id,id,date,text,created_at,is_outgoing,is_pinned,is_deleted)
         VALUES(NEW.account_id,NEW.id,2,'1970-01-01 00:00:40','hello','1970-01-01 00:00:40',0,0,0);
         RETURN NEW; END $$;
         CREATE TRIGGER backup AFTER INSERT ON chats FOR EACH ROW EXECUTE FUNCTION backup()",
    )
    .await;
    let update = envelope(vec![new(msg(7, 2, "hello"))], vec![user(7, "Peer")]);
    l.apply(&mut Offline, &update).await.unwrap();
    stop(&mut l).await;
    assert_eq!(stored(&db).await, 1);
    assert_eq!(l.stats().new_messages_saved, 0);
    events(&server, 0).await;
}

async fn each_album_item_sends_its_own_event(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, "message_new", &[]);
    let mut l = live(&db, &cfg).await;
    let item = |id| {
        let mut m = hello(id, USER);
        m.grouped_id = Some(9);
        new(m)
    };
    let album = envelope(vec![item(42), item(43)], vec![user(USER, "Test User")]);
    l.apply(&mut Offline, &album).await.unwrap();
    let sent = events(&server, 2).await;
    assert_eq!(ids(&sent), [("message_new", 42), ("message_new", 43)]);
}

async fn an_old_message_stored_from_an_edit_sends_nothing(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, ALL, &[]);
    let mut l = live(&db, &cfg).await;
    // A new message of its own beside it changes nothing.
    let updates = vec![edit(hello(7, USER), 50), new(hello(8, USER))];
    let update = envelope(updates, vec![user(USER, "Test User")]);
    l.apply(&mut Offline, &update).await.unwrap();
    assert_eq!(l.stats().edits_stored_as_new, 1);
    assert_eq!(ids(&events(&server, 1).await), [("message_new", 8)]);
}

/// After a gap, Telegram sends the edits apart from the new messages, and the
/// transport puts the edits first in the same envelope.
async fn an_edit_before_its_own_new_message_sends_one_event(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, ALL, &[]);
    let mut l = live(&db, &cfg).await;
    let edited = || {
        let mut m = hello(6, USER);
        m.message = "edited".into();
        m
    };
    let mut current = edited();
    current.edit_date = Some(50);
    let update = envelope(vec![edit(edited(), 50), new(current)], vec![]);
    l.apply(&mut Offline, &update).await.unwrap();
    let mut lookup = l.sender_lookup().unwrap();
    lookup.settle(&People::default()).await;
    let expected = body(6, "Test User0", json!({"text":"edited"}));
    assert_eq!(events(&server, 1).await, [expected]);
}

async fn a_service_message_sends_nothing(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, ALL, &[("INCLUDE_CHAT_IDS", "-9")]);
    let mut l = live(&db, &cfg).await;
    let update = envelope(vec![joined(3, USER)], vec![]);
    l.apply(&mut Offline, &update).await.unwrap();
    let mut lookup = l.sender_lookup().unwrap();
    lookup.settle(&People::default()).await;
    stop(&mut l).await;
    assert_eq!(stored(&db).await, 1);
    events(&server, 0).await;
}

async fn a_refused_event_changes_nothing_for_the_message(db: Database) {
    let server = hook(400).await;
    let cfg = settings(&server, "message_new", &[]);
    let mut l = live(&db, &cfg).await;
    l.apply(&mut Offline, &bare(1, USER)).await.unwrap();
    stop(&mut l).await;
    assert_eq!((stored(&db).await, l.stats().new_messages_saved), (1, 1));
    assert_eq!(l.stats().errors, 0);
    assert_eq!(l.webhook_stats().webhook_failed, 1);
}

async fn edits_and_deletions_say_whose_message_it_was(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, "", &[]);
    let mut l = live(&db, &cfg).await;
    let mut own = hello(30, 100);
    own.out = true;
    let update = envelope(
        vec![new(own), new(hello(31, 100))],
        vec![user(100, "Owner")],
    );
    l.apply(&mut Offline, &update).await.unwrap();
    // The flag of the stored row counts, not that of the update.
    let changed = |id, out| {
        let mut m = hello(id, 100);
        (m.message, m.out) = ("changed".into(), out);
        edit(m, 70)
    };
    let update = envelope(vec![changed(30, false), changed(31, true)], vec![]);
    l.apply(&mut Offline, &update).await.unwrap();
    l.apply(&mut Offline, &batch(vec![delete(&[30, 31])]))
        .await
        .unwrap();
    let mut flags: Vec<_> = events(&server, 4)
        .await
        .iter()
        .map(|e| {
            let event = e["event"].as_str().unwrap().to_owned();
            (event, e["message_id"].as_i64(), e["is_outgoing"].as_i64())
        })
        .collect();
    flags.sort();
    let flag = |event: &str, id, own| (event.to_owned(), Some(id), Some(own));
    assert_eq!(
        flags,
        [
            flag("message_deleted", 30, 1),
            flag("message_deleted", 31, 0),
            flag("message_edited", 30, 1),
            flag("message_edited", 31, 0),
        ]
    );
}

async fn a_replay_after_a_failed_media_write_sends_no_second_event(db: Database) {
    let server = hook(204).await;
    let dir = tempfile::tempdir().unwrap();
    let path = [("BACKUP_PATH", dir.path().to_str().unwrap())];
    let cfg = settings(&server, "message_new", &path);
    let mut l = live(&db, &cfg).await;
    let mut lookup = l.sender_lookup().unwrap();
    // The first message names its sender. The event of the second one waits.
    for (id, people) in [(2, vec![user(USER, "Test Carried")]), (3, vec![])] {
        let mut file = hello(id, USER + i64::from(id) - 2);
        file.media = doc(12345).media;
        let update = envelope(vec![new(file)], people);
        refuse(&db, "media").await;
        assert!(l.apply(&mut Offline, &update).await.is_err());
        // The event does not wait for the media.
        assert_eq!(ids(&events(&server, 1).await), [("message_new", 2)]);
        execute(
            &db,
            "DROP TRIGGER refuse",
            "DROP TRIGGER refuse ON media; DROP FUNCTION refuse()",
        )
        .await;
        l.apply(&mut Offline, &update).await.unwrap();
        lookup.settle(&People::default()).await;
    }
    let sent = events(&server, 2).await;
    assert_eq!(ids(&sent), [("message_new", 2), ("message_new", 3)]);
    assert_eq!(sent[1]["sender_name"], "Test User1");
}

async fn a_late_name_is_in_the_one_event(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, ALL, &[]);
    let mut l = live(&db, &cfg).await;
    l.apply(&mut Offline, &bare(2, USER)).await.unwrap();
    // Stored, but its event waits.
    assert_eq!(stored(&db).await, 1);
    events(&server, 0).await;
    let mut lookup = l.sender_lookup().unwrap();
    lookup.settle(&People::default()).await;
    let expected = body(2, "Test User0", json!({}));
    assert_eq!(events(&server, 1).await, [expected]);
    stop(&mut l).await;
    events(&server, 1).await;
}

async fn a_lookup_without_a_name_still_sends_the_event(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, ALL, &[]);
    let mut l = live(&db, &cfg).await;
    l.apply(&mut Offline, &bare(3, USER)).await.unwrap();
    let people = People {
        unknown: [USER].into(),
        ..People::default()
    };
    l.sender_lookup().unwrap().settle(&people).await;
    let expected = body(3, "", json!({}));
    assert_eq!(events(&server, 1).await, [expected]);
}

async fn a_name_stored_during_the_lookup_is_in_the_event(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, ALL, &[]);
    let mut l = live(&db, &cfg).await;
    let lookup = l.sender_lookup().unwrap();
    let people = People {
        hang: [USER].into(),
        ..People::default()
    };
    beside(lookup, &people, async {
        l.apply(&mut Offline, &bare(3, USER)).await.unwrap();
        people.asked_for(1).await;
        const NAME: &str = "UPDATE messages SET sender_name='Stored Name'";
        execute(&db, NAME, NAME).await;
        people.end.notify_one();
        let expected = body(3, "Stored Name", json!({}));
        assert_eq!(events(&server, 1).await, [expected]);
    })
    .await;
}

fn changed(id: i32, sender: i64) -> UpdateAndPeers {
    let mut m = hello(id, sender);
    m.message = "changed".into();
    envelope(vec![edit(m, 50)], vec![])
}

/// Three messages of one unnamed sender: an edit, a deletion, then both.
/// A message of a named sender arrives in between.
async fn edits_and_deletions_during_the_lookup(l: &mut Listener<'_>) {
    let updates = [4, 5, 6].map(|id| new(hello(id, USER))).into();
    l.apply(&mut Offline, &envelope(updates, vec![]))
        .await
        .unwrap();
    l.apply(&mut Offline, &changed(4, USER)).await.unwrap();
    l.apply(&mut Offline, &batch(vec![delete(&[5])]))
        .await
        .unwrap();
    l.apply(&mut Offline, &changed(6, USER)).await.unwrap();
    let named = envelope(
        vec![new(hello(7, USER + 1))],
        vec![user(USER + 1, "Test Named")],
    );
    l.apply(&mut Offline, &named).await.unwrap();
    l.apply(&mut Offline, &batch(vec![delete(&[6])]))
        .await
        .unwrap();
}

/// Each message's own events in order, all with this name and the right text.
fn assert_waited(sent: &[Value], name: &str) {
    let of = |id: i64| -> Vec<_> {
        let mine = sent.iter().filter(|e| e["message_id"] == id);
        mine.map(|e| {
            if id != 7 {
                assert_eq!(e["sender_name"], name, "{e}");
            }
            (e["event"].as_str().unwrap(), e["text"].as_str().unwrap())
        })
        .collect()
    };
    let (new, edited) = (("message_new", "hello"), ("message_edited", "changed"));
    assert_eq!(of(4), [new, edited]);
    assert_eq!(of(5), [new, ("message_deleted", "hello")]);
    assert_eq!(of(6), [new, edited, ("message_deleted", "changed")]);
    assert_eq!(of(7), [new]);
}

async fn an_edit_and_a_deletion_wait_behind_their_new_message(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, ALL, &[]);
    let mut l = live(&db, &cfg).await;
    edits_and_deletions_during_the_lookup(&mut l).await;
    // Only the other message's event is out. The archive waited for nothing.
    assert_eq!(ids(&events(&server, 1).await), [("message_new", 7)]);
    assert_eq!(
        (l.stats().edits_applied, l.stats().deletions_applied),
        (2, 2)
    );
    let mut lookup = l.sender_lookup().unwrap();
    lookup.settle(&People::default()).await;
    let sent = events(&server, 8).await;
    assert_waited(&sent, "Test User0");
    let first = sent.iter().find(|e| e["message_id"] == 4).unwrap();
    assert_eq!(first, &body(4, "Test User0", json!({})));
    // Nothing is left to send.
    stop(&mut l).await;
    events(&server, 8).await;
    // An edit after the wait goes out at once.
    let mut again = hello(4, USER);
    again.message = "again".into();
    let again = envelope(vec![edit(again, 60)], vec![]);
    let mut l = live(&db, &cfg).await;
    l.apply(&mut Offline, &again).await.unwrap();
    assert_eq!(events(&server, 9).await[8]["text"], "again");
}

async fn a_failed_lookup_releases_every_waiting_event_in_order(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, ALL, &[]);
    let mut l = live(&db, &cfg).await;
    edits_and_deletions_during_the_lookup(&mut l).await;
    let people = People {
        unknown: [USER].into(),
        ..People::default()
    };
    l.sender_lookup().unwrap().settle(&people).await;
    assert_waited(&events(&server, 8).await, "");
    stop(&mut l).await;
    events(&server, 8).await;
}

async fn a_lookup_that_ends_at_its_limit_releases_them_too(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, ALL, &[]);
    let mut l = live(&db, &cfg).await;
    let lookup = l.sender_lookup().unwrap();
    let people = People {
        hang: [USER].into(),
        ..People::default()
    };
    beside(lookup, &people, async {
        edits_and_deletions_during_the_lookup(&mut l).await;
        people.asked_for(1).await;
        assert_eq!(ids(&events(&server, 1).await), [("message_new", 7)]);
        // Each message has its own request, and each ends at the limit.
        people.end.notify_waiters();
        assert_waited(&events(&server, 8).await, "");
    })
    .await;
    stop(&mut l).await;
    events(&server, 8).await;
}

async fn a_waiting_edit_follows_even_the_retry_of_its_new_message(db: Database) {
    let server = MockServer::start().await;
    // The first request fails, so the sender tries that event again.
    Mock::given(path("/events"))
        .respond_with(ResponseTemplate::new(500))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(path("/events"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    let cfg = settings(&server, ALL, &[]);
    let mut l = live(&db, &cfg).await;
    l.apply(&mut Offline, &bare(4, USER)).await.unwrap();
    l.apply(&mut Offline, &changed(4, USER)).await.unwrap();
    let mut lookup = l.sender_lookup().unwrap();
    lookup.settle(&People::default()).await;
    let sent = events(&server, 3).await;
    let kinds: Vec<_> = sent.iter().map(|e| e["event"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["message_new", "message_new", "message_edited"]);
}

async fn message_new_alone_keeps_waiting_through_an_edit(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, "message_new", &[]);
    let mut l = live(&db, &cfg).await;
    edits_and_deletions_during_the_lookup(&mut l).await;
    assert_eq!(ids(&events(&server, 1).await), [("message_new", 7)]);
    let mut lookup = l.sender_lookup().unwrap();
    lookup.settle(&People::default()).await;
    let mut sent = events(&server, 4).await;
    sent.sort_by_key(|e| e["message_id"].as_i64());
    assert_eq!(
        sent[..3],
        [4, 5, 6].map(|id| body(id, "Test User0", json!({})))
    );
}

/// 9.x has no limit of its own for these lookups.
async fn an_edit_behind_one_hundred_waiting_events_keeps_order_and_name(db: Database) {
    #[cfg(unix)]
    let _turn = MANY_SOCKETS.lock().await;
    let server = hook(204).await;
    let cfg = settings(&server, ALL, &[]);
    let mut l = live(&db, &cfg).await;
    let updates = (1..=101).map(|id| new(hello(id, USER))).collect();
    l.apply(&mut Offline, &envelope(updates, vec![]))
        .await
        .unwrap();
    l.apply(&mut Offline, &changed(101, USER)).await.unwrap();
    events(&server, 0).await;
    // One answer releases all of them at once. None is dropped.
    let mut lookup = l.sender_lookup().unwrap();
    lookup.settle(&People::default()).await;
    let sent = events(&server, 102).await;
    assert!(sent.iter().all(|e| e["sender_name"] == "Test User0"));
    let mine = sent.iter().filter(|e| e["message_id"] == 101);
    let kinds: Vec<_> = mine.map(|e| e["event"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["message_new", "message_edited"]);
    assert_eq!(l.webhook_stats().webhook_dropped, 0);
}

async fn a_lookup_that_hangs_delays_only_its_own_event(db: Database) {
    let server = hook(204).await;
    let cfg = settings(&server, "message_new", &[]);
    let mut l = live(&db, &cfg).await;
    let lookup = l.sender_lookup().unwrap();
    let people = People {
        hang: [USER + 3].into(),
        ..People::default()
    };
    beside(lookup, &people, async {
        l.apply(&mut Offline, &bare(9, USER + 3)).await.unwrap();
        // The request for the first sender is out and gets no answer.
        people.asked_for(1).await;
        l.apply(&mut Offline, &bare(10, USER + 4)).await.unwrap();
        let sender = json!({"sender_id":(USER + 4).to_string()});
        let expected = body(10, "Test User4", sender);
        assert_eq!(events(&server, 1).await, [expected]);
        // As in 9.x, each message asks for itself.
        l.apply(&mut Offline, &bare(11, USER + 3)).await.unwrap();
        people.asked_for(3).await;
    })
    .await;
    // The listener stops. The waiting events go out without the name.
    stop(&mut l).await;
    let sent = events(&server, 3).await;
    let all = [9, 10, 11].map(|id| ("message_new", id));
    assert_eq!(ids(&sent), all);
    let nameless = sent.iter().filter(|e| e["sender_name"] == "").count();
    assert_eq!(nameless, 2);
}

/// A download that lasts until the test ends it.
struct Slow<'a>(&'a tokio::sync::Notify);
impl Client for Slow<'_> {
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
        self.0.notified().await;
        Ok(vec![1, 2, 3])
    }
}

async fn a_long_download_delays_no_event(db: Database) {
    let server = hook(204).await;
    let dir = tempfile::tempdir().unwrap();
    let path = [("BACKUP_PATH", dir.path().to_str().unwrap())];
    let cfg = settings(&server, "message_new", &path);
    let mut l = live(&db, &cfg).await;
    let mut viewer = l.subscribe();
    let lookup = l.sender_lookup().unwrap();
    let mut file = hello(12, USER);
    file.media = doc(12345).media;
    let update = envelope(vec![new(file)], vec![]);
    let end = tokio::sync::Notify::new();
    let expected = body(12, "Test User0", json!({"media_type":"document"}));
    let people = Once::default();
    beside(lookup, &people, async {
        let mut slow = Slow(&end);
        let (applied, ()) = tokio::join!(l.apply(&mut slow, &update), async {
            assert_eq!(events(&server, 1).await, [expected]);
            end.notify_one();
        });
        applied.unwrap();
        // The viewer still gets the message first and then the name.
        let shown = viewer.recv().await.unwrap();
        assert_eq!(shown["data"]["name_pending"], true);
        let named = viewer.recv().await.unwrap();
        assert_eq!(named["data"]["sender_name"], "Test User0");
    })
    .await;
    // The second lookup found nothing. The first had stored the name.
    assert_eq!(people.0.asked.lock().unwrap().len(), 2);
    events(&server, 1).await;
}

async fn event_101_waits_and_arrives_with_its_name(db: Database) {
    #[cfg(unix)]
    let _turn = MANY_SOCKETS.lock().await;
    let server = hook(204).await;
    let cfg = settings(&server, "message_new", &[]);
    let mut l = live(&db, &cfg).await;
    let mut lookup = l.sender_lookup().unwrap();
    for i in 0..101 {
        let update = bare(1 + i, USER + i64::from(i));
        l.apply(&mut Offline, &update).await.unwrap();
    }
    events(&server, 0).await;
    lookup.settle(&People::default()).await;
    let sent = events(&server, 101).await;
    let last = sent.iter().find(|e| e["message_id"] == 101).unwrap();
    let sender = json!({"sender_id":(USER + 100).to_string()});
    assert_eq!(last, &body(101, "Test User100", sender));
    assert_eq!(l.webhook_stats().webhook_dropped, 0);
}

async fn a_stop_sends_every_waiting_event(db: Database) {
    #[cfg(unix)]
    let _turn = MANY_SOCKETS.lock().await;
    let server = hook(204).await;
    let cfg = settings(&server, "message_new", &[]);
    let mut l = live(&db, &cfg).await;
    let updates = (1..=101).map(|id| new(hello(id, USER))).collect();
    l.apply(&mut Offline, &envelope(updates, vec![]))
        .await
        .unwrap();
    stop(&mut l).await;
    let sent = events(&server, 101).await;
    let unique: HashSet<_> = ids(&sent).into_iter().collect();
    assert_eq!(unique.len(), 101);
    let stats = l.webhook_stats();
    assert_eq!((stats.webhook_sent, stats.webhook_dropped), (101, 0));
}

/// The event of a cut text waits for the rest of it and for the name, in either
/// order. It goes out once, also when the request for the text fails, and an
/// edit and a deletion of that message stay behind it.
#[tokio::test]
async fn a_cut_text_goes_out_whole_and_once() {
    for (name_first, broken) in [(true, false), (false, false), (false, true)] {
        let server = hook(204).await;
        let soft = [("LISTEN_DELETIONS", "true"), ("DELETION_MODE", "soft")];
        let cfg = settings(&server, ALL, &soft);
        let db = sqlite().await;
        let mut l = live(&db, &cfg).await;
        let (lookup, downloads) = (l.sender_lookup().unwrap(), l.file_downloads().unwrap());
        let people = People {
            hang: if name_first { [].into() } else { [USER].into() },
            ..People::default()
        };
        let peer = hello(2, USER);
        let place = |mut m: t::Message| {
            (m.peer_id, m.from_id) = (peer.peer_id.clone(), peer.from_id.clone());
            m
        };
        let mut files = Files::new(0);
        files.texts = vec![place(rich(2, "The north lot", false, None))];
        if broken {
            files.fails = Some(|| ta_telegram::Error::Disconnected);
        }
        let feed = [
            vec![new(place(rich(2, "The north", true, None)))],
            vec![edit(hello(2, USER), 60)],
            vec![delete(&[2])],
            vec![new(hello(3, USER + 1))],
        ];
        let (mut feed, mut client) = (Open::new(feed), Offline);
        let checks = async {
            people.asked_for(1).await;
            files.starts(1).await;
            // Only the message without a cut text or a missing name is told.
            let first = events(&server, 1).await;
            assert_eq!(ids(&first), [("message_new", 3)]);
            if name_first {
                files.permits.add_permits(1);
            } else {
                files.permits.add_permits(1);
                events(&server, 1).await;
                people.end.notify_one();
            }
            events(&server, 4).await
        };
        let sent = tokio::select! {
            r = l.drive(&mut feed, &mut client, pending()) => panic!("the listener ended: {r:?}"),
            () = downloads.run(&files) => unreachable!(),
            () = lookup.run(&people) => unreachable!(),
            sent = checks => sent,
        };
        let text = if broken { "The north" } else { "The north lot" };
        let name = if name_first { "Test User0" } else { "" };
        assert_eq!(sent[1]["event"], "message_new", "{name_first} {broken}");
        assert_eq!(
            (&sent[1]["text"], &sent[1]["sender_name"]),
            (&json!(text), &json!(name))
        );
        assert_eq!(sent[2]["event"], "message_edited");
        assert_eq!(
            (&sent[2]["new_text"], &sent[2]["sender_name"]),
            (&json!("hello"), &json!(name))
        );
        assert_eq!(sent[3]["event"], "message_deleted");
    }
}

/// The event of an edit whose text arrived cut waits for the whole text too.
#[tokio::test]
async fn a_cut_edit_goes_out_whole() {
    let server = hook(204).await;
    let cfg = settings(&server, ALL, &[]);
    let db = sqlite().await;
    let mut l = live(&db, &cfg).await;
    let downloads = l.file_downloads().unwrap();
    // The name is known, so only the text is missing.
    let named = envelope(vec![new(hello(2, USER))], vec![user(USER, "Test User")]);
    l.apply(&mut Offline, &named).await.unwrap();
    let place = |text, part| {
        let (mut m, peer) = (rich(2, text, part, Some(60)), hello(2, USER));
        (m.peer_id, m.from_id) = (peer.peer_id, peer.from_id);
        m
    };
    let mut files = Files::new(0);
    files.texts = vec![place("The north lot", false)];
    let cut = edit(place("The north", true), 60);
    let feed = [vec![cut]];
    let (mut feed, mut client) = (Open::new(feed), Offline);
    let checks = async {
        files.starts(1).await;
        // The text is asked for, and the edit is not told yet.
        assert_eq!(ids(&events(&server, 1).await), [("message_new", 2)]);
        files.permits.add_permits(1);
        events(&server, 2).await
    };
    let sent = tokio::select! {
        r = l.drive(&mut feed, &mut client, pending()) => panic!("the listener ended: {r:?}"),
        () = downloads.run(&files) => unreachable!(),
        sent = checks => sent,
    };
    assert_eq!(sent[1]["event"], "message_edited");
    assert_eq!(sent[1]["new_text"], "The north lot");
}

/// The requests for long texts, in the order they come. Each ends when the test
/// says so.
struct Turns {
    replies: [t::Message; 2],
    ends: [tokio::sync::Notify; 2],
    asked: std::sync::atomic::AtomicUsize,
}

impl ta_listener::Files for Turns {
    async fn file(
        &self,
        _: (i64, i64),
        _: &ta_telegram::Download,
        _: Option<&Document>,
        _: &std::path::Path,
    ) -> std::result::Result<(), ta_listener::DownloadFailure> {
        unreachable!()
    }
    async fn still(
        &self,
        _: (i64, i64),
        _: &ta_telegram::Download,
        _: Option<&Document>,
    ) -> Option<Vec<u8>> {
        None
    }
    async fn whole(&self, _: (i64, i64)) -> ta_telegram::Result<Option<t::Message>> {
        let turn = self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.ends[turn].notified().await;
        Ok(Some(self.replies[turn].clone()))
    }
}

/// Telegram dates an edit to the second, so a second edit can carry the same
/// time. The answer for the first one belongs to its own event only, whichever
/// answer comes first, and also when the second edit came whole. Both edits can
/// even start with the same words, so that they look the same when they are cut.
#[tokio::test]
async fn a_late_text_never_replaces_another_edit_of_the_same_second() {
    let (south, gate) = ("The south lot", "The north gate");
    let cases = [
        ("The south", south, vec![0, 1], false),
        ("The south", south, vec![1, 0], false),
        (south, south, vec![0], false),
        ("The north", gate, vec![0, 1], false),
        ("The north", gate, vec![1, 0], false),
        // The first answer waits in the channel when the second edit comes.
        ("The north", gate, vec![0, 1], true),
        (gate, gate, vec![0], false),
        // The second edit is whole and is just the text that came cut.
        ("The north", "The north", vec![0], false),
    ];
    for (second, whole, order, together) in cases {
        let case = format!("{second} {order:?} {together}");
        let part = second != whole;
        let server = hook(204).await;
        let cfg = settings(&server, ALL, &[]);
        let db = sqlite().await;
        let Database::Sqlite(pool) = db.clone() else {
            unreachable!()
        };
        let mut l = live(&db, &cfg).await;
        let downloads = l.file_downloads().unwrap();
        let named = envelope(vec![new(hello(2, USER))], vec![user(USER, "Test User")]);
        l.apply(&mut Offline, &named).await.unwrap();
        let place = |text, part| {
            let (mut m, peer) = (rich(2, text, part, Some(60)), hello(2, USER));
            (m.peer_id, m.from_id) = (peer.peer_id, peer.from_id);
            m
        };
        let files = Turns {
            replies: [place("The north lot", false), place(whole, false)],
            ends: Default::default(),
            asked: Default::default(),
        };
        let first = edit(place("The north", true), 60);
        let next = edit(place(second, part), 60);
        // These have no name, so their own events wait.
        let mut between: Vec<_> = (10..60).map(|id| new(hello(id, USER))).collect();
        let mut feed = Open::new(if together {
            files.ends[0].notify_one();
            between.insert(0, first);
            between.push(next);
            vec![between, vec![new(hello(3, USER))]]
        } else {
            // A whole edit comes once more, as after a restart.
            let again = (!part).then(|| next.clone());
            let next = std::iter::once(next).chain(again).collect();
            vec![vec![first], next, vec![new(hello(3, USER))]]
        });
        let mut viewer = l.subscribe();
        let checks = async {
            // The updates are all stored before the other answers come.
            let last = "SELECT count(*) FROM messages WHERE id=3";
            let limit = Instant::now() + Duration::from_secs(60);
            while scalar(&pool, last).await < 1 {
                assert!(Instant::now() < limit, "{case}: the updates are not stored");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            for &turn in &order {
                files.ends[turn].notify_one();
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            let row = "SELECT text FROM messages WHERE id=2";
            let text: String = sqlx::query_scalar(row).fetch_one(&pool).await.unwrap();
            assert_eq!(text, whole, "{case}");
            events(&server, if second == "The north" { 2 } else { 3 }).await
        };
        let mut client = Offline;
        let sent = tokio::select! {
            r = l.drive(&mut feed, &mut client, pending()) => panic!("the listener ended: {r:?}"),
            () = downloads.run(&files) => unreachable!(),
            sent = checks => sent,
        };
        let edits = sent.iter().filter(|e| e["event"] == "message_edited");
        let edits: Vec<_> = edits
            .map(|e| [&e["old_text"], &e["new_text"]].map(|t| t.as_str().unwrap()))
            .collect();
        // The second event has the text that was stored before it, here a cut one.
        // A second edit that looks like the first has no event of its own.
        let edited = [["hello", "The north lot"], ["The north", whole]];
        let edited = &edited[..if second == "The north" { 1 } else { 2 }];
        assert_eq!(edits, edited, "{case}");
        let mut shown = vec![];
        while let Ok(frame) = viewer.try_recv() {
            if frame["type"] == "edit" {
                shown.push(frame["data"]["new_text"].clone());
            }
        }
        assert_eq!(shown.first(), Some(&json!("The north")), "{case}");
        assert_eq!(shown.last(), Some(&json!(whole)), "{case}");
        let cuts = "SELECT count(*) FROM metadata WHERE key LIKE 'listener_rich:%'";
        assert_eq!(scalar(&pool, cuts).await, 0);
        let versions = "SELECT count(*) FROM message_versions WHERE message_id=2";
        assert_eq!(scalar(&pool, versions).await, edited.len() as i64, "{case}");
    }
}

/// The archive fails after the event of a cut text waits for the rest. The new
/// try asks for the same text, so its answer releases that event.
#[tokio::test]
async fn a_new_try_of_a_cut_text_releases_the_event_that_waits() {
    let server = hook(204).await;
    let cfg = settings(&server, ALL, &[]);
    let db = sqlite().await;
    let mut l = live(&db, &cfg).await;
    let downloads = l.file_downloads().unwrap();
    let peer = hello(2, USER);
    let place = |text, part| {
        let mut m = preview(2, None, None, "https://example.org/");
        (m.message, m.rich_message) = (String::new(), rich(2, text, part, None).rich_message);
        (m.peer_id, m.from_id) = (peer.peer_id.clone(), peer.from_id.clone());
        m
    };
    let update = envelope(
        vec![new(place("The north", true))],
        vec![user(USER, "Test User")],
    );
    // The state of the link preview cannot be read.
    const REFUSE: &str = "CREATE TRIGGER refuse AFTER INSERT ON messages BEGIN
        INSERT INTO message_snapshots(account_id,chat_id,message_id,kind,payload,observed_at,source)
        VALUES(NEW.account_id,NEW.chat_id,NEW.id,'preview',x'ff','2026-01-01 00:00:00','test'); END";
    execute(&db, REFUSE, "").await;
    assert!(l.apply(&mut Offline, &update).await.is_err());
    execute(
        &db,
        "DROP TRIGGER refuse; DELETE FROM message_snapshots",
        "",
    )
    .await;
    l.apply(&mut Offline, &update).await.unwrap();
    let mut files = Files::new(9);
    files.texts = vec![place("The north lot", false)];
    let (mut feed, mut client) = (Open::new([]), Offline);
    let sent = tokio::select! {
        r = l.drive(&mut feed, &mut client, pending()) => panic!("the listener ended: {r:?}"),
        () = downloads.run(&files) => unreachable!(),
        sent = events(&server, 1) => sent,
    };
    assert_eq!(sent[0]["text"], "The north lot");
}

/// Two requests for one person: each ends when the test says so, one
/// without a name and the other with one.
struct Pair {
    people: People,
    ends: [tokio::sync::Notify; 2],
    fails: usize,
    reply: fn() -> ta_telegram::Result<Option<t::User>>,
}

impl Senders for Pair {
    async fn sender(&self, _: i64, _: i32, id: i64) -> ta_telegram::Result<Option<t::User>> {
        let turn = {
            let mut asked = self.people.asked.lock().unwrap();
            asked.push(id);
            asked.len() - 1
        };
        self.ends[turn].notified().await;
        if turn == self.fails {
            return (self.reply)();
        }
        Ok(Some(user(id, "Test User")))
    }
}

/// Each message asks for itself, as in 9.x. A request without a name lets only
/// its own message go, so the other one still gets the name.
#[tokio::test]
async fn a_failed_request_costs_only_its_own_message_the_name() {
    type Reply = fn() -> ta_telegram::Result<Option<t::User>>;
    let failed: Reply = || Err(ta_telegram::Error::Disconnected);
    for (fails, reply) in [(0, failed), (1, failed), (0, || Ok(None))] {
        let server = hook(204).await;
        let cfg = settings(&server, "message_new", &[]);
        let db = sqlite().await;
        let mut l = live(&db, &cfg).await;
        let mut viewer = l.subscribe();
        let lookup = l.sender_lookup().unwrap();
        let pair = Pair {
            people: People::default(),
            ends: Default::default(),
            fails,
            reply,
        };
        beside(lookup, &pair, async {
            l.apply(&mut Offline, &bare(1, USER)).await.unwrap();
            pair.people.asked_for(1).await;
            l.apply(&mut Offline, &bare(2, USER)).await.unwrap();
            pair.people.asked_for(2).await;
            pair.ends[fails].notify_one();
            let id = |turn: usize| turn as i64 + 1;
            let sent = events(&server, 1).await;
            assert_eq!(
                (&sent[0]["message_id"], &sent[0]["sender_name"]),
                (&json!(id(fails)), &json!(""))
            );
            pair.ends[1 - fails].notify_one();
            let sent = events(&server, 2).await;
            let named = (&sent[1]["message_id"], &sent[1]["sender_name"]);
            assert_eq!(named, (&json!(id(1 - fails)), &json!("Test User")));
            // The viewer waits for the same request: one end for each message.
            let mut told = vec![];
            while let Ok(event) = viewer.try_recv() {
                if event["type"] == "edit" {
                    let data = &event["data"];
                    told.push((data["message_id"].clone(), data["sender_name"].clone()));
                }
            }
            let ends = [
                (json!(id(fails)), Value::Null),
                (json!(id(1 - fails)), json!("Test User")),
            ];
            assert_eq!(told, ends, "{fails}");
        })
        .await;
    }
}

/// A channel has one title, so its messages share a request also while their
/// webhooks wait.
#[tokio::test]
async fn messages_of_a_refused_channel_share_one_request() {
    let server = hook(204).await;
    let cfg = settings(&server, "message_new", &[]);
    let db = sqlite().await;
    let mut l = live(&db, &cfg).await;
    let lookup = l.sender_lookup().unwrap();
    let people = People::default();
    let sent_as = |id| {
        let mut m = hello(id, USER);
        m.from_id = Some(t::PeerChannel { channel_id: 14 }.into());
        envelope(vec![new(m)], vec![])
    };
    beside(lookup, &people, async {
        l.apply(&mut Offline, &sent_as(1)).await.unwrap();
        people.asked_for(1).await;
        l.apply(&mut Offline, &sent_as(2)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        people.end.notify_waiters();
        let sent = events(&server, 2).await;
        assert!(sent.iter().all(|e| e["sender_name"] == ""));
        l.apply(&mut Offline, &sent_as(3)).await.unwrap();
        events(&server, 3).await;
    })
    .await;
    assert_eq!(*people.asked.lock().unwrap(), [-1_000_000_000_014]);
}
