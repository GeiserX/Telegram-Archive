// SPDX-License-Identifier: GPL-3.0-or-later
//! Which missing messages count as deleted, from Telegram's replies to the
//! stored rows, in both deletion modes.
use super::*;
use ta_config::DeletionMode;

const USER: i64 = 42;

fn channel(change: impl Fn(&mut t::Channel)) -> e::Chat {
    let mut raw = vec![0; 8];
    raw.extend(8_i64.to_bytes());
    raw.extend("synthetic".to_string().to_bytes());
    raw.extend(e::ChatPhoto::Empty.to_bytes());
    raw.extend(1_i32.to_bytes());
    let mut c = t::Channel::from_bytes(&raw).unwrap();
    change(&mut c);
    c.into()
}

fn user(change: impl Fn(&mut t::User)) -> e::User {
    let mut raw = vec![0; 8];
    raw.extend(USER.to_bytes());
    let mut u = t::User::from_bytes(&raw).unwrap();
    change(&mut u);
    u.into()
}

fn name(active: bool) -> Vec<e::Username> {
    vec![
        t::Username {
            editable: false,
            active,
            deletable: false,
            expired: false,
            username: "synthetic".into(),
        }
        .into(),
    ]
}

fn settings() -> e::PeerNotifySettings {
    t::PeerNotifySettings::from_bytes(&[0; 4]).unwrap().into()
}

fn full(hidden: bool, min: Option<i32>, chat: &e::Chat) -> e::messages::ChatFull {
    let mut raw = vec![0; 8];
    raw.extend(8_i64.to_bytes());
    raw.extend(String::new().to_bytes());
    raw.extend([0; 12]);
    raw.extend(e::Photo::Empty(t::PhotoEmpty { id: 0 }).to_bytes());
    raw.extend(settings().to_bytes());
    raw.extend(Vec::<e::BotInfo>::new().to_bytes());
    raw.extend(1_i32.to_bytes());
    let mut c = t::ChannelFull::from_bytes(&raw).unwrap();
    c.hidden_prehistory = hidden;
    c.available_min_id = min;
    t::messages::ChatFull {
        full_chat: c.into(),
        chats: vec![chat.clone()],
        users: vec![],
    }
    .into()
}

fn dialogs(
    chat: i64,
    top: Option<e::Message>,
    users: Vec<e::User>,
    chats: Vec<e::Chat>,
) -> e::messages::PeerDialogs {
    let mut raw = vec![0; 4];
    raw.extend(e::Peer::from(PeerId::from_bot_api_dialog_id(chat).unwrap()).to_bytes());
    raw.extend(top.as_ref().map_or(0, |m| m.id()).to_bytes());
    raw.extend([0; 24]);
    raw.extend(settings().to_bytes());
    t::messages::PeerDialogs {
        dialogs: vec![t::Dialog::from_bytes(&raw).unwrap().into()],
        messages: top.into_iter().collect(),
        chats,
        users,
        state: t::updates::State::from_bytes(&[0; 20]).unwrap().into(),
    }
    .into()
}

/// Ids 1, 2 and 3 are stored and Telegram returns none of them. `deleted` is
/// what the archive must then record. The rest must stay as it is.
struct Case {
    name: &'static str,
    chat: i64,
    reply: Messages,
    dialogs: e::messages::PeerDialogs,
    full: Option<e::messages::ChatFull>,
    /// The second lookup. None: it must not be asked for.
    again: Option<ReadResult<Messages>>,
    deleted: &'static [i64],
}

/// The second lookup returns none of `ids` either.
fn still_missing(ids: &[i64]) -> Option<ReadResult<Messages>> {
    let rows: Vec<_> = ids.iter().rev().map(|&id| empty(id as i32)).collect();
    (!ids.is_empty()).then(|| Ok(channel_page(500, rows).into()))
}

/// `at` puts `chat` into one of the three replies that carry it, and an open
/// channel into the others: each of them must refuse alone. None: into all.
fn channel_case(
    name: &'static str,
    chat: &e::Chat,
    at: Option<usize>,
    (hidden, min): (bool, Option<i32>),
    deleted: &'static [i64],
) -> Case {
    let open = channel(|_| {});
    let pick = |i| {
        if at.is_none_or(|at| at == i) {
            chat
        } else {
            &open
        }
    };
    let mut reply = channel_page(0, vec![empty(3), empty(2), empty(1)]);
    reply.chats = vec![pick(0).clone()];
    Case {
        name,
        chat: CHANNEL,
        reply: reply.into(),
        dialogs: dialogs(
            CHANNEL,
            Some(posted(9, "last").into()),
            vec![],
            vec![pick(1).clone()],
        ),
        full: Some(full(hidden, min, pick(2))),
        again: still_missing(deleted),
        deleted,
    }
}

