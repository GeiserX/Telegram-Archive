// SPDX-License-Identifier: GPL-3.0-or-later
//! Sender names for updates that carry only the sender's id (#1026).
use super::*;
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use ta_listener::Senders;
use ta_telegram::{Error, tl::Deserializable, tl::Serializable};

const GROUP: i64 = -9;
const USER: i64 = 123_456_789;

pub(super) fn user(id: i64, first: &str) -> t::User {
    // Flags (first_name only), flags2, id and the name.
    let mut bytes = 2i32.to_bytes();
    bytes.extend(0i32.to_bytes());
    bytes.extend(id.to_bytes());
    bytes.extend(first.to_owned().to_bytes());
    t::User::from_bytes(&bytes).unwrap()
}

pub(super) fn from(id: i32, sender: i64) -> t::Message {
    let mut m = msg(GROUP, id, "synthetic probe word");
    m.from_id = Some(t::PeerUser { user_id: sender }.into());
    m
}

pub(super) fn joined(id: i32, sender: i64) -> e::Update {
    let action = t::MessageActionChatJoinedByLink { inviter_id: sender };
    action_by(id, sender, action.into())
}

fn added(id: i32, sender: i64, users: &[i64]) -> e::Update {
    let users = users.to_vec();
    action_by(id, sender, t::MessageActionChatAddUser { users }.into())
}

fn removed(id: i32, sender: i64, user_id: i64) -> e::Update {
    action_by(
        id,
        sender,
        t::MessageActionChatDeleteUser { user_id }.into(),
    )
}

fn action_by(id: i32, sender: i64, action: e::MessageAction) -> e::Update {
    let service = t::MessageService {
        out: false,
        mentioned: false,
        media_unread: false,
        reactions_are_possible: false,
        silent: false,
        post: false,
        legacy: false,
        id,
        from_id: Some(t::PeerUser { user_id: sender }.into()),
        peer_id: PeerId::from_bot_api_dialog_id(GROUP).unwrap().into(),
        saved_peer_id: None,
        reply_to: None,
        date: 40,
        action,
        reactions: None,
        ttl_period: None,
    };
    t::UpdateNewMessage {
        message: service.into(),
        pts: 3,
        pts_count: 1,
    }
    .into()
}

type Reply = ta_telegram::Result<Option<t::User>>;

/// The receiving account's client. It answers by user id and records requests.
#[derive(Default)]
pub(super) struct Client {
    replies: Mutex<HashMap<i64, Reply>>,
    requests: Mutex<Vec<(i64, i32, i64)>>,
    // With a pool, every request checks that no transaction is open.
    idle: Option<SqlitePool>,
    held: AtomicBool,
    release: tokio::sync::Notify,
}

impl Client {
    fn new(replies: impl IntoIterator<Item = (i64, Reply)>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().collect()),
            ..Self::default()
        }
    }
    pub(super) fn knows(name: &str) -> Self {
        Self::new([(USER, Ok(Some(user(USER, name))))])
    }
    fn users(&self) -> Vec<i64> {
        self.requests.lock().unwrap().iter().map(|r| r.2).collect()
    }
}

impl Senders for Client {
    async fn title(&self, _: i64) -> ta_telegram::Result<Option<String>> {
        panic!("unexpected title request")
    }
    async fn sender(&self, chat: i64, message: i32, user: i64) -> Reply {
        self.requests.lock().unwrap().push((chat, message, user));
        if let Some(pool) = &self.idle {
            // The pool has one connection, so an open transaction would keep it.
            let write = pool.begin_with("BEGIN IMMEDIATE");
            let limit = std::time::Duration::from_secs(5);
            let open = tokio::time::timeout(limit, write).await;
            open.expect("a transaction is open").unwrap();
        }
        if self.held.load(Ordering::SeqCst) {
            self.release.notified().await;
        }
        let reply = self.replies.lock().unwrap().remove(&user);
        reply.expect("unexpected sender request")
    }
}

async fn names(pool: &SqlitePool) -> Vec<(i64, Option<String>)> {
    sqlx::query_as("SELECT id,sender_name FROM messages ORDER BY account_id,id")
        .fetch_all(pool)
        .await
        .unwrap()
}

fn named(id: i64, name: &str) -> (i64, Option<String>) {
    (id, Some(name.into()))
}

/// The lookup finds its row again by the time the listener gave it, to the
/// precision that the database keeps. PostgreSQL: see postgres.rs.
#[tokio::test]
async fn a_row_is_found_again_by_its_creation_time() {
    let _clock =
        ta_clock::fix(chrono::DateTime::from_timestamp(1_735_689_600, 123_456_789).unwrap());
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(&mut Offline, &bare(1)).await.unwrap();
    let client = Client::knows("Test User");
    l.sender_lookup().unwrap().settle(&client).await;
    assert_eq!(names(&p).await, [named(1, "Test User")]);
}

pub(super) fn bare(id: i32) -> UpdateAndPeers {
    batch(vec![new(from(id, USER))])
}

#[tokio::test]
async fn an_unknown_sender_is_asked_for_once_and_stored() {
    let cfg = config(&[("LISTEN_CHAT_ACTIONS", "true")]);
    let (mut l, p) = setup(&cfg).await;
    let mut client = Client::knows("Test User");
    client.idle = Some(p.clone());
    // A new message, an edit of a message the archive lacks, a service message.
    let updates = vec![new(from(1, USER)), edit(from(2, USER), 50), joined(3, USER)];
    l.apply(&mut Offline, &batch(updates)).await.unwrap();
    l.sender_lookup().unwrap().settle(&client).await;
    assert_eq!(
        names(&p).await,
        [
            named(1, "Test User"),
            named(2, "Test User"),
            named(3, "Test User")
        ]
    );
    assert_eq!(*client.requests.lock().unwrap(), [(GROUP, 1, USER)]);
    // As 9.x does, the reply also stores the user.
    let q = "SELECT count(*) FROM users WHERE id=123456789 AND first_name='Test User'";
    assert_eq!(scalar(&p, q).await, 1);
}

#[tokio::test]
async fn a_service_message_alone_stores_the_name_but_no_user() {
    let cfg = config(&[("LISTEN_CHAT_ACTIONS", "true"), ("INCLUDE_CHAT_IDS", "-9")]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(&mut Offline, &batch(vec![joined(3, USER)]))
        .await
        .unwrap();
    l.sender_lookup()
        .unwrap()
        .settle(&Client::knows("Test User"))
        .await;
    assert_eq!(names(&p).await, [named(3, "Test User")]);
    assert_eq!(scalar(&p, "SELECT count(*) FROM users").await, 0);
}

/// As in 9.15.1, the answer is not kept: the next message without a name asks
/// again, and so does the next one after a failure.
#[tokio::test]
async fn nothing_is_remembered_after_a_lookup() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let mut lookup = l.sender_lookup().unwrap();
    let mut carried = bare(1);
    carried.1.push(user(USER, "Update Name").into());
    l.apply(&mut Offline, &carried).await.unwrap();
    let client = Client::default();
    for (id, reply) in [
        (2, Err(Error::Disconnected)),
        (3, Ok(Some(user(USER, "First Reply")))),
        (4, Ok(None)),
        (5, Ok(Some(user(USER, "Second Reply")))),
    ] {
        client.replies.lock().unwrap().insert(USER, reply);
        l.apply(&mut Offline, &bare(id)).await.unwrap();
        lookup.settle(&client).await;
    }
    assert_eq!(client.users(), [USER; 4]);
    assert_eq!(
        names(&p).await,
        [
            named(1, "Update Name"),
            (2, None),
            named(3, "First Reply"),
            (4, None),
            named(5, "Second Reply")
        ]
    );
}

/// One person's failure does not stop the lookup of the next.
#[tokio::test]
async fn a_failed_lookup_keeps_the_row_and_the_others_go_on() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let client = Client::new([
        (USER, Err(Error::Disconnected)),
        (USER + 1, Ok(None)),
        (USER + 2, Ok(Some(user(USER + 2, "Third User")))),
    ]);
    let updates = (0..3)
        .map(|i| new(from(1 + i, USER + i64::from(i))))
        .collect();
    l.apply(&mut Offline, &batch(updates)).await.unwrap();
    l.sender_lookup().unwrap().settle(&client).await;
    assert_eq!(
        names(&p).await,
        [(1, None), (2, None), named(3, "Third User")]
    );
    assert_eq!(client.users(), [USER, USER + 1, USER + 2]);
}

