// SPDX-License-Identifier: GPL-3.0-or-later
//! Rechecked messages with a value that PostgreSQL refuses.
use super::*;
use cluster::{Cluster, list, run as sql, sqlite};

#[path = "../../../ta-backup/tests/refused/cluster.rs"]
mod cluster;
#[path = "../../../ta-capture/src/tests/values.rs"]
mod values;

const Z: &str = "a\0b";

async fn seed(db: &Database) {
    sql(
        db,
        r#"UPDATE accounts SET telegram_user_id=10 WHERE id=1;
        INSERT INTO chats(id,ref,type,last_synced_message_id) VALUES(42,'first','private',0);
        INSERT INTO messages(id,chat_id,date,text,is_outgoing,is_pinned,raw_data)
          SELECT i,42,'2020-01-01 00:00:00','before',0,0,'{"entities":[{"type":"text_link","offset":0,"length":1,"url":"o\u0000"}]}'
          FROM (SELECT 1 AS i UNION SELECT 2 UNION SELECT 3) n"#,
    )
    .await;
}

fn edited(id: i32, text: &str) -> t::Message {
    let mut m = message(id, text);
    m.entities = Some(vec![
        t::MessageEntityTextUrl {
            offset: 0,
            length: 1,
            url: Z.into(),
        }
        .into(),
    ]);
    let count = |emoticon: String, count| {
        let reaction = t::ReactionEmoji { emoticon }.into();
        t::ReactionCount {
            chosen_order: None,
            reaction,
            count,
        }
        .into()
    };
    let mut all = reactions(false, &[]);
    let e::MessageReactions::Reactions(r) = &mut all;
    r.results = vec![
        count(Z.into(), i32::MAX),
        count(Z.into(), 5),
        count("e".repeat(60), 1),
    ];
    m.reactions = Some(all);
    m
}

async fn recheck(db: &Database, messages: Vec<t::Message>) -> Changes {
    let store = Store::new(db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let mut page: Vec<e::Message> = messages.into_iter().map(Into::into).collect();
    page.sort_by_key(|m| std::cmp::Reverse(m.id()));
    s.reply(page);
    run(&store, &s, &config(), vec![42], false).await.unwrap()
}

async fn each_value(db: Database) {
    let pg = db.is_postgres();
    seed(&db).await;
    let all = || vec![edited(1, "one"), edited(2, Z), edited(3, "three")];
    let changes = recheck(&db, all()).await;
    assert_eq!((changes.edited, changes.failed_batches), (3, 0));
    // The same messages again are no edit.
    assert_eq!(recheck(&db, all()).await.edited, 0);
    let z = if pg { "a\u{fffd}b" } else { Z };
    assert_eq!(
        list(&db, "SELECT text FROM messages ORDER BY id").await,
        format!("one,{z},three")
    );
    let raw = list(&db, "SELECT raw_data FROM messages WHERE id=2").await;
    let old = list(
        &db,
        "SELECT entities FROM message_versions WHERE message_id=2",
    )
    .await;
    for (json, clean, bad) in [
        (raw, "a\u{fffd}b", r"a\u0000b"),
        (old, "o\u{fffd}", r"o\u0000"),
    ] {
        let json = json.replace(r"\ufffd", "\u{fffd}");
        assert_eq!(
            (json.contains(clean), json.contains(bad)),
            (pg, !pg),
            "{json}"
        );
    }
    let emoji = "SELECT emoji||' '||count FROM reactions WHERE message_id=2 ORDER BY count DESC";
    let long = "e".repeat(if pg { 50 } else { 60 });
    assert_eq!(list(&db, emoji).await, format!("{z} {},{long} 1", i32::MAX));
}

#[tokio::test]
async fn sqlite_takes_each_value_as_it_is() {
    each_value(sqlite().await).await;
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn postgres_takes_each_value_as_9x_does() {
    let cluster = Cluster::new();
    each_value(cluster.database("values").await).await;
}

/// One kind of value on its own. The recheck finds it, and the messages before
/// and after it are updated too.
async fn alone(db: Database, kind: &str) {
    seed(&db).await;
    sql(&db, "UPDATE messages SET raw_data='{}'").await;
    let mut m = message(2, if kind == "text" { Z } else { "two" });
    match kind {
        "entity" => m.entities = edited(2, "").entities,
        "reaction" => m.reactions = edited(2, "").reactions,
        "poll" => {
            let peer = PeerId::user(42).unwrap().into();
            // The shared cases change message 3 alone.
            m.media = values::message(peer, 3, Some("poll_nul")).media;
            assert!(m.media.is_some());
        }
        _ => {}
    }
    let mut closed = m.clone();
    if let Some(e::MessageMedia::Poll(v)) = &mut closed.media {
        let e::Poll::Poll(poll) = &mut v.poll;
        poll.closed = true;
    }
    for m in [m, closed] {
        let page = vec![message(1, "one"), m, message(3, "three")];
        assert_eq!(recheck(&db, page).await.failed_batches, 0, "{kind}");
    }
    let raw = "SELECT raw_data FROM messages WHERE id=2";
    let (stored, z) = match kind {
        "text" => (vec!["SELECT text FROM messages WHERE id=2"], Z),
        "reaction" => (vec!["SELECT emoji FROM reactions WHERE message_id=2"], Z),
        "poll" => (
            vec![
                raw,
                "SELECT payload FROM message_snapshots WHERE message_id=2",
            ],
            r"a\u0000b",
        ),
        _ => (vec![raw], r"a\u0000b"),
    };
    let clean = "a\u{fffd}b";
    for query in stored {
        let value = list(&db, query).await.replace(r"\ufffd", "\u{fffd}");
        let found = (value.contains(clean), value.contains(z));
        let pg = db.is_postgres();
        assert_eq!(found, (pg, !pg), "{kind}: {value:?}");
    }
    let others = "SELECT text FROM messages WHERE id<>2 ORDER BY id";
    assert_eq!(list(&db, others).await, "one,three", "{kind}");
}

#[tokio::test]
async fn sqlite_keeps_each_kind_as_it_came() {
    for kind in ["text", "entity", "poll", "reaction"] {
        alone(sqlite().await, kind).await;
    }
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_refused_edit_text_is_stored_clean() {
    let cluster = Cluster::new();
    alone(cluster.database("text").await, "text").await;
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_refused_entity_is_stored_clean() {
    let cluster = Cluster::new();
    alone(cluster.database("entity").await, "entity").await;
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_refused_poll_is_stored_clean() {
    let cluster = Cluster::new();
    alone(cluster.database("poll").await, "poll").await;
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_refused_reaction_is_stored_clean() {
    let cluster = Cluster::new();
    alone(cluster.database("reaction").await, "reaction").await;
}