fn user_case(
    name: &'static str,
    change: impl Fn(&mut t::User),
    at: Option<usize>,
    deleted: &'static [i64],
) -> Case {
    let pick = |i| {
        if at.is_none_or(|at| at == i) {
            user(&change)
        } else {
            user(|_| {})
        }
    };
    let Messages::Messages(mut reply) = page(vec![empty(3), empty(2), empty(1)]) else {
        unreachable!()
    };
    reply.users = vec![pick(0)];
    Case {
        name,
        chat: USER,
        reply: reply.into(),
        dialogs: dialogs(USER, Some(message(9, "last").into()), vec![pick(1)], vec![]),
        full: None,
        again: None,
        deleted,
    }
}

fn cases() -> Vec<Case> {
    const ALL: &[i64] = &[1, 2, 3];
    const NONE: &[i64] = &[];
    let open = (false, None);
    let joined = channel(|_| {});
    let public = channel(|c| (c.left, c.username) = (true, Some("synthetic".into())));
    let mut cases = vec![
        channel_case("joined channel", &joined, None, open, ALL),
        // Id 2 is the last one the account may not read.
        channel_case("limit", &joined, None, (false, Some(2)), &[3]),
        channel_case(
            "hidden history with a limit",
            &joined,
            None,
            (true, Some(2)),
            &[3],
        ),
        channel_case("limit above all", &joined, None, (true, Some(3)), NONE),
        channel_case(
            "hidden history without a limit",
            &joined,
            None,
            (true, None),
            NONE,
        ),
        channel_case(
            "hidden history with limit 0",
            &joined,
            None,
            (true, Some(0)),
            NONE,
        ),
        channel_case("public channel, not joined", &public, None, open, ALL),
        channel_case(
            "public channel with a limit",
            &public,
            None,
            (false, Some(2)),
            &[3],
        ),
        channel_case(
            "public by a second name",
            &channel(|c| (c.left, c.usernames) = (true, Some(name(true)))),
            None,
            open,
            ALL,
        ),
        user_case("open private chat", |_| {}, None, ALL),
        user_case("deleted account", |u| u.deleted = true, None, ALL),
    ];
    // An admin opened the history after the first lookup: the messages return.
    let live = |id| e::Message::from(posted(id, "kept"));
    for (name, again, deleted) in [
        ("history opened", Ok(vec![live(3), live(2), live(1)]), NONE),
        (
            "history opened, 2 deleted",
            Ok(vec![live(3), empty(2), live(1)]),
            &[2],
        ),
        ("second lookup fails", Err(ReadError::Disconnected), NONE),
        (
            "second lookup lacks a row",
            Ok(vec![empty(3), empty(2)]),
            NONE,
        ),
        (
            "second lookup in another order",
            Ok(vec![empty(3), empty(1), empty(2)]),
            NONE,
        ),
    ] {
        let mut case = channel_case(name, &joined, None, open, deleted);
        case.again = Some(again.map(|rows| channel_page(3, rows).into()));
        cases.push(case);
    }
    let mut inexact = channel_page(3, vec![empty(3), empty(2), empty(1)]);
    inexact.inexact = true;
    let mut case = channel_case("second lookup inexact", &joined, None, open, NONE);
    case.again = Some(Ok(inexact.into()));
    cases.push(case);
    // A returned lower message proves nothing without a limit.
    let mut case = channel_case(
        "hidden history, lower message",
        &joined,
        None,
        (true, None),
        NONE,
    );
    case.reply = channel_page(3, vec![empty(3), empty(2), live(1)]).into();
    cases.push(case);
    let left = |c: &mut t::Channel| (c.left, c.username) = (true, Some("synthetic".into()));
    for at in 0..3 {
        for (name, chat) in [
            ("left private channel", channel(|c| c.left = true)),
            (
                "name not active",
                channel(|c| (c.left, c.usernames) = (true, Some(name(false)))),
            ),
            (
                "empty name",
                channel(|c| (c.left, c.username) = (true, Some(String::new()))),
            ),
            ("restricted channel", channel(|c| c.restricted = true)),
            (
                "restricted public channel",
                channel(|c| {
                    left(c);
                    c.restricted = true
                }),
            ),
            (
                "partial public channel",
                channel(|c| {
                    left(c);
                    c.min = true
                }),
            ),
            (
                "direct messages of a channel",
                channel(|c| {
                    left(c);
                    c.monoforum = true
                }),
            ),
            (
                "banned from a public channel",
                channel(|c| {
                    left(c);
                    let mut raw = 1_i32.to_bytes();
                    raw.extend(0_i32.to_bytes());
                    c.banned_rights = Some(t::ChatBannedRights::from_bytes(&raw).unwrap().into());
                }),
            ),
            (
                "forbidden channel",
                t::ChannelForbidden {
                    broadcast: true,
                    megagroup: false,
                    monoforum: false,
                    id: 8,
                    access_hash: 0,
                    title: String::new(),
                    until_date: None,
                }
                .into(),
            ),
        ] {
            cases.push(channel_case(name, &chat, Some(at), open, NONE));
        }
    }
    for at in 0..2 {
        cases.push(user_case(
            "partial deleted account",
            |u| (u.min, u.deleted) = (true, true),
            Some(at),
            NONE,
        ));
        cases.push(user_case(
            "restricted account",
            |u| u.restricted = true,
            Some(at),
            NONE,
        ));
    }
    // The last message is not really returned, or the history is cleared.
    for (name, top) in [
        ("last message missing", Some(empty(9))),
        ("cleared chat", None),
    ] {
        let mut case = channel_case(name, &public, None, open, NONE);
        case.dialogs = dialogs(CHANNEL, top.clone(), vec![], vec![public.clone()]);
        cases.push(case);
        let mut case = user_case(name, |u| u.deleted = true, None, NONE);
        case.dialogs = dialogs(USER, top, vec![user(|u| u.deleted = true)], vec![]);
        cases.push(case);
    }
    // The lookup misses message 3, and the chat still returns it as its last.
    let mut case = channel_case("last message looked up", &joined, None, open, NONE);
    let last = Some(posted(3, "last").into());
    case.dialogs = dialogs(CHANNEL, last, vec![], vec![joined.clone()]);
    cases.push(case);
    let mut case = user_case("last message looked up", |_| {}, None, NONE);
    let last = Some(message(3, "last").into());
    case.dialogs = dialogs(USER, last, vec![user(|_| {})], vec![]);
    cases.push(case);
    // A last message with a restriction label is still there.
    let mut case = channel_case("labelled last message", &joined, None, open, ALL);
    case.dialogs = dialogs(
        CHANNEL,
        Some(labelled(9, "last").into()),
        vec![],
        vec![joined.clone()],
    );
    cases.push(case);
    cases
}