/// The request waits, as in a flood wait. Every update is stored, framed and
/// acknowledged in order meanwhile, and the name follows.
#[tokio::test]
async fn a_waiting_request_holds_back_no_update() {
    let cfg = config(&[("LISTEN_DELETIONS", "true")]);
    let (mut l, p) = setup(&cfg).await;
    let mut rx = l.subscribe();
    let lookup = l.sender_lookup().unwrap();
    let client = Client::knows("Test User");
    client.held.store(true, Ordering::SeqCst);
    let mut other = batch(vec![new(from(3, USER + 1))]);
    other.1.push(user(USER + 1, "Other User").into());
    let mut feed = Feed {
        queue: [
            batch(vec![new(from(1, USER))]),
            batch(vec![
                edit(msg_text(1, "changed text"), 50),
                new(from(2, USER)),
            ]),
            other,
            batch(vec![delete(&[2])]),
        ]
        .into(),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    let mut worker = Box::pin(lookup.run(&client));
    let mut offline = Offline;
    tokio::select! {
        () = &mut worker => unreachable!(),
        // The feed ends with an error once it is empty.
        result = l.drive(&mut feed, &mut offline, pending()) => assert!(result.is_err()),
    }
    assert_eq!(feed.acks, 4);
    assert_eq!(
        names(&p).await,
        [(1, None), (2, None), named(3, "Other User")]
    );
    let frames: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
        .filter(|f| f["type"] == "new_message")
        .map(|f| f["data"]["message"]["id"].as_i64().unwrap())
        .collect();
    assert_eq!(frames, [1, 2, 3]);
    assert_eq!(client.users(), [USER]);
    // The edit changed the text and kept a version. The deletion kept the row.
    let before = stored(&p).await;
    assert_eq!(before[0].1.as_deref(), Some("changed text"));
    assert!(before[0].2.is_some());
    assert_eq!((before[0].4, before[1].3), (1, 1));
    client.release.notify_one();
    let done = async {
        while names(&p).await[0].1.is_none() {
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        () = &mut worker => unreachable!(),
        r = tokio::time::timeout(std::time::Duration::from_secs(30), done) => r.unwrap(),
    }
    // An unpolled lookup could hold the pool's only connection.
    drop(worker);
    assert_eq!(stored(&p).await, before);
    assert_eq!(
        names(&p).await,
        [named(1, "Test User"), (2, None), named(3, "Other User")]
    );
}

#[tokio::test]
async fn each_account_asks_its_own_client_in_both_orders() {
    let cfg = config(&[
        ("TG_ACCOUNT_1_API_ID", "1"),
        ("TG_ACCOUNT_1_API_HASH", "test-one"),
        ("TG_ACCOUNT_1_PHONE_NUMBER", "+10000000001"),
        ("TG_ACCOUNT_2_API_ID", "2"),
        ("TG_ACCOUNT_2_API_HASH", "test-two"),
        ("TG_ACCOUNT_2_PHONE_NUMBER", "+10000000002"),
    ]);
    for order in [[0, 1], [1, 0]] {
        let (first, pool) = setup(&cfg).await;
        let second = Listener::open(
            Database::Sqlite(pool.clone()),
            cfg.for_account(2).unwrap(),
            101,
        )
        .await
        .unwrap();
        let mut listeners = [first, second];
        let clients = [Client::knows("Name One"), Client::knows("Name Two")];
        for i in order {
            listeners[i]
                .apply(&mut Offline, &batch(vec![new(from(1, USER))]))
                .await
                .unwrap();
            listeners[i]
                .sender_lookup()
                .unwrap()
                .settle(&clients[i])
                .await;
        }
        assert_eq!(
            names(&pool).await,
            [named(1, "Name One"), named(1, "Name Two")]
        );
        for client in clients {
            assert_eq!(client.users(), [USER]);
        }
    }
}

fn two_accounts() -> Config {
    config(&[
        ("TG_ACCOUNT_1_API_ID", "1"),
        ("TG_ACCOUNT_1_API_HASH", "test-one"),
        ("TG_ACCOUNT_1_PHONE_NUMBER", "+10000000001"),
        ("TG_ACCOUNT_2_API_ID", "2"),
        ("TG_ACCOUNT_2_API_HASH", "test-two"),
        ("TG_ACCOUNT_2_PHONE_NUMBER", "+10000000002"),
        ACTIONS[0],
        ACTIONS[1],
    ])
}

/// Neither a flood wait nor a full queue of one account touches the other.
#[tokio::test]
async fn accounts_share_no_queue_and_no_flood_wait() {
    let cfg = two_accounts();
    let (mut first, pool) = setup(&cfg).await;
    let db = Database::Sqlite(pool.clone());
    let mut second = Listener::open(db, cfg.for_account(2).unwrap(), 101)
        .await
        .unwrap();
    let mut flooded = first.sender_lookup().unwrap();
    let mut free = second.sender_lookup().unwrap();
    first.apply(&mut Offline, &bare(1)).await.unwrap();
    let client = Flooding::new(3000);
    flooded.settle(&client).await;
    assert_eq!(client.asked(), 1);
    // The first account's queue fills up while it waits.
    let updates = (2..=QUEUE).map(|id| new(from(id, USER))).collect();
    first.apply(&mut Offline, &batch(updates)).await.unwrap();
    let mut rx = first.subscribe();
    first.apply(&mut Offline, &bare(QUEUE + 1)).await.unwrap();
    let next = i64::from(QUEUE) + 1;
    assert_eq!(events(&mut rx), [event("new_message", next, None, false)]);
    let mut rx = second.subscribe();
    second.apply(&mut Offline, &bare(1)).await.unwrap();
    assert_eq!(events(&mut rx), [event("new_message", 1, None, true)]);
    free.settle(&Client::knows("Test User")).await;
    let q = "SELECT count(*) FROM messages WHERE sender_name='Test User'";
    assert_eq!(scalar(&pool, q).await, 1);
    let q = "SELECT count(*) FROM messages WHERE account_id=2 AND sender_name IS NOT NULL";
    assert_eq!(scalar(&pool, q).await, 1);
}

/// The queue's size, names.rs.
const QUEUE: i32 = 4096;

/// A full queue drops lookups, never messages. The first event of a message
/// without a lookup says so, so its push does not wait. The others wait for
/// the end of an hour-long flood wait and get their name then.
#[tokio::test]
async fn a_full_queue_drops_the_lookup_and_stores_the_message() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let mut lookup = l.sender_lookup().unwrap();
    l.apply(&mut Offline, &bare(1)).await.unwrap();
    lookup.settle(&Flooding::new(3600)).await;
    let updates = (2..=QUEUE).map(|id| new(from(id, USER))).collect();
    l.apply(&mut Offline, &batch(updates)).await.unwrap();
    let mut rx = l.subscribe();
    let updates = (1..=4).map(|i| new(from(QUEUE + i, USER))).collect();
    l.apply(&mut Offline, &batch(updates)).await.unwrap();
    let last = i64::from(QUEUE);
    let expected: Vec<_> = (1..=4)
        .map(|i| event("new_message", last + i, None, false))
        .collect();
    assert_eq!(events(&mut rx), expected);
    skip(3700).await;
    let client = Client::knows("Test User");
    lookup.settle(&client).await;
    assert_eq!(client.users(), [USER]);
    assert_eq!(scalar(&p, "SELECT count(*) FROM messages").await, last + 4);
    let q = "SELECT count(*) FROM messages WHERE sender_name='Test User'";
    assert_eq!(scalar(&p, q).await, last);
    // There is room again.
    let mut rx = l.subscribe();
    l.apply(&mut Offline, &bare(QUEUE + 5)).await.unwrap();
    assert_eq!(
        events(&mut rx),
        [event("new_message", last + 5, None, true)]
    );
}

#[tokio::test]
async fn fifty_messages_from_one_sender_make_one_request() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let client = Client::knows("Test User");
    for id in 1..=25 {
        l.apply(&mut Offline, &batch(vec![new(from(id, USER))]))
            .await
            .unwrap();
    }
    let rest = (26..=50).map(|id| new(from(id, USER))).collect();
    l.apply(&mut Offline, &batch(rest)).await.unwrap();
    l.sender_lookup().unwrap().settle(&client).await;
    assert_eq!(client.users(), [USER]);
    let q = "SELECT count(*) FROM messages WHERE sender_name='Test User'";
    assert_eq!(scalar(&p, q).await, 50);
}

#[tokio::test]
async fn a_name_the_update_carries_is_never_replaced() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(&mut Offline, &bare(1)).await.unwrap();
    let mut carried = bare(2);
    carried.1.push(user(USER, "Update Name").into());
    l.apply(&mut Offline, &carried).await.unwrap();
    let client = Client::knows("Reply Name");
    l.sender_lookup().unwrap().settle(&client).await;
    assert_eq!(
        names(&p).await,
        [named(1, "Reply Name"), named(2, "Update Name")]
    );
    assert_eq!(client.users(), [USER]);
}

#[tokio::test]
async fn a_redelivered_message_without_a_name_gets_one() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let update = batch(vec![new(from(1, USER))]);
    l.apply(&mut Offline, &update).await.unwrap();
    // A restart loses what waited in memory. The source repeats the envelope.
    let mut l = Listener::open(
        Database::Sqlite(p.clone()),
        cfg.for_account(1).unwrap(),
        100,
    )
    .await
    .unwrap();
    l.apply(&mut Offline, &update).await.unwrap();
    l.sender_lookup()
        .unwrap()
        .settle(&Client::knows("Test User"))
        .await;
    assert_eq!(names(&p).await, [named(1, "Test User")]);
}

