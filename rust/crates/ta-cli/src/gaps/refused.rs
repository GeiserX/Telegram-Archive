// SPDX-License-Identifier: GPL-3.0-or-later
//! Gap fill over an interval with one value that PostgreSQL refuses.
use super::telegram::Page;
use super::*;
#[path = "../../../ta-backup/tests/refused/cluster.rs"]
pub(crate) mod cluster;
#[path = "../../../ta-capture/src/tests/values.rs"]
mod values;
use cluster::{Cluster, list, refuse, run, sqlite};
use ta_config::{Config, MediaConfig};
use ta_telegram::{PeerId, tl::types as t};
use values as tl;

const CHAT: i64 = -1_000_000_000_007;
const OTHER: i64 = -1_000_000_000_078;
struct Holes(&'static str);
impl ta_assets::map::Source for Holes {
    async fn dc(&self) -> ta_telegram::Result<i32> {
        Err(ta_telegram::Error::Stopped)
    }
    async fn chunk(
        &self,
        _: i32,
        _: &t::InputWebFileGeoPointLocation,
        _: i32,
    ) -> ta_telegram::Result<(i32, Vec<u8>)> {
        Err(ta_telegram::Error::Stopped)
    }
}
impl Source for Holes {
    async fn rich(&self, _: PeerRef, _: i32) -> ta_telegram::Result<Vec<e::Message>> {
        Ok(vec![])
    }
    async fn resolve(&self, chat: i64) -> std::result::Result<Entity, Fault> {
        Ok(Entity {
            peer: PeerId::from_bot_api_dialog_id(chat)
                .unwrap()
                .to_ambient_ref(),
            name: "Room".into(),
        })
    }
    async fn page(
        &self,
        peer: PeerRef,
        after: i32,
        before: i32,
    ) -> std::result::Result<Page, Fault> {
        let bad = peer.id.bot_api_dialog_id() == Some(CHAT);
        let users: Vec<e::User> = vec![tl::user(20, "").into(), tl::user(21, self.0).into()];
        Ok(Page {
            received: chrono::DateTime::from_timestamp(1_735_689_600, 0)
                .unwrap()
                .naive_utc(),
            messages: (after + 1..before)
                .map(|id| tl::message(peer.id.into(), id, bad.then_some(self.0)).into())
                .collect(),
            names: ta_capture::names(&users, &[]),
            profiles: ta_capture::profiles(&users),
            next: None,
        })
    }
    async fn download_to(
        &self,
        _: PeerRef,
        _: i64,
        _: &ta_capture::Attachment,
        _: &MediaConfig,
        path: &std::path::Path,
    ) -> Result<()> {
        std::fs::write(path, b"abc")?;
        Ok(())
    }
}
async fn seed(db: &Database) {
    let row = |chat: i64, id: i32| {
        format!(
            "INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
                 VALUES(1,{chat},{id},CURRENT_TIMESTAMP,0,0);"
        )
    };
    let chat = |id: i64| {
        format!(
            "INSERT INTO chats(account_id,id,type,ref,last_synced_message_id)
                 VALUES(1,{id},'group','r{}',0);",
            -id
        )
    };
    let rows = [row(CHAT, 1), row(CHAT, 160), row(OTHER, 1), row(OTHER, 9)];
    run(db, &(chat(CHAT) + &chat(OTHER) + &rows.concat())).await;
}

async fn scan(db: &Database, case: &'static str) -> Summary {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::from_map([("BATCH_SIZE", "100"), ("GAP_THRESHOLD", "1")]).unwrap();
    config.backup_path = dir.path().to_owned();
    let archive = Archive::open(db.clone(), dir.path().join("media"), 71, 1, "A")
        .await
        .unwrap();
    let scan = Scan {
        db,
        archive: &archive,
        config: config.for_account(1).unwrap(),
        owner: 71,
        source: Holes(case),
    };
    scan.run(None).await.unwrap()
}

async fn ids(db: &Database, chat: i64) -> usize {
    let sql = format!("SELECT CAST(id AS TEXT) FROM messages WHERE chat_id={chat}");
    list(db, &sql).await.split(',').count()
}

async fn every_value(db: &Database, case: &'static str) {
    seed(db).await;
    // Too big to search: one message is set aside.
    let aside = usize::from(case == "text_huge" && db.is_postgres());
    let summary = scan(db, case).await;
    assert_eq!(
        (summary.total_recovered + aside, summary.errors),
        (165, 0),
        "{case}"
    );
    assert_eq!(
        (ids(db, CHAT).await + aside, ids(db, OTHER).await),
        (160, 9),
        "{case}"
    );
    if !case.contains("title") && case != "username_chat_300" {
        tl::check(db, case, CHAT).await;
    }
    assert_eq!(scan(db, case).await.total_recovered, 0, "{case}");
}

#[tokio::test]
async fn a_gap_fill_on_sqlite_keeps_values_that_postgres_refuses() {
    for case in tl::CASES {
        every_value(&sqlite().await, case).await;
    }
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_gap_fill_on_postgres_stores_every_message_with_a_bad_value() {
    let cluster = Cluster::new();
    for case in tl::CASES {
        let db = cluster.database(case).await;
        every_value(&db, case).await;
        db.close().await;
    }
}

/// The count leaves out a message that the database refused. Any other error
/// fails the interval, so that a later run fills it.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_gap_fill_counts_only_what_it_stored_on_postgres() {
    let cluster = Cluster::new();
    for (name, code, errors) in [("value", "22021", 0), ("disk", "53100", 1)] {
        let db = cluster.database(name).await;
        seed(&db).await;
        refuse(
            &db,
            "messages",
            "NEW.id=3 AND NEW.chat_id=-1000000000007",
            code,
        )
        .await;
        let summary = scan(&db, "control_doc").await;
        assert_eq!(summary.errors, errors, "{name}");
        assert_eq!(
            summary.total_recovered + 4,
            ids(&db, CHAT).await + ids(&db, OTHER).await,
            "{name}"
        );
        db.close().await;
    }
}
