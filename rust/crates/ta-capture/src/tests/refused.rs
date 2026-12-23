// SPDX-License-Identifier: GPL-3.0-or-later
//! Backups over a history with one value that PostgreSQL refuses.
use super::*;
#[path = "../../../ta-backup/tests/refused/cluster.rs"]
mod cluster;
#[path = "values.rs"]
mod values;
use cluster::{Cluster, list, run, sqlite};
use values as tl;

const OTHER: i64 = -1_000_000_000_078;
struct History {
    case: &'static str,
    through: i32,
}
impl ta_assets::map::Source for History {
    async fn dc(&self) -> Rpc<i32> {
        Err(RpcError::Stopped)
    }
    async fn chunk(
        &self,
        _: i32,
        _: &t::InputWebFileGeoPointLocation,
        _: i32,
    ) -> Rpc<(i32, Vec<u8>)> {
        Err(RpcError::Stopped)
    }
}
impl Source for History {
    async fn followed_dialog(&self, _: PeerId, _: Option<PeerRef>) -> Rpc<Option<Dialog>> {
        Ok(None)
    }
    async fn page(&self, p: PeerRef, after: i32) -> Rpc<HistoryPage> {
        let bad = p.id == peer().id;
        let users: Vec<e::User> = vec![tl::user(20, "").into(), tl::user(21, self.case).into()];
        Ok(HistoryPage {
            received: chrono::DateTime::from_timestamp(1_735_689_600, 0)
                .unwrap()
                .naive_utc(),
            messages: (after + 1..=self.through)
                .map(|id| tl::message(p.id.into(), id, bad.then_some(self.case)).into())
                .collect(),
            names: mapping::names(&users, &[]),
            profiles: mapping::profiles(&users),
            next: None,
        })
    }
    async fn topics(&self, _: TopicCursor) -> Rpc<Topics> {
        Err(RpcError::Disconnected)
    }
    async fn pins(&self, _: PeerRef) -> Rpc<Vec<i64>> {
        Ok(vec![])
    }
    async fn rich(&self, _: PeerRef, _: i32) -> Rpc<Vec<e::Message>> {
        Ok(vec![])
    }
    async fn description(&self, _: PeerRef) -> Rpc<(Option<String>, Option<i32>)> {
        Ok((None, None))
    }
    async fn icons(&self, _: &[i64]) -> Rpc<Vec<e::Document>> {
        Ok(vec![])
    }
    async fn save(
        &self,
        _: &Download,
        path: &Path,
        _: &ta_telegram::DownloadOptions<'_>,
        _: i64,
    ) -> Rpc<FileOutcome> {
        tokio::fs::write(path, b"abc").await?;
        Ok(FileOutcome::Saved { bytes: 3 })
    }
    async fn refresh(&self, _: PeerRef, id: i32) -> Rpc<e::Message> {
        Ok(t::MessageEmpty { id, peer_id: None }.into())
    }
}

async fn ids(db: &Database, table: &str, id: &str, chat: i64) -> String {
    let sql = format!(
        "SELECT CAST({id} AS TEXT) FROM {table} WHERE chat_id={chat} ORDER BY {table}.{id}"
    );
    list(db, &sql).await
}

/// One backup by a new process.
async fn sweep(db: &Database, case: &'static str, through: i32) {
    let config = Config::from_map([("BATCH_SIZE", "100")]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let archive = Archive::open(db.clone(), dir.path().join("media"), OWNER, 1, "A")
        .await
        .unwrap();
    let mut catalog = Catalog::default();
    for (id, name) in [(CHAT, tl::title(case)), (OTHER, "Other".into())] {
        let mut d = forum_dialog();
        d.peer = PeerId::from_bot_api_dialog_id(id).unwrap().to_ambient_ref();
        (d.forum, d.name) = (false, name);
        if id == CHAT && case == "username_chat_300" {
            d.username = Some("x".repeat(300));
        }
        catalog.insert(id, d);
    }
    let mut c = TelegramClient::new(
        History { case, through },
        Store {
            db: db.clone(),
            account: 1,
        },
        config.for_account(1).unwrap(),
        OWNER,
        catalog,
        NonZeroUsize::new(100).unwrap(),
    );
    let report = c.run(&archive).await.unwrap();
    assert!(report.unfinished.is_empty(), "{case}");
}

async fn every_value(db: &Database, case: &'static str) {
    let aside = case == "text_huge" && db.is_postgres();
    let all = |n: i32, aside: bool| {
        (1..=n)
            .filter(|id| !aside || *id != 3)
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    for through in [5, 160] {
        sweep(db, case, through).await;
        for chat in [CHAT, OTHER] {
            assert_eq!(
                ids(db, "messages", "id", chat).await,
                all(through, aside && chat == CHAT),
                "{case}"
            );
            assert_eq!(
                ids(db, "sync_status", "last_message_id", chat).await,
                through.to_string()
            );
        }
        tl::check(db, case, CHAT).await;
    }
    let has_file = ["control_doc", "mime", "file", "video", "size", "caption"]
        .iter()
        .any(|kind| case.starts_with(kind));
    let files = ids(db, "media", "message_id", CHAT).await;
    assert_eq!(files, if has_file { "3,4" } else { "4" }, "{case}");
    let versions = "SELECT CAST(count(*) AS TEXT) FROM message_versions";
    assert_eq!(list(db, versions).await, "0", "{case}");
}

#[tokio::test]
async fn a_backup_on_sqlite_keeps_values_that_postgres_refuses() {
    for case in tl::CASES {
        every_value(&sqlite().await, case).await;
    }
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_backup_on_postgres_stores_every_message_with_a_bad_value() {
    let cluster = Cluster::new();
    for case in tl::CASES {
        let db = cluster.database(case).await;
        every_value(&db, case).await;
        db.close().await;
    }
}

/// An earlier build of v10 lost the whole chat for one bad value and wrote no
/// position. The next backup completes it.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn an_archive_with_a_chat_that_never_got_a_position_heals_on_postgres() {
    let cluster = Cluster::new();
    let db = cluster.database("heals").await;
    sweep(&db, "text_nul", 5).await;
    run(
        &db,
        "DELETE FROM media WHERE chat_id=-1000000000007;
         DELETE FROM messages WHERE chat_id=-1000000000007;
         DELETE FROM sync_status WHERE chat_id=-1000000000007",
    )
    .await;
    every_value(&db, "text_nul").await;
    db.close().await;
}