/// Control for the rules that stay: a deleted account or a channel the update
/// carries, and an anonymous admin, are never asked for.
#[tokio::test]
async fn carried_senders_and_anonymous_admins_are_not_asked_for() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let mut deleted = user(USER, "");
    deleted.first_name = None;
    deleted.deleted = true;
    let mut envelope = batch(vec![
        new(from(1, USER)),
        as_channel(2, 12),
        new(msg(GROUP, 3, "anonymous")),
    ]);
    envelope.1.push(deleted.into());
    // Flags, flags2, id, title, photo and date.
    let mut carried = 0i32.to_bytes();
    carried.extend(0i32.to_bytes());
    carried.extend(12i64.to_bytes());
    carried.extend("Test Channel".to_owned().to_bytes());
    carried.extend(e::ChatPhoto::Empty.to_bytes());
    carried.extend(40i32.to_bytes());
    let carried = t::Channel::from_bytes(&carried).unwrap();
    envelope.2.push(carried.into());
    l.apply(&mut Offline, &envelope).await.unwrap();
    let client = Client::default();
    l.sender_lookup().unwrap().settle(&client).await;
    assert!(client.users().is_empty());
    let expected = [(1, None), named(2, "Test Channel"), (3, None)];
    assert_eq!(names(&p).await, expected);
}

/// Telegram marks the sender as deleted in its reply. The message gets no
/// name, as in 9.15.1 (message_utils.py:55-70), and older rows keep theirs.
#[tokio::test]
async fn a_deleted_sender_gives_no_name() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let mut lookup = l.sender_lookup().unwrap();
    l.apply(&mut Offline, &bare(1)).await.unwrap();
    lookup.settle(&Client::knows("Test User")).await;
    l.apply(&mut Offline, &bare(2)).await.unwrap();
    let mut gone = user(USER, "Leftover");
    gone.deleted = true;
    lookup.settle(&Client::new([(USER, Ok(Some(gone)))])).await;
    assert_eq!(names(&p).await, [named(1, "Test User"), (2, None)]);
    let q = "SELECT count(*) FROM users WHERE first_name='Test User' AND account_deleted_at IS NOT NULL";
    assert_eq!(scalar(&p, q).await, 1);
}

/// The update itself can carry the deleted sender. The name from this account's
/// private chat with them is no name for that message either.
#[tokio::test]
async fn a_deleted_sender_in_the_update_gives_no_name() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let mut private = batch(vec![new(msg(USER, 9, "private"))]);
    private.1.push(user(USER, "Before").into());
    l.apply(&mut Offline, &private).await.unwrap();
    let mut gone = user(USER, "");
    gone.first_name = None;
    gone.deleted = true;
    let mut group = bare(1);
    group.1.push(gone.into());
    l.apply(&mut Offline, &group).await.unwrap();
    let client = Client::default();
    l.sender_lookup().unwrap().settle(&client).await;
    assert!(client.users().is_empty());
    assert_eq!(names(&p).await, [(1, None), named(9, "Before")]);
}

/// A deleted account has no name, also when its object still carries one: not
/// for the sender, a service line or the viewer's event.
#[tokio::test]
async fn a_leftover_name_of_a_deleted_account_is_no_name() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    let mut gone = user(USER, "Leftover");
    gone.username = Some("leftover".into());
    gone.deleted = true;
    let mut updates = batch(vec![new(from(1, USER)), joined(2, USER)]);
    updates.1.push(gone.into());
    let mut rx = l.subscribe();
    l.apply(&mut Offline, &updates).await.unwrap();
    assert_eq!(names(&p).await, [(1, None), (2, None)]);
    assert_eq!(
        texts(&p).await[1].1,
        "Someone joined the group via invite link"
    );
    let shown = &rx.try_recv().unwrap()["data"]["message"];
    for field in ["sender_name", "first_name", "last_name", "username"] {
        assert_eq!(shown[field], Value::Null, "{field}");
    }
}

/// The account's own group, so that service messages are followed from the start.
const ACTIONS: &[(&str, &str)] = &[("LISTEN_CHAT_ACTIONS", "true"), ("INCLUDE_CHAT_IDS", "-9")];

async fn texts(pool: &SqlitePool) -> Vec<(i64, String)> {
    sqlx::query_as("SELECT id,text FROM messages ORDER BY account_id,id")
        .fetch_all(pool)
        .await
        .unwrap()
}

fn lines(lines: &[(i64, &str)]) -> Vec<(i64, String)> {
    lines.iter().map(|(id, s)| (*id, (*s).into())).collect()
}

/// Every wording 9.x stores for a person (message_utils.py:1479-1490).
#[tokio::test]
async fn a_service_line_names_the_person_its_update_carries() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    let updates = vec![
        added(2, USER, &[USER + 1]),
        added(3, USER, &[USER]),
        joined(4, USER),
        removed(5, USER, USER + 1),
        removed(6, USER, USER),
    ];
    let mut update = batch(updates);
    update.1.push(user(USER, "Test User").into());
    update.1.push(user(USER + 1, "Second User").into());
    l.apply(&mut Offline, &update).await.unwrap();
    let client = Client::default();
    l.sender_lookup().unwrap().settle(&client).await;
    assert!(client.users().is_empty());
    assert_eq!(
        texts(&p).await,
        lines(&[
            (2, "Second User was added to the group"),
            (3, "Test User joined the group"),
            (4, "Test User joined the group via invite link"),
            (5, "Second User was removed from the group"),
            (6, "Test User left the group"),
        ])
    );
}

#[tokio::test]
async fn an_unknown_person_is_named_once_the_reply_is_in() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    let client = Client::new([
        (USER, Ok(Some(user(USER, "Test User")))),
        (USER + 1, Ok(Some(user(USER + 1, "Second User")))),
    ]);
    let updates = vec![
        joined(1, USER),
        added(2, USER, &[USER + 1]),
        removed(3, USER, USER + 1),
        removed(4, USER + 1, USER + 1),
    ];
    l.apply(&mut Offline, &batch(updates)).await.unwrap();
    // The rows are stored at once, with 9.x's wording for an unknown name.
    let unknown = lines(&[
        (1, "Someone joined the group via invite link"),
        (2, "Someone was added to the group"),
        (3, "Someone was removed from the group"),
        (4, "Someone left the group"),
    ]);
    assert_eq!(texts(&p).await, unknown);
    l.sender_lookup().unwrap().settle(&client).await;
    assert_eq!(client.users(), [USER, USER + 1]);
    assert_eq!(
        texts(&p).await,
        lines(&[
            (1, "Test User joined the group via invite link"),
            (2, "Second User was added to the group"),
            (3, "Second User was removed from the group"),
            (4, "Second User left the group"),
        ])
    );
    assert_eq!(
        names(&p).await,
        [
            named(1, "Test User"),
            named(2, "Test User"),
            named(3, "Test User"),
            named(4, "Second User")
        ]
    );
    assert_eq!(scalar(&p, "SELECT count(*) FROM message_versions").await, 0);
    assert_eq!(scalar(&p, "SELECT count(*) FROM users").await, 0);
}

#[tokio::test]
async fn a_failed_lookup_keeps_someone_in_the_line() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    let client = Client::new([
        (USER, Ok(Some(user(USER, "Test User")))),
        (USER + 1, Err(Error::Disconnected)),
    ]);
    l.apply(&mut Offline, &batch(vec![added(1, USER, &[USER + 1])]))
        .await
        .unwrap();
    l.sender_lookup().unwrap().settle(&client).await;
    assert_eq!(
        texts(&p).await,
        lines(&[(1, "Someone was added to the group")])
    );
    assert_eq!(names(&p).await, [named(1, "Test User")]);
    assert_eq!(client.users(), [USER, USER + 1]);
}

/// 9.x stores one line per service message and names the first person only
/// (`event.user_id`).
#[tokio::test]
async fn several_people_added_in_one_line_name_the_first() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    let client = Client::new([
        (USER, Ok(Some(user(USER, "Test User")))),
        (USER + 1, Ok(Some(user(USER + 1, "Second User")))),
    ]);
    let people = [USER + 1, USER + 2, USER + 3];
    l.apply(&mut Offline, &batch(vec![added(1, USER, &people)]))
        .await
        .unwrap();
    l.sender_lookup().unwrap().settle(&client).await;
    assert_eq!(client.users(), [USER, USER + 1]);
    assert_eq!(
        texts(&p).await,
        lines(&[(1, "Second User was added to the group")])
    );
}

