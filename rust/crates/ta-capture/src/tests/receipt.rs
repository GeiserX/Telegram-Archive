// SPDX-License-Identifier: GPL-3.0-or-later
//! A history page keeps the time it arrived through slow media downloads,
//! so a listener confirmation received during the download still wins.
use super::*;
use std::sync::Arc;
use tokio::sync::Notify;

#[derive(Default)]
pub(super) struct Gate {
    started: Notify,
    release: Notify,
}

impl Gate {
    pub(super) async fn hold(&self) {
        self.started.notify_one();
        self.release.notified().await;
    }
}

fn reacted(id: i32, count: i32) -> t::Message {
    let mut m = raw(id);
    m.reactions = Some(
        t::MessageReactions {
            min: false,
            can_see_list: false,
            reactions_as_tags: false,
            recent_reactions: None,
            top_reactors: None,
            results: vec![
                t::ReactionCount {
                    chosen_order: None,
                    reaction: e::Reaction::Paid,
                    count,
                }
                .into(),
            ],
        }
        .into(),
    );
    m
}

#[tokio::test]
async fn page_receipt_survives_a_slow_download_and_a_newer_confirmation_wins() {
    let temp = tempfile::tempdir().unwrap();
    let url = format!("sqlite:///{}/archive.sqlite", temp.path().display());
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let archive = Archive::open(db.clone(), temp.path().join("media"), OWNER, 1, "A")
        .await
        .unwrap();
    // Message 6 is already archived; message 4 is new and has a document.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO chats(account_id,id,ref,type,title,last_synced_message_id)
           VALUES (1,{CHAT},'forum','group','Forum',0);
         INSERT INTO messages(account_id,id,chat_id,date,text,is_outgoing,is_pinned)
           VALUES (1,6,{CHAT},'2025-01-01 00:00:00.000000','item 6',0,0);"
    )))
    .execute(pool)
    .await
    .unwrap();
    let page = chrono::DateTime::from_timestamp(1735689600, 0)
        .unwrap()
        .naive_utc();
    let confirmed = page + chrono::TimeDelta::minutes(1);
    let mut slow = raw(4);
    slow.media = Some(media(12));
    let gate = Arc::new(Gate::default());
    let config = Config::from_map(std::iter::empty::<(&str, &str)>()).unwrap();
    let mut capture = client(
        Fake {
            script: Some(vec![slow.into(), reacted(6, 3).into()]),
            gate: Some(gate.clone()),
            ..Default::default()
        },
        &db,
        archive.account_id(),
        &config,
    );
    let mut live = client(Fake::default(), &db, archive.account_id(), &config);
    let chat = ta_backup::User {
        id: CHAT,
        first_name: "Forum".into(),
    };
    let (report, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(capture.run(&archive), async {
            // The listener confirms message 6 while message 4 downloads.
            gate.started.notified().await;
            let mut listener = archive.listener();
            listener
                .dispatch(
                    &mut live,
                    &chat,
                    ta_backup::Update::Reactions(6, vec![("paid".into(), 5)]),
                    confirmed,
                )
                .await
                .unwrap();
            listener.flush(confirmed).await.unwrap();
            gate.release.notify_one();
        })
    })
    .await
    .expect("capture or listener stalled");
    report.unwrap();
    // The page arrived before the confirmation, so its older count of 3
    // must not replace the newer 5.
    let counts: Vec<(i64, String, i32)> = sqlx::query_as(
        "SELECT message_id,emoji,count FROM reactions WHERE removed_at IS NULL ORDER BY message_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(counts, [(6, "paid".into(), 5)]);
    // The download did run before the page was written.
    let saved: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media WHERE message_id=4")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(saved, 1);
    let history: Vec<(i64, i32)> =
        sqlx::query_as("SELECT message_id,count FROM reaction_history ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
    // A page stamped after the download would be newer and add (6, 3).
    assert_eq!(history, [(6, 5)]);
}