macro_rules! on {
    ($db:expr, $pool:ident, $run:expr) => {
        match $db {
            Database::Sqlite($pool) => $run,
            Database::Postgres($pool) => $run,
        }
    };
}

pub(super) async fn every_case(db: &Database) {
    on!(db, pool, {
        sqlx::raw_sql(
            "UPDATE accounts SET telegram_user_id=10 WHERE id=1;
             INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
               (1,42,'user','private',0),(1,-1000000000008,'channel','channel',0);",
        )
        .execute(pool)
        .await
        .unwrap();
    });
    for mode in [DeletionMode::Soft, DeletionMode::Hard] {
        for case in cases() {
            on!(db, pool, {
                sqlx::raw_sql(
                    "DELETE FROM messages;
                     INSERT INTO messages(account_id,id,chat_id,date,text,is_outgoing,is_pinned)
                       SELECT 1,n.id,c.id,CURRENT_TIMESTAMP,'kept',0,0
                       FROM chats c, (SELECT 1 AS id UNION SELECT 2 UNION SELECT 3) n;",
                )
                .execute(pool)
                .await
                .unwrap();
            });
            let at = format!("{} {mode:?}", case.name);
            println!("case: {at}");
            let store = Store::new(db, 1, 10).await.unwrap();
            let s = Synthetic {
                pages: Some((case.dialogs, case.full)),
                ..Synthetic::default()
            };
            let missing = wire::batch(
                PeerId::from_bot_api_dialog_id(case.chat)
                    .unwrap()
                    .to_ambient_ref(),
                &[3, 2, 1],
                &case.reply,
            );
            let unknown = 3 - missing.present.len() - case.deleted.len();
            drop(missing);
            s.lookups.borrow_mut().push_back(Ok(case.reply));
            s.lookups.borrow_mut().extend(case.again);
            let mut cfg = config();
            cfg.listener.deletion_mode = mode;
            let r = run(&store, &s, &cfg, vec![case.chat], false).await.unwrap();
            assert_eq!(r.deleted, case.deleted.len(), "{at}");
            assert_eq!(r.unknown, unknown, "{at}");
            assert!(s.lookups.borrow().is_empty(), "{at}");
            let rows: Vec<(i64, i64, i32)> = on!(db, pool, {
                sqlx::query_as("SELECT chat_id,id,is_deleted FROM messages ORDER BY chat_id,id")
                    .fetch_all(pool)
                    .await
                    .unwrap()
            });
            // Nothing of the other chat moves, in any case.
            let gone: Vec<i64> = (1..=3)
                .filter(|&id| !rows.contains(&(case.chat, id, 0)))
                .collect();
            assert_eq!(gone, case.deleted, "{at}");
            let removed = if mode == DeletionMode::Hard {
                gone.len()
            } else {
                0
            };
            assert_eq!(rows.len(), 6 - removed, "{at}");
            assert_eq!(
                rows.iter().filter(|r| r.2 == 0).count(),
                6 - gone.len(),
                "{at}"
            );
        }
    }
}

#[tokio::test]
async fn only_a_readable_missing_message_is_deleted() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    every_case(&db).await;
}