#[tokio::test]
async fn a_changed_service_line_is_never_replaced() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    let updates = (1..=4).map(|id| joined(id, USER)).collect();
    l.apply(&mut Offline, &batch(updates)).await.unwrap();
    // Another writer changes three rows before the reply arrives.
    for change in [
        "UPDATE messages SET text='Someone joined the group' WHERE id=1",
        "UPDATE messages SET text='Sweep Name joined the group via invite link' WHERE id=2",
        "UPDATE messages SET edit_date='2025-01-01 00:00:00' WHERE id=3",
    ] {
        sqlx::query(change).execute(&p).await.unwrap();
    }
    l.sender_lookup()
        .unwrap()
        .settle(&Client::knows("Test User"))
        .await;
    assert_eq!(
        texts(&p).await,
        lines(&[
            (1, "Someone joined the group"),
            (2, "Sweep Name joined the group via invite link"),
            (3, "Someone joined the group via invite link"),
            (4, "Test User joined the group via invite link"),
        ])
    );
}

/// Both rows were deleted and stored again under their old ids: one as an
/// ordinary message with the words of the line, one about another person.
#[tokio::test]
async fn a_late_line_never_joins_a_recreated_row() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    let mut updates = batch(vec![
        joined(1, USER),
        added(2, USER + 1, &[USER]),
        joined(3, USER),
    ]);
    updates.1.push(user(USER + 1, "Moderator").into());
    l.apply(&mut Offline, &updates).await.unwrap();
    run(&p, "DELETE FROM messages WHERE id<=2").await;
    let mut again = batch(vec![
        new(msg_text(1, "Someone joined the group via invite link")),
        added(2, USER + 1, &[USER + 2]),
    ]);
    again.1.push(user(USER, "Carried").into());
    again.1.push(user(USER + 1, "Moderator").into());
    l.apply(&mut Offline, &again).await.unwrap();
    let client = Client::new([
        (USER, Ok(Some(user(USER, "Old Subject")))),
        (USER + 2, Ok(Some(user(USER + 2, "New Subject")))),
    ]);
    l.sender_lookup().unwrap().settle(&client).await;
    assert_eq!(
        texts(&p).await,
        lines(&[
            (1, "Someone joined the group via invite link"),
            (2, "New Subject was added to the group"),
            (3, "Old Subject joined the group via invite link"),
        ])
    );
    assert_eq!(names(&p).await[0], named(1, "Carried"));
}

/// A service update meets an ordinary message with the words of its line under
/// the same id. That text is not the line, so it stays.
#[tokio::test]
async fn a_line_never_completes_the_text_of_an_ordinary_message() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    let words = "Someone joined the group via invite link";
    let mut first = batch(vec![new(msg_text(1, words))]);
    first.1.push(user(USER, "Original").into());
    l.apply(&mut Offline, &first).await.unwrap();
    l.apply(&mut Offline, &batch(vec![joined(1, USER)]))
        .await
        .unwrap();
    let client = Client::knows("Test User");
    l.sender_lookup().unwrap().settle(&client).await;
    assert!(client.users().is_empty());
    assert_eq!(texts(&p).await, lines(&[(1, words)]));
    assert_eq!(names(&p).await, [named(1, "Original")]);
}

/// The same for an ordinary message that has no sender name either.
#[tokio::test]
async fn a_service_update_names_no_ordinary_message() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    let mut lookup = l.sender_lookup().unwrap();
    let words = "Someone joined the group via invite link";
    let first = batch(vec![new(msg_text(1, words))]);
    l.apply(&mut Offline, &first).await.unwrap();
    lookup.settle(&Client::new([(USER, Ok(None))])).await;
    let before = stored(&p).await;
    l.apply(&mut Offline, &batch(vec![joined(1, USER)]))
        .await
        .unwrap();
    lookup.settle(&Client::knows("Test User")).await;
    assert_eq!(stored(&p).await, before);
}

/// The first service update leaves nothing in the row that lets a second pass.
#[tokio::test]
async fn a_repeated_service_update_leaves_an_ordinary_message_alone() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    let words = "Someone joined the group via invite link";
    let mut first = batch(vec![new(msg_text(1, words))]);
    first.1.push(user(USER, "Original").into());
    l.apply(&mut Offline, &first).await.unwrap();
    let before = stored(&p).await;
    for _ in 0..2 {
        l.apply(&mut Offline, &batch(vec![joined(1, USER)]))
            .await
            .unwrap();
    }
    let client = Client::knows("Test User");
    l.sender_lookup().unwrap().settle(&client).await;
    assert_eq!(stored(&p).await, before);
    let q = "SELECT count(*) FROM messages WHERE raw_data LIKE '%service%'";
    assert_eq!(scalar(&p, q).await, 0);
}

#[tokio::test]
async fn each_account_names_the_person_through_its_own_client() {
    let cfg = config(&[
        ("TG_ACCOUNT_1_API_ID", "1"),
        ("TG_ACCOUNT_1_API_HASH", "test-one"),
        ("TG_ACCOUNT_1_PHONE_NUMBER", "+10000000001"),
        ("TG_ACCOUNT_2_API_ID", "2"),
        ("TG_ACCOUNT_2_API_HASH", "test-two"),
        ("TG_ACCOUNT_2_PHONE_NUMBER", "+10000000002"),
        ACTIONS[0],
        ACTIONS[1],
    ]);
    for order in [[0, 1], [1, 0]] {
        let (first, pool) = setup(&cfg).await;
        let second = Listener::open(
            Database::Sqlite(pool.clone()),
            cfg.for_account(2).unwrap(),
            101,
        )
        .await
        .unwrap();
        let mut listeners = [first, second];
        let clients = [Client::knows("Name One"), Client::knows("Name Two")];
        for i in order {
            listeners[i]
                .apply(&mut Offline, &batch(vec![joined(1, USER)]))
                .await
                .unwrap();
            listeners[i]
                .sender_lookup()
                .unwrap()
                .settle(&clients[i])
                .await;
        }
        assert_eq!(
            texts(&pool).await,
            lines(&[
                (1, "Name One joined the group via invite link"),
                (1, "Name Two joined the group via invite link"),
            ])
        );
        for client in clients {
            assert_eq!(client.users(), [USER]);
        }
    }
}

#[tokio::test]
async fn a_redelivered_line_still_without_a_name_gets_one() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    let update = batch(vec![joined(1, USER)]);
    l.apply(&mut Offline, &update).await.unwrap();
    // The sender name was written, the line was not, and the listener restarts.
    sqlx::query("UPDATE messages SET sender_name='Test User'")
        .execute(&p)
        .await
        .unwrap();
    let mut l = Listener::open(
        Database::Sqlite(p.clone()),
        cfg.for_account(1).unwrap(),
        100,
    )
    .await
    .unwrap();
    l.apply(&mut Offline, &update).await.unwrap();
    l.sender_lookup()
        .unwrap()
        .settle(&Client::knows("Test User"))
        .await;
    assert_eq!(
        texts(&p).await,
        lines(&[(1, "Test User joined the group via invite link")])
    );
}

/// The viewer events so far: type, message id, sender name, name pending.
type Event = (String, i64, Option<String>, bool);

fn events(rx: &mut tokio::sync::broadcast::Receiver<Value>) -> Vec<Event> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .map(|f| {
            let data = &f["data"];
            let row = data.get("message").unwrap_or(data);
            (
                f["type"].as_str().unwrap().to_owned(),
                row.get("id")
                    .unwrap_or(&row["message_id"])
                    .as_i64()
                    .unwrap(),
                row["sender_name"].as_str().map(str::to_owned),
                data["name_pending"] == true,
            )
        })
        .collect()
}

fn event(kind: &str, id: i64, name: Option<&str>, pending: bool) -> Event {
    (kind.into(), id, name.map(str::to_owned), pending)
}

#[tokio::test]
async fn a_name_that_arrives_later_sends_a_second_event_and_no_edit() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let mut rx = l.subscribe();
    let updates = vec![new(from(1, USER)), new(from(2, USER))];
    l.apply(&mut Offline, &batch(updates)).await.unwrap();
    assert_eq!(
        events(&mut rx),
        [
            event("new_message", 1, None, true),
            event("new_message", 2, None, true)
        ]
    );
    // The second event carries the text as it is by then.
    l.apply(&mut Offline, &batch(vec![edit(msg_text(2, "edited"), 50)]))
        .await
        .unwrap();
    events(&mut rx);
    l.sender_lookup()
        .unwrap()
        .settle(&Client::knows("Test User"))
        .await;
    let first = rx.try_recv().unwrap();
    assert_eq!(
        first,
        json!({"type":"edit","account_id":1,"data":{"chat_id":GROUP,"message_id":1,
            "new_text":"synthetic probe word","edit_date":null,"edit_hide":0,"sender_name":"Test User"}})
    );
    let second = rx.try_recv().unwrap();
    assert_eq!(second["data"]["new_text"], "edited");
    assert_eq!(second["data"]["edit_date"], "1970-01-01T00:00:50");
    assert_eq!(second["data"]["sender_name"], "Test User");
    assert!(rx.try_recv().is_err());
    // Only the real edit kept a version, and it alone moved an edit time.
    assert_eq!(scalar(&p, "SELECT count(*) FROM message_versions").await, 1);
    let q = "SELECT count(*) FROM messages WHERE edit_date IS NOT NULL";
    assert_eq!(scalar(&p, q).await, 1);
    assert_eq!(l.stats().edits_applied, 1);
}

fn msg_text(id: i32, text: &str) -> t::Message {
    let mut m = from(id, USER);
    m.message = text.into();
    m
}

#[tokio::test]
async fn a_name_of_its_own_needs_no_second_event() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    sqlx::query(
        "INSERT INTO chats(account_id,id,ref,type,first_name,last_synced_message_id)
         VALUES($1,$2,'test','private','Chat Name',0)",
    )
    .bind(l.account_id())
    .bind(USER + 1)
    .execute(&p)
    .await
    .unwrap();
    let mut rx = l.subscribe();
    let mut update = batch(vec![new(from(1, USER)), new(from(2, USER + 1))]);
    update.1.push(user(USER, "Test User").into());
    l.apply(&mut Offline, &update).await.unwrap();
    l.sender_lookup().unwrap().settle(&Client::default()).await;
    assert_eq!(
        events(&mut rx),
        [
            event("new_message", 1, Some("Test User"), false),
            event("new_message", 2, Some("Chat Name"), false)
        ]
    );
}

fn ended(id: i64) -> Value {
    json!({"type":"edit","account_id":1,"data":{"chat_id":GROUP,"message_id":id,"name_pending":false}})
}

/// The push that waits hears about every end of a lookup: one without a name,
/// and one whose row changed meanwhile. That event carries nothing else.
#[tokio::test]
async fn a_lookup_without_a_result_ends_the_wait_of_the_push() {
    let cfg = config(&[("LISTEN_DELETIONS", "true")]);
    let (mut l, _) = setup(&cfg).await;
    let mut rx = l.subscribe();
    let updates = vec![
        new(from(1, USER)),
        new(from(2, USER + 1)),
        new(from(3, USER + 1)),
        delete(&[2]),
    ];
    l.apply(&mut Offline, &batch(updates)).await.unwrap();
    while let Ok(first) = rx.try_recv() {
        assert_ne!(first["type"], "edit");
    }
    let client = Client::new([
        (USER, Err(Error::Disconnected)),
        (USER + 1, Ok(Some(user(USER + 1, "Second User")))),
    ]);
    l.sender_lookup().unwrap().settle(&client).await;
    assert_eq!(rx.try_recv().unwrap(), ended(1));
    assert_eq!(rx.try_recv().unwrap(), ended(2));
    assert_eq!(rx.try_recv().unwrap()["data"]["sender_name"], "Second User");
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn a_message_that_was_not_announced_gets_no_second_event() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    let mut rx = l.subscribe();
    // An edit of a message the archive lacks is stored quietly, and a service
    // message has no event of its own.
    let updates = vec![edit(from(1, USER), 50), joined(2, USER)];
    l.apply(&mut Offline, &batch(updates)).await.unwrap();
    l.sender_lookup()
        .unwrap()
        .settle(&Client::knows("Test User"))
        .await;
    assert_eq!(
        names(&p).await,
        [named(1, "Test User"), named(2, "Test User")]
    );
    assert_eq!(events(&mut rx), []);
}

async fn run(pool: &SqlitePool, sql: &'static str) {
    sqlx::query(sql).execute(pool).await.unwrap();
}

/// Id, text, edit date, deletion flag and saved versions of a message.
type Stored = (i64, Option<String>, Option<String>, i32, i64);

async fn stored(pool: &SqlitePool) -> Vec<Stored> {
    sqlx::query_as(
        "SELECT m.id,m.text,m.edit_date,m.is_deleted,
           (SELECT count(*) FROM message_versions v WHERE v.message_id=m.id)
         FROM messages m ORDER BY m.id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// The row takes the late name whatever its text is by now, and nothing else
/// changes. The event shows it as it is. A deleted row takes no name.
#[tokio::test]
async fn a_late_name_joins_an_edited_row_and_no_deleted_one() {
    let cfg = config(&[("LISTEN_DELETIONS", "true")]);
    let (mut l, p) = setup(&cfg).await;
    let mut rx = l.subscribe();
    let updates = (1..=3).map(|id| new(from(id, USER))).collect();
    l.apply(&mut Offline, &batch(updates)).await.unwrap();
    let updates = vec![edit(msg_text(1, "changed text"), 50), delete(&[2])];
    l.apply(&mut Offline, &batch(updates)).await.unwrap();
    let before = stored(&p).await;
    assert_eq!(before[0].1.as_deref(), Some("changed text"));
    assert_eq!((before[0].4, before[1].3), (1, 1));
    while rx.try_recv().is_ok() {}
    l.sender_lookup()
        .unwrap()
        .settle(&Client::knows("Test User"))
        .await;
    assert_eq!(stored(&p).await, before);
    assert_eq!(
        names(&p).await,
        [named(1, "Test User"), (2, None), named(3, "Test User")]
    );
    let first = rx.try_recv().unwrap();
    assert_eq!(first["data"]["message_id"], 1);
    assert_eq!(first["data"]["new_text"], "changed text");
    assert_eq!(first["data"]["edit_date"], "1970-01-01T00:00:50");
    assert_eq!(rx.try_recv().unwrap(), ended(2));
    assert_eq!(rx.try_recv().unwrap()["data"]["sender_name"], "Test User");
}

/// A backup stores the name while the request is out. The page gets that name,
/// whatever the answer is. A deleted row and another sender's give none.
#[tokio::test]
async fn a_name_stored_during_the_lookup_reaches_the_page() {
    for reply in [Ok(Some(user(USER, "Test User"))), Ok(None)] {
        let cfg = config(&[]);
        let (mut l, p) = setup(&cfg).await;
        let mut rx = l.subscribe();
        // Telegram delivers the first one twice.
        l.apply(&mut Offline, &bare(1)).await.unwrap();
        let updates = (1..=3).map(|id| new(from(id, USER))).collect();
        l.apply(&mut Offline, &batch(updates)).await.unwrap();
        while rx.try_recv().is_ok() {}
        let client = Client::new([(USER, reply)]);
        client.held.store(true, Ordering::SeqCst);
        let mut lookup = l.sender_lookup().unwrap();
        tokio::join!(lookup.settle(&client), async {
            while client.users().is_empty() {
                tokio::task::yield_now().await;
            }
            run(&p, "UPDATE messages SET sender_name='Stored Name'").await;
            run(&p, "UPDATE messages SET is_deleted=1 WHERE id=2").await;
            run(&p, "UPDATE messages SET sender_id=5 WHERE id=3").await;
            client.release.notify_one();
        });
        assert_eq!(
            rx.try_recv().unwrap(),
            json!({"type":"edit","account_id":1,"data":{"chat_id":GROUP,"message_id":1,
                "new_text":"synthetic probe word","edit_date":null,"edit_hide":0,"sender_name":"Stored Name"}})
        );
        for id in 1..=3 {
            assert_eq!(rx.try_recv().unwrap(), ended(id));
        }
        assert!(rx.try_recv().is_err());
    }
}

/// Only the very row that waited takes the name.
#[tokio::test]
async fn a_late_name_joins_only_the_row_that_waited() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let mut rx = l.subscribe();
    let updates = (1..=5).map(|id| new(from(id, USER))).collect();
    l.apply(&mut Offline, &batch(updates)).await.unwrap();
    while rx.try_recv().is_ok() {}
    // Another sender, a name from another writer, gone, and gone and back.
    run(&p, "UPDATE messages SET sender_id=5 WHERE id=1").await;
    run(
        &p,
        "UPDATE messages SET sender_name='Sweep Name' WHERE id=2",
    )
    .await;
    run(&p, "DELETE FROM messages WHERE id IN (3,4)").await;
    run(
        &p,
        "INSERT INTO messages(account_id,chat_id,id,sender_id,date,text,created_at,is_outgoing,is_pinned)
         VALUES(1,-9,4,123456789,'2025-01-01','again','2025-01-01',0,0)",
    )
    .await;
    l.sender_lookup()
        .unwrap()
        .settle(&Client::knows("Test User"))
        .await;
    assert_eq!(
        names(&p).await,
        [
            (1, None),
            named(2, "Sweep Name"),
            (4, None),
            named(5, "Test User")
        ]
    );
    assert_eq!(rx.try_recv().unwrap(), ended(1));
    assert_eq!(rx.try_recv().unwrap()["data"]["sender_name"], "Sweep Name");
    for id in [3, 4] {
        assert_eq!(rx.try_recv().unwrap(), ended(id));
    }
    assert_eq!(rx.try_recv().unwrap()["data"]["sender_name"], "Test User");
}

#[tokio::test]
async fn a_redelivered_message_gets_its_late_name_in_one_event() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let mut rx = l.subscribe();
    l.apply(&mut Offline, &bare(1)).await.unwrap();
    l.apply(&mut Offline, &bare(1)).await.unwrap();
    while rx.try_recv().is_ok() {}
    let client = Client::knows("Test User");
    l.sender_lookup().unwrap().settle(&client).await;
    assert_eq!(names(&p).await, [named(1, "Test User")]);
    assert_eq!(client.users(), [USER]);
    // The second row finds the name in place, which only ends its wait.
    assert_eq!(rx.try_recv().unwrap()["data"]["sender_name"], "Test User");
    assert_eq!(rx.try_recv().unwrap(), ended(1));
    assert!(rx.try_recv().is_err());
}

type Person = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

async fn person(pool: &SqlitePool) -> Person {
    sqlx::query_as("SELECT first_name,last_name,username,phone FROM users WHERE id=123456789")
        .fetch_one(pool)
        .await
        .unwrap()
}

fn fields(first: &str, last: &str, username: &str, phone: &str) -> Person {
    let field = |s: &str| (!s.is_empty()).then(|| s.to_owned());
    (field(first), field(last), field(username), field(phone))
}

/// A late reply can be partial or older than the archive. It adds a missing
/// user and fills empty fields, and never clears or replaces one.
#[tokio::test]
async fn a_late_reply_only_fills_what_the_user_row_lacks() {
    let cfg = config(&[]);
    for (stored, expected) in [
        (
            "INSERT INTO users(id,first_name,last_name,username,phone,is_bot)
             VALUES(123456789,'Kept','Last','kept_name','+10000000000',1)",
            fields("Kept", "Last", "kept_name", "+10000000000"),
        ),
        (
            "INSERT INTO users(id,first_name,username,is_bot) VALUES(123456789,'Kept','',1)",
            fields("Kept", "", "reply_name", ""),
        ),
    ] {
        let (mut l, p) = setup(&cfg).await;
        run(&p, stored).await;
        l.apply(&mut Offline, &batch(vec![new(from(1, USER))]))
            .await
            .unwrap();
        let mut reply = user(USER, "Reply");
        reply.username = Some("reply_name".into());
        l.sender_lookup()
            .unwrap()
            .settle(&Client::new([(USER, Ok(Some(reply)))]))
            .await;
        assert_eq!(person(&p).await, expected);
        assert_eq!(scalar(&p, "SELECT is_bot FROM users").await, 1);
        assert_eq!(names(&p).await, [named(1, "Reply")]);
    }
}

/// An update can carry a partial user (`min`). It fills empty fields and clears
/// or replaces none, in the user row and in the row of the private chat.
#[tokio::test]
async fn a_partial_user_only_fills_what_the_archive_lacks() {
    let cfg = config(&[]);
    let mut partial = user(USER, "Partial");
    partial.min = true;
    let full = fields("First", "Last", "handle", "+10000000000");
    for (stored, expected) in [
        ("'First','Last','handle','+10000000000'", full),
        ("'First',NULL,NULL,NULL", fields("First", "", "", "")),
        ("'','Last',NULL,NULL", fields("Partial", "Last", "", "")),
    ] {
        for private in [false, true] {
            let (mut l, p) = setup(&cfg).await;
            for sql in [
                format!(
                    "INSERT INTO users(id,first_name,last_name,username,phone,is_bot)
                     VALUES({USER},{stored},0)"
                ),
                format!(
                    "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id,
                     first_name,last_name,username,phone)
                     VALUES(1,{USER},'test','private',0,{stored})"
                ),
            ] {
                sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                    .execute(&p)
                    .await
                    .unwrap();
            }
            let message = if private {
                msg(USER, 1, "private")
            } else {
                from(1, USER)
            };
            let mut update = batch(vec![new(message)]);
            update.1.push(partial.clone().into());
            l.apply(&mut Offline, &update).await.unwrap();
            assert_eq!(person(&p).await, expected, "{stored} {private}");
            if private {
                let chat: Person = sqlx::query_as(
                    "SELECT first_name,last_name,username,phone FROM chats WHERE id=123456789",
                )
                .fetch_one(&p)
                .await
                .unwrap();
                assert_eq!(chat, expected, "{stored}");
            }
            assert_eq!(names(&p).await, [named(1, "Partial")]);
        }
    }
}

/// The reply has seen the user now, so `updated_at` moves as in 9.15.1, also
/// when a hundred service messages, which store no user, wait before the
/// regular one.
#[tokio::test]
async fn a_reply_moves_the_users_clock_behind_a_hundred_service_messages() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    run(
        &p,
        "INSERT INTO users(id,first_name,is_bot,updated_at)
         VALUES(123456789,'Kept',0,'2001-01-01 00:00:00')",
    )
    .await;
    let mut lookup = l.sender_lookup().unwrap();
    let old = "SELECT count(*) FROM users WHERE updated_at='2001-01-01 00:00:00'";
    let services = |ids: std::ops::RangeInclusive<i32>| ids.map(|id| joined(id, USER));
    l.apply(&mut Offline, &batch(services(1..=2).collect()))
        .await
        .unwrap();
    lookup.settle(&Client::knows("Test User")).await;
    assert_eq!(scalar(&p, old).await, 1);
    let mut updates: Vec<_> = services(3..=102).collect();
    updates.push(new(from(103, USER)));
    l.apply(&mut Offline, &batch(updates)).await.unwrap();
    lookup.settle(&Client::knows("Test User")).await;
    assert_eq!(scalar(&p, old).await, 0);
    assert_eq!(person(&p).await, fields("Kept", "", "", ""));
    assert_eq!(names(&p).await[102], named(103, "Test User"));
}

#[tokio::test]
async fn a_listener_hands_out_one_lookup() {
    let cfg = config(&[]);
    let (mut l, _) = setup(&cfg).await;
    assert!(l.sender_lookup().is_some());
    assert!(l.sender_lookup().is_none());
}

/// Many waiting messages are named in short transactions, so the lookup never
/// holds the account's write lock for long. One that fails costs its own
/// batch only.
#[tokio::test]
async fn many_waiting_messages_are_named_in_small_batches() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let updates = (1..=250).map(|id| new(from(id, USER))).collect();
    l.apply(&mut Offline, &batch(updates)).await.unwrap();
    run(
        &p,
        "CREATE TRIGGER fail_one BEFORE UPDATE OF sender_name ON messages WHEN NEW.id=150
         BEGIN SELECT RAISE(ABORT,'synthetic'); END",
    )
    .await;
    let client = Client::knows("Test User");
    l.sender_lookup().unwrap().settle(&client).await;
    let q = "SELECT count(*) FROM messages WHERE sender_name='Test User'";
    assert_eq!(scalar(&p, q).await, 150);
    let q = "SELECT count(*) FROM messages WHERE sender_name IS NULL AND id BETWEEN 101 AND 200";
    assert_eq!(scalar(&p, q).await, 100);
    assert_eq!(client.users(), [USER]);
}

type Row = (i64, Option<i32>, String);

/// 9.15.1 stores a live service message without a formatting list and without
/// the hidden-edit flag, and leaves the chat row alone (listener.py:2180-2200).
/// Only a new title or photo changes the chat. A regular message has both
/// fields and refreshes the chat (listener.py:1905-1918, :1960 and :1992).
#[tokio::test]
async fn a_service_message_is_stored_as_9x_stores_it() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    let chat = "SELECT title,updated_at FROM chats WHERE id=-9";
    // The first message of a chat still creates its row.
    l.apply(&mut Offline, &batch(vec![joined(1, USER)]))
        .await
        .unwrap();
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM chats WHERE id=-9").await,
        1
    );
    let old = (Some("Kept".to_owned()), "2001-01-01 00:00:00".to_owned());
    run(
        &p,
        "UPDATE chats SET title='Kept',updated_at='2001-01-01 00:00:00' WHERE id=-9",
    )
    .await;
    let update = batch(vec![joined(2, USER), added(3, USER, &[USER + 1])]);
    for _ in 0..2 {
        // Also when it is delivered again.
        l.apply(&mut Offline, &update).await.unwrap();
        let now: (Option<String>, String) = sqlx::query_as(chat).fetch_one(&p).await.unwrap();
        assert_eq!(now, old);
    }
    let rows: Vec<Row> = sqlx::query_as("SELECT id,edit_hide,raw_data FROM messages ORDER BY id")
        .fetch_all(&p)
        .await
        .unwrap();
    let raw = |action: &str| format!(r#"{{"service_type": "service", "action_type": "{action}"}}"#);
    assert_eq!(
        rows,
        [
            (1, None, raw("chat_joined_by_link")),
            (2, None, raw("chat_joined_by_link")),
            (3, None, raw("chat_add_user")),
        ]
    );
    // A new title does change the chat.
    let title = t::MessageActionChatEditTitle {
        title: "Renamed".into(),
    };
    l.apply(&mut Offline, &batch(vec![action_by(4, USER, title.into())]))
        .await
        .unwrap();
    let now: (Option<String>, String) = sqlx::query_as(chat).fetch_one(&p).await.unwrap();
    assert_eq!(now.0.as_deref(), Some("Renamed"));
    assert_ne!(now.1, old.1);
}

/// Control: a regular message keeps both fields and refreshes the chat.
#[tokio::test]
async fn a_regular_message_keeps_its_fields_and_refreshes_the_chat() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    for id in [1, 2] {
        l.apply(&mut Offline, &batch(vec![new(from(id, USER))]))
            .await
            .unwrap();
        let q = "SELECT count(*) FROM chats WHERE updated_at='2001-01-01 00:00:00'";
        assert_eq!(scalar(&p, q).await, 0);
        run(&p, "UPDATE chats SET updated_at='2001-01-01 00:00:00'").await;
    }
    let rows: Vec<Row> = sqlx::query_as("SELECT id,edit_hide,raw_data FROM messages ORDER BY id")
        .fetch_all(&p)
        .await
        .unwrap();
    let raw = r#"{"entities": []}"#.to_owned();
    assert_eq!(rows, [(1, Some(0), raw.clone()), (2, Some(0), raw)]);
}

/// Telegram answers every request for USER with the same flood wait.
struct Flooding {
    seconds: u32,
    users: Mutex<Vec<i64>>,
}

impl Flooding {
    fn new(seconds: u32) -> Self {
        Self {
            seconds,
            users: Mutex::default(),
        }
    }
    fn asked(&self) -> usize {
        self.users
            .lock()
            .unwrap()
            .iter()
            .filter(|u| **u == USER)
            .count()
    }
}

impl Senders for Flooding {
    async fn sender(&self, _: i64, _: i32, id: i64) -> Reply {
        self.users.lock().unwrap().push(id);
        assert!(self.asked() < 50, "the lookup never gives up");
        if id == USER {
            return Err(Error::Flood {
                seconds: self.seconds,
                premium: false,
            });
        }
        Ok(Some(user(id, "Second User")))
    }
}

/// Only the clock moves. The database works on real time.
async fn skip(seconds: u64) {
    tokio::time::pause();
    tokio::time::advance(std::time::Duration::from_secs(seconds)).await;
    tokio::time::resume();
}

/// 9.15.1 stops after 6 calls with 5 sleeps (telegram_backup.py:514-548), and
/// above MAX_FLOOD_WAIT_SECONDS after the first. Every sleep lasts at least
/// BACKOFF_MIN_SECONDS, also for FLOOD_WAIT_0. The others keep waiting.
#[tokio::test]
async fn a_lookup_gives_up_after_the_flood_waits_9x_accepts() {
    let cfg = config(&[]);
    for (seconds, calls) in [(0, 6), (3, 6), (3601, 1)] {
        let (mut l, p) = setup(&cfg).await;
        let updates = vec![new(from(1, USER)), new(from(2, USER + 1))];
        l.apply(&mut Offline, &batch(updates)).await.unwrap();
        let client = Flooding::new(seconds);
        let mut lookup = l.sender_lookup().unwrap();
        lookup.settle(&client).await;
        assert_eq!(client.asked(), 1);
        skip(1).await;
        lookup.settle(&client).await;
        assert_eq!(client.asked(), 1, "{seconds}: asked again too early");
        for _ in 0..10 {
            skip(3700).await;
            lookup.settle(&client).await;
        }
        assert_eq!(client.asked(), calls, "{seconds}");
        assert_eq!(names(&p).await, [(1, None), named(2, "Second User")]);
    }
}

/// A topic rename and a group's move to a supergroup keep what the backup
/// stores for them. 9.15.1 stores these only in its backup
/// (telegram_backup.py:4506-4524): Telethon has no live event for them.
#[tokio::test]
async fn live_service_messages_keep_their_titles_and_migration_ids() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    let rename = t::MessageActionTopicEdit {
        title: Some("New topic".into()),
        icon_emoji_id: None,
        closed: None,
        hidden: None,
    };
    // Closing a topic is an edit without a title.
    let close = t::MessageActionTopicEdit {
        title: None,
        closed: Some(true),
        ..rename.clone()
    };
    let from = t::MessageActionChannelMigrateFrom {
        title: "Old group".into(),
        chat_id: 5,
    };
    let updates = vec![
        action_by(1, USER, rename.into()),
        action_by(2, USER, close.into()),
        action_by(
            3,
            USER,
            t::MessageActionChatMigrateTo { channel_id: 5 }.into(),
        ),
        action_by(4, USER, from.into()),
    ];
    l.apply(&mut Offline, &batch(updates)).await.unwrap();
    let rows: Vec<(String,)> = sqlx::query_as("SELECT raw_data FROM messages ORDER BY id")
        .fetch_all(&p)
        .await
        .unwrap();
    let raw: Vec<Value> = rows
        .iter()
        .map(|r| serde_json::from_str(&r.0).unwrap())
        .collect();
    assert_eq!(
        raw,
        [
            json!({"service_type":"service","action_type":"topic_edit","new_title":"New topic"}),
            json!({"service_type":"service","action_type":"topic_edit"}),
            json!({"service_type":"service","action_type":"chat_migrate_to",
                "migrate_to_id":-1_000_000_000_005_i64}),
            json!({"service_type":"service","action_type":"channel_migrate_from",
                "new_title":"Old group","migrate_from_id":-5}),
        ]
    );
}

/// An import stores a service message without its action (ta-import, convert.rs).
/// The live copy of a group's migration adds the action, which a backup reads to
/// follow the group (ta-capture, migrations.rs). Text and sender stay.
#[tokio::test]
async fn a_live_migration_reaches_an_imported_message() {
    let cfg = config(ACTIONS);
    let migrated = json!({"service_type":"service","action_type":"chat_migrate_to",
        "migrate_to_id":-1_000_000_000_007_i64});
    let other = json!({"service_type":"service","action_type":"pin_message"});
    for (raw, expected) in [
        (Some("{}".to_owned()), &migrated),
        (None, &migrated),
        // A row about another action stays as it is.
        (Some(other.to_string()), &other),
    ] {
        let (mut l, p) = setup(&cfg).await;
        let text = "Imported Name upgraded to supergroup";
        let chat = "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
             VALUES(1,-9,'test','group',0)";
        run(&p, chat).await;
        sqlx::query(
            "INSERT INTO messages(account_id,chat_id,id,sender_id,sender_name,date,text,raw_data,
             created_at,is_outgoing,is_pinned)
             VALUES(1,-9,1,$1,'Imported Name','2025-01-01 00:00:00',$2,$3,'2025-01-01 00:00:00',0,0)",
        )
        .bind(USER)
        .bind(text)
        .bind(&raw)
        .execute(&p)
        .await
        .unwrap();
        let live = t::MessageActionChatMigrateTo { channel_id: 7 };
        let update = batch(vec![action_by(1, USER, live.into())]);
        l.apply(&mut Offline, &update).await.unwrap();
        let client = Client::default();
        l.sender_lookup().unwrap().settle(&client).await;
        assert!(client.users().is_empty());
        let (stored,): (Option<String>,) = sqlx::query_as("SELECT raw_data FROM messages")
            .fetch_one(&p)
            .await
            .unwrap();
        let stored: Value = serde_json::from_str(&stored.unwrap_or_default()).unwrap_or_default();
        assert_eq!(&stored, expected);
        assert_eq!(texts(&p).await, lines(&[(1, text)]));
        assert_eq!(names(&p).await, [named(1, "Imported Name")]);
    }
}

/// Closing a topic has no line to complete, so nobody asks for its sender when
/// the archive knows the name.
#[tokio::test]
async fn a_service_message_without_a_line_asks_for_no_name() {
    let cfg = config(ACTIONS);
    let (mut l, p) = setup(&cfg).await;
    sqlx::query(
        "INSERT INTO chats(account_id,id,ref,type,first_name,last_synced_message_id)
         VALUES($1,$2,'test','private','Chat Name',0)",
    )
    .bind(l.account_id())
    .bind(USER)
    .execute(&p)
    .await
    .unwrap();
    let close = t::MessageActionTopicEdit {
        title: None,
        icon_emoji_id: None,
        closed: Some(true),
        hidden: None,
    };
    l.apply(&mut Offline, &batch(vec![action_by(1, USER, close.into())]))
        .await
        .unwrap();
    let client = Client::default();
    l.sender_lookup().unwrap().settle(&client).await;
    assert!(client.users().is_empty());
    assert_eq!(names(&p).await, [named(1, "Chat Name")]);
}

#[path = "../../../ta-db/tests/people/mod.rs"]
mod people;

/// The same table as in the backup, gap-fill and import tests.
async fn people_of_an_update(db: Database) {
    let cfg = config(&[]);
    let mut l = Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap();
    let mut wrong = Vec::new();
    for (id, case) in (1..).zip(&people::CASES) {
        people::seed(&db, USER, case.stored, case.gone).await;
        let mut sent = user(USER, "");
        [sent.first_name, sent.last_name, sent.username, sent.phone] =
            case.sent.map(|f| f.map(str::to_owned));
        (sent.min, sent.deleted) = (case.min, case.deleted);
        let mut update = batch(vec![new(msg(USER, id, "private"))]);
        update.1.push(sent.into());
        l.apply(&mut Offline, &update).await.unwrap();
        people::check(&db, USER, case, &["users", "chats, names"], &mut wrong).await;
    }
    assert_eq!(wrong, Vec::<String>::new());
}

#[tokio::test]
async fn an_update_empties_no_field_that_a_partial_user_lacks() {
    people_of_an_update(people::sqlite().await).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn an_update_empties_no_field_that_a_partial_user_lacks_on_postgres() {
    let (_cluster, db) = people::postgres().await;
    people_of_an_update(db).await;
}

/// 9.x logs the waits of this request as those of every other one
/// (telegram_backup.py:514-548).
#[tokio::test]
async fn a_flood_wait_of_a_lookup_is_logged_and_so_is_the_end() {
    let cfg = config(&[]);
    for (seconds, start) in [
        (
            30,
            "WARNING - telegram_archive.telegram_backup - FloodWait: sleeping 3",
        ),
        (3601, "ERROR - telegram_archive.telegram_backup - FloodWait"),
    ] {
        let (mut l, _p) = setup(&cfg).await;
        l.apply(&mut Offline, &bare(1)).await.unwrap();
        let log = ta_say::capture();
        let mut lookup = l.sender_lookup().unwrap();
        lookup.settle(&Flooding::new(seconds)).await;
        let lines = super::log::problems(&log);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with(start), "{lines:?}");
        assert!(lines[0].contains("get_sender"), "{lines:?}");
    }
}

const CHANNEL: i64 = -1_000_000_000_012;
const ANONYMOUS: i64 = -1_000_000_000_013;

/// A channel post and an anonymous admin's message come from the chat itself, and
/// a linked channel's post in its group from that channel. Without the sender's
/// details in the update, the archived title is the name, in the archive and in
/// the webhook.
pub(super) async fn chat_senders_take_the_archived_title(db: Database) {
    let server = delivery::endpoints(200).await;
    let cfg = config(&[
        ("LISTEN_CHAT_ACTIONS", "true"),
        ("EVENT_WEBHOOK_ENABLED", "true"),
        ("EVENT_WEBHOOK_METHOD", "PUT"),
        ("EVENT_WEBHOOK_URL", &format!("{}/events", server.uri())),
        ("EVENT_WEBHOOK_EVENTS", "message_new"),
    ]);
    // The rows of the last backup.
    let chats = "INSERT INTO chats(account_id,id,ref,type,title,last_synced_message_id) VALUES
        (1,-1000000000012,'a','channel','Test Channel',0),
        (1,-1000000000013,'b','group','Test Supergroup',0),
        (1,-9,'c','group','Test Group',0)";
    match &db {
        Database::Sqlite(pool) => drop(sqlx::query(chats).execute(pool).await.unwrap()),
        Database::Postgres(pool) => drop(sqlx::query(chats).execute(pool).await.unwrap()),
    }
    let mut l = Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap()
        .with_delivery(delivery::viewer(&server))
        .unwrap();
    let sent_as = |id, channel_id| {
        let mut m = msg(ANONYMOUS, id, "sent as a channel");
        m.from_id = Some(t::PeerChannel { channel_id }.into());
        m
    };
    let mut post = msg(CHANNEL, 1, "post");
    post.post = true;
    let posted = t::UpdateNewChannelMessage {
        message: post.into(),
        pts: 3,
        pts_count: 1,
    };
    // As the client unpacks a short update: no people and no chats beside it.
    l.apply(&mut Offline, &batch(vec![posted.into()]))
        .await
        .unwrap();
    let admins = vec![
        new(msg(ANONYMOUS, 2, "anonymous")),
        new(msg(GROUP, 3, "anonymous")),
        // A chat that the archive does not know has no name to give.
        new(msg(-10, 4, "unknown")),
        new(sent_as(5, 12)),
        // Channels that only Telegram knows, and one that it refuses.
        new(sent_as(6, 14)),
        new(sent_as(7, 14)),
        new(sent_as(8, 15)),
    ];
    l.apply(&mut Offline, &batch(admins)).await.unwrap();
    let client = Titles::default();
    l.sender_lookup().unwrap().settle(&client).await;
    let mut asked = client.0.into_inner().unwrap();
    asked.sort();
    assert_eq!(asked, [-1_000_000_000_015, -1_000_000_000_014]);
    l.close_delivery().await;
    let stored = "SELECT id,sender_name FROM messages ORDER BY id";
    let rows: Vec<(i64, Option<String>)> = match &db {
        Database::Sqlite(pool) => sqlx::query_as(stored).fetch_all(pool).await.unwrap(),
        Database::Postgres(pool) => sqlx::query_as(stored).fetch_all(pool).await.unwrap(),
    };
    assert_eq!(
        rows,
        [
            named(1, "Test Channel"),
            named(2, "Test Supergroup"),
            named(3, "Test Group"),
            (4, None),
            named(5, "Test Channel"),
            named(6, "Other Channel"),
            named(7, "Other Channel"),
            (8, None)
        ]
    );
    let mut events: Vec<_> = delivery::bodies(&server, "/events")
        .await
        .iter()
        .map(|e| (e["message_id"].as_i64(), e["sender_name"].clone()))
        .collect();
    events.sort_by_key(|e| e.0);
    assert_eq!(
        events,
        [
            (Some(1), json!("Test Channel")),
            (Some(2), json!("Test Supergroup")),
            (Some(3), json!("Test Group")),
            (Some(4), json!("")),
            (Some(5), json!("Test Channel")),
            (Some(6), json!("Other Channel")),
            (Some(7), json!("Other Channel")),
            (Some(8), json!(""))
        ]
    );
}

#[tokio::test]
async fn chat_senders_take_the_archived_title_on_sqlite() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    chat_senders_take_the_archived_title(db).await;
}

/// Knows the title of channel 14 and records the requests for titles. In a
/// flood wait it answers nobody.
#[derive(Default)]
struct Titles(Mutex<Vec<i64>>, AtomicBool);

impl Senders for Titles {
    async fn sender(&self, _: i64, _: i32, _: i64) -> Reply {
        panic!("a channel is no person")
    }
    async fn title(&self, channel: i64) -> ta_telegram::Result<Option<String>> {
        self.0.lock().unwrap().push(channel);
        if self.1.load(Ordering::SeqCst) {
            return Err(Error::Flood {
                seconds: 30,
                premium: false,
            });
        }
        if channel == -1_000_000_000_014 {
            return Ok(Some("Other Channel".into()));
        }
        Err(Error::Rpc {
            code: 400,
            name: "CHANNEL_PRIVATE".into(),
            value: None,
        })
    }
}

fn as_channel(id: i32, channel_id: i64) -> e::Update {
    let mut m = msg(GROUP, id, "sent as a channel");
    m.from_id = Some(t::PeerChannel { channel_id }.into());
    new(m)
}

/// Its messages keep coming, and none of them can get a name.
#[tokio::test]
async fn a_refused_channel_is_asked_for_again_only_after_an_hour() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let mut lookup = l.sender_lookup().unwrap();
    let client = Titles::default();
    for (id, wait, asked) in [(1, 0, 1), (2, 0, 1), (3, 3500, 1), (4, 200, 2)] {
        skip(wait).await;
        let update = batch(vec![as_channel(id, 15)]);
        l.apply(&mut Offline, &update).await.unwrap();
        lookup.settle(&client).await;
        assert_eq!(client.0.lock().unwrap().len(), asked, "message {id}");
    }
    assert_eq!(scalar(&p, "SELECT count(*) FROM messages").await, 4);
}

#[tokio::test]
async fn a_flood_wait_for_a_channel_delays_no_message() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let mut lookup = l.sender_lookup().unwrap();
    let client = Titles::default();
    client.1.store(true, Ordering::SeqCst);
    for id in [1, 2] {
        let update = batch(vec![as_channel(id, 14)]);
        l.apply(&mut Offline, &update).await.unwrap();
        lookup.settle(&client).await;
    }
    assert_eq!(names(&p).await, [(1, None), (2, None)]);
    assert_eq!(client.0.lock().unwrap().len(), 1);
    client.1.store(false, Ordering::SeqCst);
    skip(60).await;
    lookup.settle(&client).await;
    let both = [named(1, "Other Channel"), named(2, "Other Channel")];
    assert_eq!(names(&p).await, both);
    assert_eq!(client.0.lock().unwrap().len(), 2);
}
