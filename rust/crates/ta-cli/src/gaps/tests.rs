// SPDX-License-Identifier: GPL-3.0-or-later
use super::telegram::{Fault, Page};
use super::*;
use std::{collections::VecDeque, sync::Mutex};
use ta_config::{Config, MediaConfig};
use ta_telegram::{
    PeerId,
    tl::{Deserializable, Serializable, enums as e, types as t},
};
use tempfile::TempDir;

const CHAT: i64 = 17;
const OWNER: i64 = 81;

fn message(id: i32) -> t::Message {
    let mut bytes = vec![0; 8];
    bytes.extend(id.to_bytes());
    bytes.extend(e::Peer::from(PeerId::user(CHAT).unwrap()).to_bytes());
    bytes.extend(123_i32.to_bytes());
    bytes.extend(format!("recovered {id}").to_bytes());
    t::Message::from_bytes(&bytes).unwrap()
}

fn page(ids: &[i32], next: Option<i32>) -> std::result::Result<Page, Fault> {
    Ok(Page {
        received: chrono::DateTime::from_timestamp(1735689600, 0)
            .unwrap()
            .naive_utc(),
        messages: ids.iter().map(|&id| message(id).into()).collect(),
        names: [(CHAT, "Fixture".to_string())].into(),
        profiles: Default::default(),
        next,
    })
}

type Request = (i32, i32, std::result::Result<Page, Fault>);

#[derive(Default)]
struct Fake {
    resolved: Mutex<Vec<i64>>,
    requests: Mutex<VecDeque<Request>>,
    /// A listener confirmation committed while the attachment downloads.
    confirmation: Mutex<Option<(sqlx::SqlitePool, String, String)>>,
    /// Every attachment requested, by message ID.
    downloads: Mutex<Vec<i64>>,
    /// The first downloads fail with these errors, in order.
    download_errors: Mutex<VecDeque<Error>>,
    /// What the account's own session knows people as.
    session: ta_capture::Names,
}

impl ta_assets::map::Source for Fake {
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

impl Source for Fake {
    async fn rich(&self, _: PeerRef, _: i32) -> ta_telegram::Result<Vec<e::Message>> {
        Ok(vec![])
    }
    async fn session_names(&self, _: &[i64]) -> ta_capture::Names {
        self.session.clone()
    }
    async fn resolve(&self, chat: i64) -> std::result::Result<Entity, Fault> {
        self.resolved.lock().unwrap().push(chat);
        match chat {
            18 => Err(Fault::NoAccess("Telegram RPC 400: CHANNEL_PRIVATE".into())),
            19 => Err(ta_telegram::Error::Disconnected.into()),
            _ => Ok(Entity {
                peer: PeerId::from_bot_api_dialog_id(chat)
                    .unwrap()
                    .to_ambient_ref(),
                name: "Fixture".into(),
            }),
        }
    }
    async fn page(
        &self,
        peer: PeerRef,
        after: i32,
        before: i32,
    ) -> std::result::Result<Page, Fault> {
        assert_eq!(peer.id, PeerId::user(CHAT).unwrap());
        let (lo, hi, result) = self
            .requests
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected fetch");
        assert_eq!((after, before), (lo, hi));
        result
    }
    async fn download_to(
        &self,
        peer: PeerRef,
        id: i64,
        file: &ta_capture::Attachment,
        _: &MediaConfig,
        path: &std::path::Path,
    ) -> Result<()> {
        // Message N carries document 89 + N.
        assert_eq!((peer.id, file.id), (PeerId::user(CHAT).unwrap(), 89 + id));
        assert!(!path.exists());
        self.downloads.lock().unwrap().push(id);
        let failure = self.download_errors.lock().unwrap().pop_front();
        if let Some(error) = failure {
            return Err(error);
        }
        let confirmation = self.confirmation.lock().unwrap().take();
        if let Some((pool, key, value)) = confirmation {
            sqlx::query("INSERT INTO metadata(key,value) VALUES($1,$2)")
                .bind(key)
                .bind(value)
                .execute(&pool)
                .await
                .unwrap();
        }
        std::fs::write(path, b"pdf")?;
        Ok(())
    }
}

struct Fixture {
    _dir: TempDir,
    db: Database,
    archive: Archive,
    config: Config,
}

impl Fixture {
    async fn new(ids: &[i64]) -> Self {
        Self::on(Database::connect("sqlite::memory:").await.unwrap(), ids).await
    }

    async fn on(db: Database, ids: &[i64]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        db.migrate().await.unwrap();
        let mut config = Config::from_map([
            ("BATCH_SIZE", "2"),
            ("GAP_THRESHOLD", "1"),
            ("SKIP_TOPIC_IDS", "17:8"),
        ])
        .unwrap();
        config.backup_path = dir.path().to_owned();
        let archive = Archive::open(db.clone(), dir.path().join("media"), OWNER, 1, "fixture")
            .await
            .unwrap();
        let f = Self {
            _dir: dir,
            db,
            archive,
            config,
        };
        f.seed(1, CHAT, ids).await;
        f
    }

    fn pool(&self) -> &sqlx::SqlitePool {
        let Database::Sqlite(pool) = &self.db else {
            unreachable!()
        };
        pool
    }

    async fn seed(&self, account: i32, chat: i64, ids: &[i64]) {
        macro_rules! seed {
            ($pool:expr) => {
                sqlx::query("INSERT INTO chats(account_id,id,type,ref,last_synced_message_id) VALUES($1,$2,'private',$3,73)")
                    .bind(account).bind(chat).bind(format!("fixture-{account}-{chat}")).execute($pool).await.unwrap();
                for &id in ids {
                    sqlx::query("INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES($1,$2,$3,CURRENT_TIMESTAMP,0,1)")
                        .bind(account).bind(chat).bind(id).execute($pool).await.unwrap();
                }
            };
        }
        match &self.db {
            Database::Sqlite(pool) => {
                seed!(pool);
            }
            Database::Postgres(pool) => {
                seed!(pool);
            }
        }
    }

    fn scan(&self, requests: impl IntoIterator<Item = Request>) -> Scan<'_, Fake> {
        Scan {
            db: &self.db,
            archive: &self.archive,
            config: self.config.for_account(1).unwrap(),
            owner: OWNER,
            source: Fake {
                requests: Mutex::new(requests.into_iter().collect()),
                ..Default::default()
            },
        }
    }

    async fn ids(&self, account: i32) -> Vec<i64> {
        sqlx::query_scalar("SELECT id FROM messages WHERE account_id=$1 AND chat_id=$2 ORDER BY id")
            .bind(account)
            .bind(CHAT)
            .fetch_all(self.pool())
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn interrupted_page_keeps_committed_batch_and_rescans_only_remaining_holes() {
    let f = Fixture::new(&[1, 8, 11]).await;
    sqlx::query("INSERT INTO sync_status(account_id,chat_id,last_message_id,message_count,full_sync_cursor) VALUES(1,17,73,44,5)").execute(f.pool()).await.unwrap();
    f.seed(2, CHAT, &[2, 3, 4, 5, 6, 7, 9, 10]).await;
    let first = f.scan([
        (1, 8, page(&[2, 3, 4], Some(4))),
        (4, 8, Err(Error::Interrupted.into())),
        (8, 11, page(&[9, 10], None)),
    ]);
    let log = ta_say::capture();
    let report = first.run(None).await.unwrap();
    assert_eq!(
        log.take(),
        [
            "INFO - telegram_archive.telegram_backup - Gap-fill: scanning 1 chat(s) with threshold=1",
            "INFO - telegram_archive.telegram_backup - Gap-fill: chat has 2 gap(s)",
            "INFO - telegram_archive.telegram_backup -   \u{2192} Filling gap (size 7)",
            &format!(
                "ERROR - telegram_archive.telegram_backup -     Error filling gap (size 7): {}",
                Error::Interrupted
            ),
            "INFO - telegram_archive.telegram_backup -   \u{2192} Filling gap (size 3)",
            "INFO - telegram_archive.telegram_backup -     Recovered 2 messages",
            "INFO - telegram_archive.telegram_backup - Gap-fill complete with errors: 1 chats scanned, 2 gaps found, 2 messages recovered, 1 error(s)",
            "INFO - telegram_archive.telegram_backup - Stats recalculated after gap-fill recovery",
        ]
    );
    assert_eq!(
        (
            report.chats_scanned,
            report.chats_with_gaps,
            report.total_gaps,
            report.errors
        ),
        (1, 1, 2, 1)
    );
    // Only the second interval completed, but both committed batches survive.
    assert_eq!(report.total_recovered, 2);
    assert_eq!(f.ids(1).await, [1, 2, 3, 8, 9, 10, 11]);
    assert!(first.source.requests.lock().unwrap().is_empty());

    let retry = f.scan([(3, 8, page(&[4, 5, 6, 7], None))]);
    let report = retry.run(None).await.unwrap();
    assert_eq!(
        (report.total_gaps, report.total_recovered, report.errors),
        (1, 4, 0)
    );
    assert_eq!(f.ids(1).await, (1..=11).collect::<Vec<_>>());
    assert_eq!(f.ids(2).await, [2, 3, 4, 5, 6, 7, 9, 10]);
    let status:(i64,i64,i64,i64)=sqlx::query_as(
        "SELECT last_message_id,message_count,full_sync_cursor,last_synced_message_id FROM sync_status JOIN chats ON chats.id=sync_status.chat_id AND chats.account_id=sync_status.account_id"
    ).fetch_one(f.pool()).await.unwrap();
    assert_eq!(status, (73, 44, 5, 73));
    let cache: String = sqlx::query_scalar("SELECT value FROM metadata WHERE key='cached_stats'")
        .fetch_one(f.pool())
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&cache).unwrap()["messages"],
        19
    );
    assert!(f.scan([]).run(None).await.unwrap().details.is_empty());
}

#[tokio::test]
async fn failed_transaction_rolls_back_a_whole_batch_and_leaves_retryable_interval() {
    let f = Fixture::new(&[1, 6]).await;
    sqlx::raw_sql("CREATE TRIGGER fail_insert BEFORE INSERT ON messages WHEN NEW.id=5 BEGIN SELECT RAISE(ABORT,'interrupted'); END;")
        .execute(f.pool()).await.unwrap();
    let report = f
        .scan([(1, 6, page(&[2, 3, 4, 5], None))])
        .run(None)
        .await
        .unwrap();
    assert_eq!((report.total_recovered, report.errors), (0, 1));
    assert_eq!(f.ids(1).await, [1, 2, 3, 6]);
    sqlx::query("DROP TRIGGER fail_insert")
        .execute(f.pool())
        .await
        .unwrap();
    let retry = f
        .scan([(3, 6, page(&[4, 5], None))])
        .run(None)
        .await
        .unwrap();
    assert_eq!((retry.total_recovered, retry.errors), (2, 0));
    assert_eq!(f.ids(1).await, [1, 2, 3, 4, 5, 6]);
}

/// Each error that the summary counts has its line of 9.x
/// (telegram_backup.py:3624, :3633, :3656 and :3674).
#[tokio::test]
async fn every_counted_error_of_a_gap_fill_is_one_line() {
    let f = Fixture::new(&[1, 8]).await;
    f.seed(1, 19, &[1]).await;
    f.seed(1, 20, &[-100]).await;
    f.seed(1, 21, &[]).await;
    // An id that is no number: chat 20 has it after another id, chat 21 alone.
    for chat in [20, 21] {
        sqlx::query("INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES(1,$1,'x',CURRENT_TIMESTAMP,0,1)")
            .bind(chat)
            .execute(f.pool())
            .await
            .unwrap();
    }
    let log = ta_say::capture();
    let scan = f.scan([(1, 8, Err(Error::Client.into()))]);
    let report = scan.run(None).await.unwrap();
    let mut lines = log.take();
    lines.retain(|line| !line.starts_with("INFO "));
    lines.sort();
    let expected = [
        "ERROR - telegram_archive.telegram_backup -     Error filling gap (size 7): client request failed",
        "ERROR - telegram_archive.telegram_backup - Gap-fill: failed to detect gaps for chat: archive database operation failed",
        "ERROR - telegram_archive.telegram_backup - Gap-fill: failed to get entity for chat: Telegram connection interrupted",
        "WARNING - telegram_archive.telegram_backup - Gap-fill: could not probe the leading range: archive database operation failed",
    ];
    assert_eq!(lines, expected);
    assert_eq!(report.errors, expected.len());
}

/// The gap fill names a forward by the same rule as the backup.
#[tokio::test]
async fn a_recovered_forward_takes_only_a_name_that_its_account_knows() {
    let f = Fixture::new(&[1, 5]).await;
    f.seed(1, 21, &[]).await;
    f.seed(2, 23, &[]).await;
    sqlx::raw_sql(
        "UPDATE chats SET first_name='Own Contact' WHERE id=21;
         UPDATE chats SET first_name='Foreign' WHERE id=23;
         INSERT INTO users(id,first_name,is_bot) VALUES(21,'Shared',0),(22,'Shared',0),(23,'Shared',0);",
    )
    .execute(f.pool())
    .await
    .unwrap();
    let forward = |id, user| {
        let mut header = t::MessageFwdHeader::from_bytes(&[0; 8]).unwrap();
        header.from_id = Some(PeerId::user(user).unwrap().into());
        let mut m = message(id);
        m.fwd_from = Some(header.into());
        m.into()
    };
    let mut found = page(&[], None).unwrap();
    found.messages = vec![forward(2, 21), forward(3, 22), forward(4, 23)];
    let mut scan = f.scan([(1, 5, Ok(found))]);
    scan.source.session = [(22, "Session Only".to_owned())].into();
    let report = scan.run(Some(CHAT)).await.unwrap();
    assert_eq!((report.total_recovered, report.errors), (3, 0));
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT raw_data FROM messages WHERE account_id=1 AND id BETWEEN 2 AND 4 ORDER BY id",
    )
    .fetch_all(f.pool())
    .await
    .unwrap();
    let names: Vec<_> = rows
        .iter()
        .map(|raw| {
            serde_json::from_str::<serde_json::Value>(raw).unwrap()["forward_from_name"].take()
        })
        .collect();
    assert_eq!(
        serde_json::json!(names),
        serde_json::json!(["Own Contact", "Session Only", null])
    );
}

#[tokio::test]
async fn strict_threshold_and_leading_holes_are_report_only() {
    let mut f = Fixture::new(&[5, 8]).await;
    f.config.gap_threshold = 3;
    f.seed(1, 20, &[4, 7]).await;
    let log = ta_say::capture();
    let report = f.scan([]).run(None).await.unwrap();
    assert_eq!(
        log.take().last().unwrap(),
        "INFO - telegram_archive.telegram_backup - Gap-fill complete: 2 chats scanned, 0 gaps found, 0 messages recovered; 1 chat(s) have history missing before their earliest archived message (reported only, never auto-fetched)"
    );
    assert_eq!(
        (
            report.chats_scanned,
            report.chats_with_leading_holes,
            report.total_gaps
        ),
        (2, 1, 0)
    );
    assert_eq!(report.details.len(), 1);
    assert_eq!(report.details[0].leading_hole_before_id, Some(5));
    let mut out = vec![];
    report.print(&mut out, &mut vec![]).unwrap();
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains("reported only"));
    assert!(out.contains("Fixture (ID 17): 0 gaps, 0 recovered, ~4 ids missing before id 5"));
    let mut multi = Summary::default();
    multi.add_account(report);
    assert_eq!(
        (multi.chats_with_leading_holes, multi.details.len()),
        (0, 1)
    );
    let cached: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM metadata WHERE key='cached_stats'")
        .fetch_one(f.pool())
        .await
        .unwrap();
    assert_eq!(cached, 0);
}

#[tokio::test]
async fn stored_bot_facts_and_exclusions_apply_only_to_automatic_selection() {
    let mut f = Fixture::new(&[1, 2]).await;
    f.config = Config::from_map([("CHAT_TYPES", "bots"), ("EXCLUDE_CHAT_IDS", "21")]).unwrap();
    for i in 18..=21 {
        f.seed(1, i, &[1]).await;
    }
    f.seed(1, 22, &[]).await;
    f.seed(2, 22, &[1]).await;
    sqlx::query("INSERT INTO users(id,is_bot) VALUES(18,1),(19,1),(20,1),(21,1),(22,1)")
        .execute(f.pool())
        .await
        .unwrap();
    let scan = f.scan([]);
    assert_eq!(scan.chats(Some(0)).await.unwrap(), [0]);
    let report = scan.run(None).await.unwrap();
    assert_eq!(*scan.source.resolved.lock().unwrap(), [18, 19, 20]);
    assert_eq!((report.chats_scanned, report.errors), (3, 1));
    assert_eq!(scan.run(Some(21)).await.unwrap().chats_scanned, 1);
    assert_eq!(*scan.source.resolved.lock().unwrap(), [18, 19, 20, 21]);
}

#[tokio::test]
async fn gap_exclusions_warn_only_when_the_exclusion_applies() {
    const CHILD: &str = "TA_TEST_GAP_EXCLUSION_WARNING";
    if std::env::var_os(CHILD).is_some() {
        let mut f = Fixture::new(&[1, 5]).await;
        for whitelist in ["", "17"] {
            f.config =
                Config::from_map([("CHAT_IDS", whitelist), ("GLOBAL_EXCLUDE_CHAT_IDS", "17")])
                    .unwrap();
            assert_eq!(f.scan([]).chats(Some(CHAT)).await.unwrap(), [CHAT]);
        }
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "gaps::tests::gap_exclusions_warn_only_when_the_exclusion_applies",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert_eq!(
        err.matches("The requested chat is in an exclude list")
            .count(),
        1,
        "{err}"
    );
}

#[path = "../../../../ci/capture_exclusions.rs"]
mod capture_exclusions;

async fn gap_exclusions(db: Database) {
    db.migrate().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let archive = Archive::open(db.clone(), dir.path().to_owned(), OWNER, 1, "fixture")
        .await
        .unwrap();
    capture_exclusions::seed(&db).await;
    for (cfg, chat, expected, label) in capture_exclusions::cases() {
        let scan = Scan {
            db: &db,
            archive: &archive,
            config: cfg.for_account(1).unwrap(),
            owner: OWNER,
            source: Fake::default(),
        };
        assert_eq!(
            scan.chats(None).await.unwrap().contains(&chat),
            expected,
            "gap-fill: {label}"
        );
        assert_eq!(scan.chats(Some(chat)).await.unwrap(), [chat]);
    }
}

#[tokio::test]
async fn gap_exclusions_sqlite() {
    gap_exclusions(Database::connect("sqlite::memory:").await.unwrap()).await;
}

#[tokio::test]
#[ignore = "needs the isolated integration cluster"]
async fn gap_exclusions_postgres() {
    let socket = std::env::var("TA_LISTENER_TEST_SOCKET").unwrap();
    let url = format!("postgresql://fixture@localhost/gap_exclusions?host={socket}");
    gap_exclusions(Database::connect(&url).await.unwrap()).await;
}

#[tokio::test]
async fn gap_exclusions_skip_automatic_recovery_but_allow_an_explicit_request() {
    let mut f = Fixture::new(&[1, 5]).await;
    f.config =
        Config::from_map([("GAP_THRESHOLD", "1"), ("PRIVATE_EXCLUDE_CHAT_IDS", "-17")]).unwrap();
    let scan = f.scan([(1, 5, page(&[2, 3, 4], None))]);
    assert_eq!(scan.run(None).await.unwrap().chats_scanned, 0);
    assert!(scan.source.resolved.lock().unwrap().is_empty());
    assert_eq!(f.ids(1).await, [1, 5]);
    assert_eq!(scan.run(Some(CHAT)).await.unwrap().total_recovered, 3);
    assert_eq!(f.ids(1).await, [1, 2, 3, 4, 5]);
}

#[tokio::test]
async fn skips_excluded_topics_and_bad_rows_but_flushes_good_tail() {
    let f = Fixture::new(&[1, 7]).await;
    let mut wrong = message(2);
    wrong.peer_id = PeerId::user(99).unwrap().into();
    let mut excluded = message(3);
    let mut reply = t::MessageReplyHeader::from_bytes(&[0; 4]).unwrap();
    reply.forum_topic = true;
    reply.reply_to_top_id = Some(8);
    excluded.reply_to = Some(reply.clone().into());
    let mut included = message(5);
    reply.reply_to_top_id = Some(9);
    included.reply_to = Some(reply.into());
    included.edit_hide = true;
    let mut data = page(&[], None).unwrap();
    data.messages = vec![wrong.into(), excluded.into(), included.into()];
    let report = f
        .scan([(1, 7, page(&[], Some(1)))])
        .run(None)
        .await
        .unwrap();
    assert_eq!(report.errors, 1);
    let log = ta_say::capture();
    let report = f.scan([(1, 7, Ok(data))]).run(None).await.unwrap();
    let said = log.take();
    let line = "WARNING - telegram_archive.telegram_backup -     \u{2192} 1 message(s) in this gap could not be processed";
    assert!(said.iter().any(|l| l == line), "{said:?}");
    assert_eq!(
        (
            report.total_recovered,
            report.skipped_messages,
            report.errors
        ),
        (1, 1, 0)
    );
    assert_eq!(f.ids(1).await, [1, 5, 7]);
    let row: (String, String, i64, i32) = sqlx::query_as(
        "SELECT text,sender_name,reply_to_top_id,edit_hide FROM messages WHERE id=5",
    )
    .fetch_one(f.pool())
    .await
    .unwrap();
    assert_eq!(row, ("recovered 5".into(), "Fixture".into(), 9, 1));
}

/// Message `id` with three-byte document 89 + `id`.
fn document(id: i32) -> t::Message {
    let mut item = message(id);
    item.media = Some(
        t::MessageMediaDocument {
            nopremium: false,
            spoiler: false,
            video: false,
            round: false,
            voice: false,
            document: Some(
                t::Document {
                    id: 89 + i64::from(id),
                    access_hash: 0,
                    file_reference: vec![],
                    date: 1,
                    mime_type: "application/pdf".into(),
                    size: 3,
                    thumbs: None,
                    video_thumbs: None,
                    dc_id: 1,
                    attributes: vec![
                        t::DocumentAttributeFilename {
                            file_name: "fixture.pdf".into(),
                        }
                        .into(),
                    ],
                }
                .into(),
            ),
            alt_documents: None,
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
        }
        .into(),
    );
    item
}

/// Message 2 with a three-byte document and four paid reactions.
fn document_with_reactions() -> t::Message {
    let mut item = document(2);
    item.reactions = Some(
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
                    count: 4,
                }
                .into(),
            ],
        }
        .into(),
    );
    item
}

#[tokio::test]
async fn sparse_pages_preserve_document_and_reaction_snapshot() {
    let f = Fixture::new(&[1, 9]).await;
    let item = document_with_reactions();
    let mut first = page(&[], Some(2)).unwrap();
    first.messages.push(item.into());
    let report = f
        .scan([
            (1, 9, Ok(first)),
            (2, 9, page(&[], Some(6))),
            (6, 9, page(&[8], None)),
        ])
        .run(None)
        .await
        .unwrap();
    assert_eq!((report.total_recovered, report.errors), (2, 0));
    let document: String = sqlx::query_scalar(
        "SELECT file_path FROM media WHERE account_id=1 AND chat_id=17 AND message_id=2",
    )
    .fetch_one(f.pool())
    .await
    .unwrap();
    assert_eq!(std::fs::read(document).unwrap(), b"pdf");
    let counts: (String, i32, String) = sqlx::query_as("SELECT emoji,count,source FROM reaction_history WHERE account_id=1 AND chat_id=17 AND message_id=2")
        .fetch_one(f.pool()).await.unwrap();
    assert_eq!(counts, ("paid".into(), 4, "backup".into()));
}

// 9.x 845b5bbe: the page's reactions carry the time the page arrived, not
// the time its attachments finished. A listener confirmation newer than the
// page, committed during the download, wins.
#[tokio::test]
async fn page_receipt_time_is_taken_before_media_downloads() {
    let arrived = page(&[], None).unwrap().received;
    let scan = async |confirmation: Option<String>| {
        let f = Fixture::new(&[1, 9]).await;
        let mut first = page(&[], Some(2)).unwrap();
        first.messages.push(document_with_reactions().into());
        let mut scan = f.scan([
            (1, 9, Ok(first)),
            (2, 9, page(&[], Some(6))),
            (6, 9, page(&[8], None)),
        ]);
        scan.source.confirmation = Mutex::new(confirmation.map(|value| {
            (
                f.pool().clone(),
                "reaction_observed_us:1:17:2".to_string(),
                value,
            )
        }));
        let report = scan.run(None).await.unwrap();
        assert_eq!((report.total_recovered, report.errors), (2, 0));
        drop(scan);
        f
    };
    let f = scan(None).await;
    let stamped: (i32, chrono::NaiveDateTime) = sqlx::query_as(
        "SELECT count,observed_at FROM reaction_history WHERE account_id=1 AND chat_id=17 AND message_id=2",
    )
    .fetch_one(f.pool())
    .await
    .unwrap();
    assert_eq!(stamped, (4, arrived));
    let newer = (arrived + chrono::TimeDelta::seconds(1))
        .and_utc()
        .timestamp_micros()
        .to_string();
    let f = scan(Some(newer.clone())).await;
    let left: (i64, i64, String) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM reaction_history WHERE account_id=1 AND chat_id=17),
         (SELECT COUNT(*) FROM reactions WHERE account_id=1 AND chat_id=17),
         (SELECT value FROM metadata WHERE key='reaction_observed_us:1:17:2')",
    )
    .fetch_one(f.pool())
    .await
    .unwrap();
    assert_eq!(left, (0, 0, newer));
}

// A FloodWait from a media refresh reaches the gap fill as Error::Interrupted
// (ta-capture gap_transfer). It ends the range as a FloodWait on its history
// page does (9x-port-ledger row 16): the next attachment in the range is
// never requested, the range counts one error, and the scan goes on to the
// next range. The control is any other download failure: it costs only the
// file, so the next attachment is still requested and both rows commit.
#[tokio::test]
async fn a_flood_wait_in_a_media_refresh_ends_the_range() {
    for (error, flood) in [(Error::Interrupted, true), (Error::Client, false)] {
        let f = Fixture::new(&[1, 5, 8]).await;
        let mut first = page(&[], None).unwrap();
        first.messages.push(document(2).into());
        first.messages.push(document(3).into());
        let mut scan = f.scan([(1, 5, Ok(first)), (5, 8, page(&[6], None))]);
        scan.source.download_errors = Mutex::new([error].into());
        let report = scan.run(None).await.unwrap();
        assert!(scan.source.requests.lock().unwrap().is_empty());
        let asked = scan.source.downloads.lock().unwrap().clone();
        let media: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT message_id,downloaded FROM media WHERE account_id=1 AND chat_id=17 ORDER BY message_id",
        )
        .fetch_all(f.pool())
        .await
        .unwrap();
        if flood {
            assert_eq!(asked, [2]);
            assert_eq!((report.total_recovered, report.errors), (1, 1));
            assert_eq!(f.ids(1).await, [1, 5, 6, 8]);
            assert!(media.is_empty(), "{media:?}");
        } else {
            assert_eq!(asked, [2, 3]);
            assert_eq!((report.total_recovered, report.errors), (3, 0));
            assert_eq!(f.ids(1).await, [1, 2, 3, 5, 6, 8]);
            assert_eq!(media, [(2, 0), (3, 1)]);
        }
    }
}

/// A chat that cannot be read says why, without its id.
#[tokio::test]
async fn a_chat_the_scan_cannot_read_is_logged() {
    let f = Fixture::new(&[1]).await;
    f.seed(1, 18, &[1]).await;
    f.seed(1, 19, &[1]).await;
    let log = ta_say::capture();
    f.scan([]).run(None).await.unwrap();
    let said = log.take();
    for expected in [
        "WARNING - telegram_archive.telegram_backup - Gap-fill: skipping chat (no access): Telegram RPC 400: CHANNEL_PRIVATE"
            .to_owned(),
        format!(
            "ERROR - telegram_archive.telegram_backup - Gap-fill: failed to get entity for chat: {}",
            ta_capture::reason(&ta_telegram::Error::Disconnected)
        ),
    ] {
        let count = said.iter().filter(|l| **l == expected).count();
        assert_eq!(count, 1, "{expected}: {said:?}");
    }
}

/// A damaged row and a failed refresh of the totals are named, and the scan
/// goes on.
#[tokio::test]
async fn a_gap_fill_names_what_the_archive_refuses() {
    let f = Fixture::new(&[1, 3]).await;
    f.seed(1, 20, &[-100]).await;
    f.seed(1, 21, &[]).await;
    // An id that is not a number: the first chat has it after another id, the
    // second has no other.
    for chat in [20, 21] {
        sqlx::query("INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES(1,$1,'x',CURRENT_TIMESTAMP,0,1)")
            .bind(chat).execute(f.pool()).await.unwrap();
    }
    sqlx::raw_sql("CREATE TRIGGER keep_totals BEFORE INSERT ON metadata WHEN NEW.key='cached_stats' BEGIN SELECT RAISE(ABORT,'refused'); END;")
        .execute(f.pool()).await.unwrap();
    let log = ta_say::capture();
    let report = f.scan([(1, 3, page(&[2], None))]).run(None).await.unwrap();
    assert_eq!((report.total_recovered, report.errors), (1, 2));
    let said = log.take();
    for start in [
        "ERROR - telegram_archive.telegram_backup - Gap-fill: failed to detect gaps for chat: ",
        "WARNING - telegram_archive.telegram_backup - Gap-fill: could not probe the leading range: ",
        "WARNING - telegram_archive.telegram_backup - Failed to recalculate stats after gap-fill: archive database operation failed",
    ] {
        let count = said.iter().filter(|l| l.starts_with(start)).count();
        assert_eq!(count, 1, "{start}: {said:?}");
    }
}

// A rejected session ends the scan at once, as it ends the sweep: the next
// range is never requested and the caller reports a sign-in problem. Before,
// each range and chat counted one error and the scan kept asking Telegram.
#[tokio::test]
async fn a_rejected_session_stops_the_scan_and_asks_nothing_more() {
    let f = Fixture::new(&[1, 8, 11]).await;
    let scan = f.scan([(1, 8, Err(Error::Unauthorized.into()))]);
    assert!(matches!(scan.run(None).await, Err(Error::Unauthorized)));
    assert!(scan.source.requests.lock().unwrap().is_empty());
    assert_eq!(f.ids(1).await, [1, 8, 11]);
}

// Ranges recovered before the session is rejected are committed, so the
// viewer's cached totals are refreshed for them before the scan reports the
// sign-in problem, as 9.14.2 refreshes them after every recovery.
#[tokio::test]
async fn a_rejected_session_still_refreshes_totals_for_what_it_recovered() {
    let f = Fixture::new(&[1, 8, 11]).await;
    let scan = f.scan([
        (1, 8, page(&[2, 3, 4, 5, 6, 7], None)),
        (8, 11, Err(Error::Unauthorized.into())),
    ]);
    assert!(matches!(scan.run(None).await, Err(Error::Unauthorized)));
    assert_eq!(f.ids(1).await, [1, 2, 3, 4, 5, 6, 7, 8, 11]);
    let cache: String = sqlx::query_scalar("SELECT value FROM metadata WHERE key='cached_stats'")
        .fetch_one(f.pool())
        .await
        .expect("cached totals were not refreshed after the recovery");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&cache).unwrap()["messages"],
        9
    );
}

// Only a rejected session stops the scan. Every other Telegram error costs
// the chat or range it hit, as in 9.14.2.
#[test]
fn only_auth_errors_read_as_a_rejected_session() {
    use ta_telegram::Error::{CodeExpired, Stopped, Unauthorized};
    for (error, signed_out) in [(Unauthorized, true), (CodeExpired, true), (Stopped, false)] {
        let error = Error::from(Fault::from(error));
        assert_eq!(matches!(error, Error::Unauthorized), signed_out);
        assert_eq!(matches!(error, Error::Client), !signed_out);
    }
}

/// A range that Telegram refuses names the code, and a skipped message is
/// said once, not again at the end.
#[tokio::test]
async fn a_failed_range_names_the_code_of_telegram() {
    let f = Fixture::new(&[1, 8]).await;
    let refused = ta_telegram::Error::Rpc {
        code: 400,
        name: "MSG_ID_INVALID".into(),
        value: None,
    };
    let scan = f.scan([(1, 8, Err(refused.into()))]);
    let log = ta_say::capture();
    let mut report = scan.run(None).await.unwrap();
    let line = "ERROR - telegram_archive.telegram_backup -     Error filling gap (size 7): Telegram RPC 400: MSG_ID_INVALID";
    assert_eq!(log.take().iter().filter(|l| *l == line).count(), 1);
    report.skipped_messages = 1;
    let (mut out, mut err) = (Vec::new(), Vec::new());
    report.print(&mut out, &mut err).unwrap();
    assert!(err.is_empty() && log.take().is_empty());
}

mod parity_1029 {
    use super::*;
    use chrono::NaiveDateTime;
    use serde_json::Value;
    use std::collections::{BTreeMap, HashMap};
    use ta_backup::{Client, Document, Folder, HistoryMetadata, Message, SenderProfile, User};

    const GROUP_BARE: i64 = 1234567890;
    const GROUP: i64 = -1_001_234_567_890;
    const FWD_CHAN_BARE: i64 = 555001;
    const FWD_CHAN: i64 = -1_000_000_555_001;
    const FWD_USER: i64 = 555002;
    const SENDER_USER: i64 = 123456789;
    const EXISTING_USER: i64 = 123456790;
    const NO_PROFILE_USER: i64 = 999;
    const BASE_TS: i32 = 1_735_689_600;

    fn peer_group() -> e::Peer {
        e::Peer::from(PeerId::channel(GROUP_BARE).unwrap())
    }

    fn base_msg(id: i32, text: &str) -> t::Message {
        let mut bytes = vec![0; 8];
        bytes.extend(id.to_bytes());
        bytes.extend(peer_group().to_bytes());
        bytes.extend((BASE_TS + id).to_bytes());
        bytes.extend(text.to_string().to_bytes());
        let mut m = t::Message::from_bytes(&bytes).unwrap();
        m.from_id = Some(e::Peer::from(PeerId::user(SENDER_USER).unwrap()));
        m
    }

    fn label(s: &str) -> e::TextWithEntities {
        t::TextWithEntities {
            text: s.into(),
            entities: vec![],
        }
        .into()
    }

    fn synthetic_names() -> ta_capture::Names {
        HashMap::from([
            (GROUP, "Test Group".to_string()),
            (FWD_CHAN, "Test Channel".to_string()),
            (FWD_USER, "Forward User".to_string()),
            (SENDER_USER, "Test User".to_string()),
            (EXISTING_USER, "Keep Me".to_string()),
        ])
    }

    fn synthetic_profiles() -> HashMap<i64, SenderProfile> {
        HashMap::from([
            (
                SENDER_USER,
                SenderProfile {
                    first: Some("Test".into()),
                    last: Some("User".into()),
                    username: Some("testuser".into()),
                    phone: Some("+10000000001".into()),
                    bot: false,
                    deleted: false,
                    partial: false,
                },
            ),
            (
                EXISTING_USER,
                SenderProfile {
                    first: None,
                    last: None,
                    username: None,
                    phone: None,
                    bot: false,
                    deleted: true,
                    partial: false,
                },
            ),
        ])
    }

    fn rich_tree(text: &str, part: bool) -> e::RichMessage {
        t::RichMessage {
            rtl: false,
            part,
            photos: vec![],
            documents: vec![],
            blocks: vec![
                t::PageBlockParagraph {
                    text: t::TextPlain { text: text.into() }.into(),
                }
                .into(),
            ],
        }
        .into()
    }

    fn synthetic_messages() -> Vec<(&'static str, e::Message)> {
        // 2: forward from a channel
        let mut m2 = base_msg(2, "from channel");
        let mut fwd2 = t::MessageFwdHeader::from_bytes(&[0; 8]).unwrap();
        fwd2.from_id = Some(e::Peer::from(PeerId::channel(FWD_CHAN_BARE).unwrap()));
        fwd2.channel_post = Some(42);
        m2.fwd_from = Some(fwd2.into());

        // 3: forward from a user
        let mut m3 = base_msg(3, "from user");
        let mut fwd3 = t::MessageFwdHeader::from_bytes(&[0; 8]).unwrap();
        fwd3.from_id = Some(e::Peer::from(PeerId::user(FWD_USER).unwrap()));
        m3.fwd_from = Some(fwd3.into());

        // 4: forward with a hidden name
        let mut m4 = base_msg(4, "from hidden");
        let mut fwd4 = t::MessageFwdHeader::from_bytes(&[0; 8]).unwrap();
        fwd4.from_name = Some("Hidden Sender".into());
        m4.fwd_from = Some(fwd4.into());

        // 5: formatting (bold + text_url + custom_emoji)
        let mut m5 = base_msg(5, "hello bold link *");
        m5.entities = Some(vec![
            t::MessageEntityBold {
                offset: 6,
                length: 4,
            }
            .into(),
            t::MessageEntityTextUrl {
                offset: 11,
                length: 4,
                url: "https://example.test".into(),
            }
            .into(),
            t::MessageEntityCustomEmoji {
                offset: 16,
                length: 1,
                document_id: 777001,
            }
            .into(),
        ]);

        // 6: buttons (rich_message with TextButton)
        let mut m6 = base_msg(6, "");
        let btn = t::TextButton {
            text: t::TextPlain {
                text: "Open".into(),
            }
            .into(),
            r#type: t::InlineButtonTypeCopy {
                copy_text: "copied".into(),
            }
            .into(),
            style: None,
        };
        m6.rich_message = Some(
            t::RichMessage {
                rtl: false,
                part: false,
                photos: vec![],
                documents: vec![],
                blocks: vec![
                    t::PageBlockParagraph {
                        text: t::TextConcat {
                            texts: vec![
                                t::TextBold {
                                    text: t::TextPlain {
                                        text: "Tap ".into(),
                                    }
                                    .into(),
                                }
                                .into(),
                                btn.into(),
                            ],
                        }
                        .into(),
                    }
                    .into(),
                ],
            }
            .into(),
        );

        // 7: poll
        let mut m7 = base_msg(7, "");
        m7.media = Some(
            t::MessageMediaPoll {
                poll: t::Poll {
                    id: 901,
                    closed: false,
                    public_voters: false,
                    multiple_choice: false,
                    quiz: false,
                    open_answers: false,
                    revoting_disabled: false,
                    shuffle_answers: false,
                    hide_results_until_close: false,
                    creator: false,
                    subscribers_only: false,
                    question: label("Pick one"),
                    answers: vec![
                        t::PollAnswer {
                            text: label("Alpha"),
                            option: vec![0],
                            media: None,
                            added_by: None,
                            date: None,
                        }
                        .into(),
                        t::PollAnswer {
                            text: label("Beta"),
                            option: vec![1],
                            media: None,
                            added_by: None,
                            date: None,
                        }
                        .into(),
                    ],
                    close_period: None,
                    close_date: None,
                    countries_iso2: None,
                    hash: 0,
                }
                .into(),
                results: t::PollResults {
                    min: false,
                    has_unread_votes: false,
                    can_view_stats: false,
                    results: None,
                    total_voters: Some(3),
                    recent_voters: None,
                    solution: None,
                    solution_entities: None,
                    solution_media: None,
                }
                .into(),
                attached_media: None,
            }
            .into(),
        );

        // 8: location
        let mut m8 = base_msg(8, "");
        m8.media = Some(
            t::MessageMediaGeo {
                geo: t::GeoPoint {
                    lat: 40.4168,
                    long: -3.7038,
                    access_hash: 1,
                    accuracy_radius: Some(10),
                }
                .into(),
            }
            .into(),
        );

        // 9: contact
        let mut m9 = base_msg(9, "");
        m9.media = Some(
            t::MessageMediaContact {
                phone_number: "+10000000000".into(),
                first_name: "Test".into(),
                last_name: "Contact".into(),
                vcard: String::new(),
                user_id: 555003,
            }
            .into(),
        );

        // 10: photo
        let mut m10 = base_msg(10, "a photo");
        m10.media = Some(
            t::MessageMediaPhoto {
                spoiler: false,
                live_photo: false,
                ttl_seconds: None,
                video: None,
                photo: Some(
                    t::Photo {
                        id: 9001,
                        has_stickers: false,
                        access_hash: 0,
                        file_reference: vec![],
                        date: BASE_TS + 10,
                        sizes: vec![
                            t::PhotoSize {
                                r#type: "x".into(),
                                w: 640,
                                h: 480,
                                size: 4,
                            }
                            .into(),
                        ],
                        video_sizes: None,
                        dc_id: 2,
                    }
                    .into(),
                ),
            }
            .into(),
        );

        // 11: document
        let mut m11 = base_msg(11, "a doc");
        m11.media = Some(
            t::MessageMediaDocument {
                nopremium: false,
                spoiler: false,
                video: false,
                round: false,
                voice: false,
                document: Some(
                    t::Document {
                        id: 9002,
                        access_hash: 0,
                        file_reference: vec![],
                        date: BASE_TS + 11,
                        mime_type: "application/pdf".into(),
                        size: 4,
                        thumbs: None,
                        video_thumbs: None,
                        dc_id: 2,
                        attributes: vec![
                            t::DocumentAttributeFilename {
                                file_name: "report.pdf".into(),
                            }
                            .into(),
                        ],
                    }
                    .into(),
                ),
                alt_documents: None,
                video_cover: None,
                video_timestamp: None,
                ttl_seconds: None,
            }
            .into(),
        );

        // 12: service message
        let m12 = t::MessageService {
            out: false,
            mentioned: false,
            media_unread: false,
            reactions_are_possible: false,
            silent: false,
            post: false,
            legacy: false,
            id: 12,
            from_id: Some(e::Peer::from(PeerId::user(SENDER_USER).unwrap())),
            peer_id: peer_group(),
            saved_peer_id: None,
            reply_to: None,
            date: BASE_TS + 12,
            action: t::MessageActionChatEditTitle {
                title: "Renamed Group".into(),
            }
            .into(),
            reactions: None,
            ttl_period: None,
        };

        // 13: reply with a quote
        let mut m13 = base_msg(13, "my reply");
        let mut r13 = t::MessageReplyHeader::from_bytes(&[0; 4]).unwrap();
        r13.reply_to_msg_id = Some(2);
        r13.quote_text = Some("quoted excerpt".into());
        m13.reply_to = Some(r13.into());

        // 14: topic message
        let mut m14 = base_msg(14, "in topic");
        let mut r14 = t::MessageReplyHeader::from_bytes(&[0; 4]).unwrap();
        r14.forum_topic = true;
        r14.reply_to_msg_id = Some(100);
        r14.reply_to_top_id = Some(100);
        m14.reply_to = Some(r14.into());

        // 15: edited (visible)
        let mut m15 = base_msg(15, "edited text");
        m15.edit_date = Some(BASE_TS + 500);
        m15.edit_hide = false;
        m15.entities = Some(vec![
            t::MessageEntityItalic {
                offset: 0,
                length: 6,
            }
            .into(),
        ]);

        // 16: pinned (with edit_hide=true)
        let mut m16 = base_msg(16, "pinned notice");
        m16.pinned = true;
        m16.edit_date = Some(BASE_TS + 510);
        m16.edit_hide = true;

        // 17: outgoing anonymous admin (out=true, from_id=None -> sender_id=GROUP != OWNER)
        let mut m17 = base_msg(17, "outgoing as group");
        m17.from_id = None;
        m17.out = true;
        m17.post_author = Some("Admin Sig".into());

        // 18: oversize document (MAX_MEDIA_SIZE_MB=1 -> size 2 MiB -> skip_reason="oversize")
        let mut m18 = base_msg(18, "too big");
        m18.media = Some(
            t::MessageMediaDocument {
                nopremium: false,
                spoiler: false,
                video: false,
                round: false,
                voice: false,
                document: Some(
                    t::Document {
                        id: 9003,
                        access_hash: 0,
                        file_reference: vec![],
                        date: BASE_TS + 18,
                        mime_type: "application/pdf".into(),
                        size: 2 * 1024 * 1024,
                        thumbs: None,
                        video_thumbs: None,
                        dc_id: 2,
                        attributes: vec![
                            t::DocumentAttributeFilename {
                                file_name: "huge.pdf".into(),
                            }
                            .into(),
                        ],
                    }
                    .into(),
                ),
                alt_documents: None,
                video_cover: None,
                video_timestamp: None,
                ttl_seconds: None,
            }
            .into(),
        );

        // 19: filtered media (video excluded by DOWNLOAD_MEDIA_TYPES)
        let mut m19 = base_msg(19, "filtered video");
        m19.media = Some(
            t::MessageMediaDocument {
                nopremium: false,
                spoiler: false,
                video: true,
                round: false,
                voice: false,
                document: Some(
                    t::Document {
                        id: 9004,
                        access_hash: 0,
                        file_reference: vec![],
                        date: BASE_TS + 19,
                        mime_type: "video/mp4".into(),
                        size: 4,
                        thumbs: None,
                        video_thumbs: None,
                        dc_id: 2,
                        attributes: vec![
                            t::DocumentAttributeVideo {
                                round_message: false,
                                supports_streaming: false,
                                nosound: false,
                                duration: 7.0,
                                w: 320,
                                h: 240,
                                preload_prefix_size: None,
                                video_start_ts: None,
                                video_codec: None,
                            }
                            .into(),
                        ],
                    }
                    .into(),
                ),
                alt_documents: None,
                video_cover: None,
                video_timestamp: None,
                ttl_seconds: None,
            }
            .into(),
        );

        // 20: cut-off rich message (part=true), completed by rich() fetch to "cut-off full text"
        let mut m20 = base_msg(20, "");
        m20.rich_message = Some(rich_tree("cut-off", true));

        // 21: reactions with min=true from EXISTING_USER (deleted/unnamed profile must not clear existing user fields)
        let mut m21 = base_msg(21, "with min reactions");
        m21.from_id = Some(e::Peer::from(PeerId::user(EXISTING_USER).unwrap()));
        m21.reactions = Some(
            t::MessageReactions {
                min: true,
                can_see_list: false,
                reactions_as_tags: false,
                recent_reactions: None,
                top_reactors: None,
                results: vec![
                    t::ReactionCount {
                        chosen_order: None,
                        reaction: e::Reaction::Paid,
                        count: 5,
                    }
                    .into(),
                ],
            }
            .into(),
        );

        vec![
            ("fwd_channel", m2.into()),
            ("fwd_user", m3.into()),
            ("fwd_hidden", m4.into()),
            ("formatting", m5.into()),
            ("buttons", m6.into()),
            ("poll", m7.into()),
            ("location", m8.into()),
            ("contact", m9.into()),
            ("photo", m10.into()),
            ("document", m11.into()),
            ("service", m12.into()),
            ("reply_quote", m13.into()),
            ("topic", m14.into()),
            ("edited", m15.into()),
            ("pinned", m16.into()),
            ("outgoing_anon", m17.into()),
            ("oversize_doc", m18.into()),
            ("filtered_video", m19.into()),
            ("rich_part", m20.into()),
            ("reactions_min_and_deleted_sender", m21.into()),
            ("sender_without_profile_existing_row", {
                let mut m22 = base_msg(22, "from existing user without profile");
                m22.from_id = Some(e::Peer::from(PeerId::user(NO_PROFILE_USER).unwrap()));
                m22.into()
            }),
        ]
    }

    struct GapSource {
        messages: Vec<e::Message>,
        names: ta_capture::Names,
        profiles: HashMap<i64, SenderProfile>,
        done: Mutex<bool>,
    }

    impl ta_assets::map::Source for GapSource {
        async fn dc(&self) -> ta_telegram::Result<i32> {
            Ok(3)
        }
        async fn chunk(
            &self,
            dc: i32,
            _: &t::InputWebFileGeoPointLocation,
            offset: i32,
        ) -> ta_telegram::Result<(i32, Vec<u8>)> {
            assert_eq!((dc, offset), (3, 0));
            Ok((4, vec![0xff, 0xd8, 0xff, 1]))
        }
    }

    impl Source for GapSource {
        async fn resolve(&self, chat: i64) -> std::result::Result<Entity, Fault> {
            Ok(Entity {
                peer: PeerId::from_bot_api_dialog_id(chat)
                    .unwrap()
                    .to_ambient_ref(),
                name: "Test Group".into(),
            })
        }
        async fn page(
            &self,
            _peer: PeerRef,
            _after: i32,
            _before: i32,
        ) -> std::result::Result<Page, Fault> {
            let mut done = self.done.lock().unwrap();
            if *done {
                return Ok(Page {
                    received: chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
                        .unwrap()
                        .naive_utc(),
                    messages: vec![],
                    names: self.names.clone(),
                    profiles: HashMap::new(),
                    next: None,
                });
            }
            *done = true;
            Ok(Page {
                received: chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
                    .unwrap()
                    .naive_utc(),
                messages: self.messages.clone(),
                names: self.names.clone(),
                profiles: self.profiles.clone(),
                next: None,
            })
        }
        async fn rich(&self, _: PeerRef, id: i32) -> ta_telegram::Result<Vec<e::Message>> {
            if id == 20 {
                let mut full = base_msg(20, "");
                full.rich_message = Some(rich_tree("cut-off full text", false));
                return Ok(vec![full.into()]);
            }
            Ok(vec![])
        }
        async fn download_to(
            &self,
            _peer: PeerRef,
            _id: i64,
            _file: &ta_capture::Attachment,
            _: &MediaConfig,
            path: &std::path::Path,
        ) -> Result<()> {
            std::fs::write(path, b"1234")?;
            Ok(())
        }
    }

    struct BackupClient {
        items: VecDeque<(Message, HistoryMetadata)>,
        current_meta: Option<HistoryMetadata>,
    }

    impl BackupClient {
        /// Runs the real `ta_capture::map_content` mapper (same mapper `TelegramClient` runs),
        /// not a hand-rolled test copy.
        fn from_tl(
            messages: &[e::Message],
            names: &ta_capture::Names,
            profiles: &HashMap<i64, SenderProfile>,
            config: &AccountScopedConfig<'_>,
            owner: i64,
        ) -> Self {
            let mut items = VecDeque::new();
            for raw in messages {
                let mut raw = raw.clone();
                if let e::Message::Message(m) = &mut raw
                    && m.id == 20
                {
                    m.rich_message = Some(rich_tree("cut-off full text", false));
                }
                let Some((mut mapped, mut meta)) =
                    ta_capture::map_content(raw, names, config, owner, GROUP).unwrap()
                else {
                    continue;
                };
                mapped.message.reactions.get_or_insert_default();
                meta.sender = profiles.get(&mapped.message.sender.id).cloned();
                items.push_back((mapped.message, meta));
            }
            Self {
                items,
                current_meta: None,
            }
        }
    }

    impl Client for BackupClient {
        fn shared_dialog(&self, peer: i64) -> Option<ta_backup::SharedDialog<'_>> {
            (peer == GROUP).then_some(ta_backup::SharedDialog {
                kind: ta_backup::SharedKind::Group,
                title: "Test Group",
                username: None,
                participants: None,
                forum: true,
            })
        }
        fn take_metadata(&mut self) -> Option<HistoryMetadata> {
            self.current_meta.take()
        }
        async fn dialogs(&mut self, archived: bool) -> Result<Vec<User>> {
            Ok(if archived {
                vec![]
            } else {
                vec![User {
                    id: GROUP,
                    first_name: "Test Group".into(),
                }]
            })
        }
        async fn topics(&mut self, _peer: i64) -> Result<Vec<ta_backup::ForumTopic>> {
            Ok(vec![])
        }
        async fn history(&mut self, _peer: i64, after: i64) -> Result<()> {
            self.items.retain(|(m, _)| m.id > after);
            Ok(())
        }
        async fn next_message(&mut self) -> Result<Option<Message>> {
            Ok(self.items.pop_front().map(|(m, meta)| {
                self.current_meta = Some(meta);
                m
            }))
        }
        fn history_observed_at(&self) -> NaiveDateTime {
            chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
                .unwrap()
                .naive_utc()
        }
        async fn download(&mut self, _: i64, _: i64, _: &Document) -> Result<Vec<u8>> {
            Ok(b"1234".to_vec())
        }
        async fn pinned(&mut self, _: i64, _: usize) -> Result<Vec<i64>> {
            Ok(vec![16])
        }
        async fn folders(&mut self) -> Result<Vec<Folder>> {
            Ok(vec![])
        }
    }

    type TableDump = BTreeMap<String, Vec<BTreeMap<String, Value>>>;

    /// Clock-time columns normalized one by one (null vs non-null is still preserved).
    const CLOCK_COLUMNS: &[&str] = &[
        "created_at",
        "updated_at",
        "download_date",
        "first_seen",
        "captured_at",
        "last_sync_date",
        "account_deleted_at",
    ];

    /// Sync counters and per-open chat ref normalized one by one.
    const SYNC_COUNTER_COLUMNS: &[&str] = &[
        "last_synced_message_id",
        "last_message_id",
        "message_count",
        "ref",
    ];

    /// Metadata keys whose values are wall-clock timestamps.
    const CLOCK_METADATA_KEYS: &[&str] = &["last_backup_time", "stats_calculated_at"];

    /// All tables that must exist and be compared whole-row between backup and gap-fill.
    const EXPECTED_TABLES: &[&str] = &[
        "messages",
        "media",
        "users",
        "custom_emoji",
        "reactions",
        "reaction_history",
        "message_versions",
        "message_snapshots",
        "media_versions",
        "chats",
        "sync_status",
        "metadata",
    ];

    async fn dump_all_tables(db: &Database, media_root: &std::path::Path) -> TableDump {
        // The rows are JSON text, which doubles the backslashes of a Windows path.
        let escaped = |p: &std::path::Path| {
            let json = serde_json::to_string(p.to_str().unwrap()).unwrap();
            json.trim_matches('"').to_owned()
        };
        let root = escaped(media_root);
        let canonical = media_root.canonicalize().ok().map(|p| escaped(&p));
        let normalize_root = |s: String| {
            let s = if let Some(ref c) = canonical {
                s.replace(c, "<media_root>")
            } else {
                s
            };
            s.replace(&root, "<media_root>")
        };
        let mut out = TableDump::new();
        match db {
            Database::Sqlite(p) => {
                let names: Vec<(String,)> = sqlx::query_as(
                    "SELECT name FROM sqlite_master \
                     WHERE type='table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE '%fts%' \
                     ORDER BY 1",
                )
                .fetch_all(p)
                .await
                .unwrap();
                for (table,) in names {
                    let cols: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                        "SELECT name FROM pragma_table_info('{table}')"
                    )))
                    .fetch_all(p)
                    .await
                    .unwrap();
                    let obj = cols
                        .iter()
                        .map(|(c,)| {
                            format!(
                                "'{c}',CASE WHEN typeof(\"{c}\")='blob' THEN hex(\"{c}\") ELSE \"{c}\" END"
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(",");
                    let rows: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                        "SELECT json_object({obj}) FROM \"{table}\""
                    )))
                    .fetch_all(p)
                    .await
                    .unwrap();
                    let parsed = rows
                        .into_iter()
                        .map(|(raw,)| serde_json::from_str(&normalize_root(raw)).unwrap())
                        .collect();
                    out.insert(table, parsed);
                }
            }
            Database::Postgres(p) => {
                let names: Vec<(String,)> = sqlx::query_as(
                    "SELECT table_name::text FROM information_schema.tables \
                     WHERE table_schema='public' AND table_type='BASE TABLE' ORDER BY 1",
                )
                .fetch_all(p)
                .await
                .unwrap();
                for (table,) in names {
                    let rows: Vec<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                        "SELECT row_to_json(x)::text FROM \"{table}\" x"
                    )))
                    .fetch_all(p)
                    .await
                    .unwrap();
                    let parsed = rows
                        .into_iter()
                        .map(|(raw,)| serde_json::from_str(&normalize_root(raw)).unwrap())
                        .collect();
                    out.insert(table, parsed);
                }
            }
        }
        for (table, rows) in &mut out {
            for row in rows.iter_mut() {
                for &col in CLOCK_COLUMNS {
                    if let Some(v) = row.get_mut(col)
                        && !v.is_null()
                    {
                        *v = Value::String("<clock>".into());
                    }
                }
                if matches!(table.as_str(), "chats" | "sync_status") {
                    for &col in SYNC_COUNTER_COLUMNS {
                        if let Some(v) = row.get_mut(col)
                            && !v.is_null()
                        {
                            *v = Value::String("<sync_counter>".into());
                        }
                    }
                }
                if table == "metadata"
                    && let Some(Value::String(key)) = row.get("key").cloned()
                {
                    if CLOCK_METADATA_KEYS.contains(&key.as_str()) {
                        if let Some(v) = row.get_mut("value") {
                            *v = Value::String("<clock>".into());
                        }
                    } else if key == "cached_stats"
                        && let Some(Value::String(raw_json)) = row.get("value").cloned()
                        && let Ok(parsed) = serde_json::from_str::<Value>(&raw_json)
                    {
                        row.insert("value".into(), parsed);
                    }
                }
                if matches!(table.as_str(), "reactions" | "reaction_history") {
                    row.remove("id");
                }
            }
            rows.sort_by_key(|r| serde_json::to_string(r).unwrap());
        }
        out
    }

    async fn seed_existing_users(db: &Database) {
        let sql = "INSERT INTO users(id,first_name,last_name,username,phone,is_bot) \
                   VALUES($1,$2,$3,$4,$5,0)";
        let rows = [
            (EXISTING_USER, "Keep", "Me", "keepme", "+10000000002"),
            (NO_PROFILE_USER, "Nine", "Kept", "nine", "+10000000008"),
        ];
        for (id, first, last, username, phone) in rows {
            match db {
                Database::Sqlite(p) => {
                    sqlx::query(sql)
                        .bind(id)
                        .bind(first)
                        .bind(last)
                        .bind(username)
                        .bind(phone)
                        .execute(p)
                        .await
                        .unwrap();
                }
                Database::Postgres(p) => {
                    sqlx::query(sql)
                        .bind(id)
                        .bind(first)
                        .bind(last)
                        .bind(username)
                        .bind(phone)
                        .execute(p)
                        .await
                        .unwrap();
                }
            }
        }
    }

    async fn capture_both(
        db_b: &Database,
        db_g: &Database,
        root: &std::path::Path,
    ) -> (Vec<(&'static str, e::Message)>, TableDump, TableDump) {
        let cases = synthetic_messages();
        let names = synthetic_names();
        let profiles = synthetic_profiles();
        let raw_msgs: Vec<e::Message> = cases.iter().map(|(_, m)| m.clone()).collect();
        let boundary_first: e::Message = base_msg(1, "boundary first").into();
        let boundary_last: e::Message = base_msg(60, "boundary last").into();
        let mut all_msgs = Vec::with_capacity(raw_msgs.len() + 2);
        all_msgs.push(boundary_first.clone());
        all_msgs.extend(raw_msgs.clone());
        all_msgs.push(boundary_last.clone());
        let now = chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
            .unwrap()
            .naive_utc();

        // 1) Normal backup (with real ta_capture::map_content mapper + map preview capture)
        let mut config_b = Config::from_map([
            ("BATCH_SIZE", "50"),
            ("GAP_THRESHOLD", "1"),
            ("MAX_MEDIA_SIZE_MB", "1"),
            ("DOWNLOAD_MEDIA_TYPES", "photo,document"),
        ])
        .unwrap();
        config_b.backup_path = root.join("backup_cfg");
        config_b.media_path = root.join("media_b");
        seed_existing_users(db_b).await;
        let archive_b = Archive::open(db_b.clone(), root.join("media_b"), OWNER, 1, "acc")
            .await
            .unwrap();
        let scoped_b = config_b.for_account(1).unwrap();
        let mut client_b = BackupClient::from_tl(&all_msgs, &names, &profiles, &scoped_b, OWNER);
        archive_b
            .sweep(&mut client_b, now, std::num::NonZeroUsize::new(50).unwrap())
            .await
            .unwrap();
        let map_src = GapSource {
            messages: vec![],
            names: HashMap::new(),
            profiles: HashMap::new(),
            done: Mutex::new(true),
        };
        let mut previews_b = Previews::history();
        for raw in &raw_msgs {
            if let e::Message::Message(m) = raw
                && let Some(loc) = Location::from_message(GROUP, m)
            {
                previews_b
                    .capture(db_b, 1, &scoped_b, Some(&map_src), loc)
                    .await
                    .unwrap();
            }
        }
        ta_viewer_stats::calculate_and_store_statistics(db_b, Some(config_b.backup_path.clone()))
            .await
            .unwrap();

        // 2) Gap-fill: seed only boundaries [1, 60] via backup, then recover [2..=22] via Scan::run
        let mut config_g = Config::from_map([
            ("BATCH_SIZE", "50"),
            ("GAP_THRESHOLD", "1"),
            ("MAX_MEDIA_SIZE_MB", "1"),
            ("DOWNLOAD_MEDIA_TYPES", "photo,document"),
        ])
        .unwrap();
        config_g.backup_path = root.join("gap_cfg");
        config_g.media_path = root.join("media_g");
        seed_existing_users(db_g).await;
        let archive_g = Archive::open(db_g.clone(), root.join("media_g"), OWNER, 1, "acc")
            .await
            .unwrap();
        let scoped_g = config_g.for_account(1).unwrap();
        let mut seed_client = BackupClient::from_tl(
            &[boundary_first, boundary_last],
            &names,
            &profiles,
            &scoped_g,
            OWNER,
        );
        archive_g
            .sweep(
                &mut seed_client,
                now,
                std::num::NonZeroUsize::new(50).unwrap(),
            )
            .await
            .unwrap();

        let scan = Scan {
            db: db_g,
            archive: &archive_g,
            config: scoped_g,
            owner: OWNER,
            source: GapSource {
                messages: raw_msgs.clone(),
                names: names.clone(),
                profiles: profiles.clone(),
                done: Mutex::new(false),
            },
        };
        let report = scan.run(Some(GROUP)).await.unwrap();
        assert_eq!(report.errors, 0, "gap-fill had errors: {report:?}");
        assert_eq!(
            report.skipped_messages, 0,
            "gap-fill skipped messages: {report:?}"
        );
        assert_eq!(report.total_recovered, cases.len());

        let snap_b = dump_all_tables(db_b, &config_b.media_path).await;
        let snap_g = dump_all_tables(db_g, &config_g.media_path).await;
        (cases, snap_b, snap_g)
    }

    fn assert_all_tables_equal(
        cases: &[(&'static str, e::Message)],
        snap_b: &TableDump,
        snap_g: &TableDump,
    ) {
        for &table in EXPECTED_TABLES {
            assert!(
                snap_b.contains_key(table) && snap_g.contains_key(table),
                "expected table {table} in both dumps"
            );
        }
        let mut diffs = Vec::new();
        for (table, rows_b) in snap_b {
            let rows_g = &snap_g[table];
            if rows_b != rows_g {
                diffs.push(format!(
                    "table {table} ({} vs {} rows):\n  backup={:?}\n  gap   ={:?}",
                    rows_b.len(),
                    rows_g.len(),
                    rows_b,
                    rows_g
                ));
            }
        }
        assert!(
            diffs.is_empty(),
            "gap-fill diverged from backup across whole-row table comparison ({} diffs):\n{}",
            diffs.len(),
            diffs.join("\n")
        );

        // Positive non-vacuous checks across messages, media (including telegram_file_id on skipped media),
        // users (including NO_PROFILE_USER "Nine"), custom_emoji, and reactions.
        assert_eq!(snap_g["messages"].len(), cases.len() + 2);
        let msg_row = |id: i64| {
            snap_g["messages"]
                .iter()
                .find(|r| r["id"].as_i64() == Some(id))
                .expect("message row present")
        };
        assert!(msg_row(2)["deleted_at"].is_null());
        assert_eq!(msg_row(20)["text"].as_str(), Some("cut-off full text"));

        let media_row = |msg_id: i64| {
            snap_g["media"]
                .iter()
                .find(|r| r["message_id"].as_i64() == Some(msg_id))
                .expect("media row present")
        };
        assert_eq!(media_row(8)["type"].as_str(), Some("geo"));
        assert_eq!(media_row(8)["downloaded"].as_i64(), Some(1));
        assert!(media_row(10)["file_path"].as_str().is_some());
        assert!(media_row(10)["content_hash"].as_str().is_some());
        // 5(c): telegram_file_id on skipped media rows
        assert_eq!(media_row(18)["skip_reason"].as_str(), Some("oversize"));
        assert_eq!(media_row(18)["telegram_file_id"].as_str(), Some("9003"));
        assert_eq!(media_row(19)["skip_reason"].as_str(), Some("filtered"));
        assert_eq!(media_row(19)["telegram_file_id"].as_str(), Some("9004"));

        assert!(!snap_g["custom_emoji"].is_empty());
        assert!(
            snap_g["reactions"]
                .iter()
                .any(|r| r["message_id"].as_i64() == Some(21) && r["removed_at"].is_null())
        );

        // 5(a): EXISTING_USER and NO_PROFILE_USER ("Nine") must both be preserved intact.
        let user_row = |id: i64| {
            snap_g["users"]
                .iter()
                .find(|r| r["id"].as_i64() == Some(id))
                .expect("user row present")
        };
        assert_eq!(user_row(EXISTING_USER)["username"].as_str(), Some("keepme"));
        assert_eq!(
            user_row(NO_PROFILE_USER)["first_name"].as_str(),
            Some("Nine")
        );
        assert_eq!(
            user_row(NO_PROFILE_USER)["last_name"].as_str(),
            Some("Kept")
        );
        assert_eq!(user_row(NO_PROFILE_USER)["username"].as_str(), Some("nine"));
        assert_eq!(
            user_row(NO_PROFILE_USER)["phone"].as_str(),
            Some("+10000000008")
        );
    }

    #[tokio::test]
    async fn gap_fill_matches_backup_whole_rows_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let db_b = Database::connect("sqlite::memory:").await.unwrap();
        db_b.migrate().await.unwrap();
        let db_g = Database::connect("sqlite::memory:").await.unwrap();
        db_g.migrate().await.unwrap();
        let (cases, snap_b, snap_g) = capture_both(&db_b, &db_g, dir.path()).await;
        assert_all_tables_equal(&cases, &snap_b, &snap_g);
    }

    /// 5(b): reactions with min=true through `fill_range` must not overwrite stored reactions,
    /// and a newer listener edit must not be overwritten by an older gap-fill message.
    #[tokio::test]
    async fn gap_fill_preserves_newer_listener_edit_and_min_reactions_guard() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let mut config = Config::from_map([("BATCH_SIZE", "50"), ("GAP_THRESHOLD", "1")]).unwrap();
        config.backup_path = dir.path().to_owned();
        config.media_path = dir.path().join("media");
        let archive = Archive::open(db.clone(), dir.path().join("media"), OWNER, 1, "g")
            .await
            .unwrap();
        seed_existing_users(&db).await;
        let scoped = config.for_account(1).unwrap();
        let names = synthetic_names();
        let profiles = synthetic_profiles();
        let now = chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
            .unwrap()
            .naive_utc();
        let mut seed_client = BackupClient::from_tl(
            &[base_msg(1, "first").into(), base_msg(60, "last").into()],
            &names,
            &profiles,
            &scoped,
            OWNER,
        );
        archive
            .sweep(
                &mut seed_client,
                now,
                std::num::NonZeroUsize::new(50).unwrap(),
            )
            .await
            .unwrap();

        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let newer_edit = chrono::DateTime::from_timestamp((BASE_TS + 900).into(), 0)
            .unwrap()
            .naive_utc();
        sqlx::query(
            "INSERT INTO messages(account_id,chat_id,id,sender_id,sender_name,date,text,\
             edit_date,edit_hide,raw_data,is_outgoing,is_pinned) \
             VALUES(1,$1,5,$2,'Test User',$3,'newer live edit',$4,0,\
             '{\"entities\": [{\"type\": \"bold\", \"offset\": 0, \"length\": 5}]}',0,0)",
        )
        .bind(GROUP)
        .bind(SENDER_USER)
        .bind(
            chrono::DateTime::from_timestamp((BASE_TS + 5).into(), 0)
                .unwrap()
                .naive_utc(),
        )
        .bind(newer_edit)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO reactions(account_id,chat_id,message_id,emoji,count) \
             VALUES(1,$1,5,'👍',9)",
        )
        .bind(GROUP)
        .execute(pool)
        .await
        .unwrap();

        let mut older = base_msg(5, "older gap text");
        older.edit_date = Some(BASE_TS + 100);
        older.reactions = Some(
            t::MessageReactions {
                min: true,
                can_see_list: false,
                reactions_as_tags: false,
                recent_reactions: None,
                top_reactors: None,
                results: vec![
                    t::ReactionCount {
                        chosen_order: None,
                        reaction: e::Reaction::Paid,
                        count: 1,
                    }
                    .into(),
                ],
            }
            .into(),
        );
        let scan = Scan {
            db: &db,
            archive: &archive,
            config: scoped,
            owner: OWNER,
            source: GapSource {
                messages: vec![older.into()],
                names,
                profiles,
                done: Mutex::new(false),
            },
        };
        let peer = PeerId::channel(GROUP_BARE).unwrap().to_ambient_ref();
        let mut skipped = 0;
        let _ = scan
            .fill_range(
                peer,
                GROUP,
                1,
                60,
                &mut skipped,
                &mut 0,
                &mut false,
                &mut None,
                &mut Previews::history(),
            )
            .await
            .unwrap();
        assert_eq!(skipped, 0);

        let (text, edit_date): (String, String) = sqlx::query_as(
            "SELECT text,CAST(edit_date AS TEXT) FROM messages WHERE account_id=1 AND chat_id=$1 AND id=5",
        )
        .bind(GROUP)
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(text, "newer live edit");
        assert!(edit_date.starts_with("2025-01-01 00:15:00"), "{edit_date}");
        let versions: Vec<(String, String)> = sqlx::query_as(
            "SELECT text,source FROM message_versions WHERE account_id=1 AND chat_id=$1 AND message_id=5",
        )
        .bind(GROUP)
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(versions, vec![("older gap text".into(), "backup".into())]);
        let rx: Vec<(String, i32)> = sqlx::query_as(
            "SELECT emoji,count FROM reactions WHERE account_id=1 AND chat_id=$1 AND message_id=5 AND removed_at IS NULL ORDER BY emoji",
        )
        .bind(GROUP)
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(rx, vec![("👍".into(), 9)]);
    }

    struct RecordingSource {
        messages: Vec<e::Message>,
        names: ta_capture::Names,
        profiles: HashMap<i64, SenderProfile>,
        log: Mutex<Vec<String>>,
        flood: bool,
        media_bytes: Vec<u8>,
    }

    impl ta_assets::map::Source for RecordingSource {
        async fn dc(&self) -> ta_telegram::Result<i32> {
            self.log.lock().unwrap().push("dc".into());
            Ok(4)
        }
        async fn chunk(
            &self,
            _: i32,
            _: &t::InputWebFileGeoPointLocation,
            _: i32,
        ) -> ta_telegram::Result<(i32, Vec<u8>)> {
            self.log.lock().unwrap().push("map".into());
            if self.flood {
                return Err(ta_telegram::Error::Flood {
                    seconds: 3600,
                    premium: false,
                });
            }
            Ok((4, vec![0xff, 0xd8, 0xff, 1]))
        }
    }

    impl Source for RecordingSource {
        async fn resolve(&self, chat: i64) -> std::result::Result<Entity, Fault> {
            Ok(Entity {
                peer: PeerId::from_bot_api_dialog_id(chat)
                    .unwrap()
                    .to_ambient_ref(),
                name: "Test Group".into(),
            })
        }
        async fn page(
            &self,
            _: PeerRef,
            after: i32,
            before: i32,
        ) -> std::result::Result<Page, Fault> {
            Ok(Page {
                received: chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
                    .unwrap()
                    .naive_utc(),
                messages: self
                    .messages
                    .iter()
                    .filter(|m| m.id() > after && m.id() < before)
                    .cloned()
                    .collect(),
                names: self.names.clone(),
                profiles: self.profiles.clone(),
                next: None,
            })
        }
        async fn rich(&self, _: PeerRef, id: i32) -> ta_telegram::Result<Vec<e::Message>> {
            self.log.lock().unwrap().push(format!("rich {id}"));
            if self.flood {
                return Err(ta_telegram::Error::Flood {
                    seconds: 3600,
                    premium: false,
                });
            }
            Ok(vec![])
        }
        async fn download_to(
            &self,
            _: PeerRef,
            _: i64,
            _: &ta_capture::Attachment,
            _: &MediaConfig,
            path: &std::path::Path,
        ) -> Result<()> {
            std::fs::write(path, &self.media_bytes)?;
            Ok(())
        }
    }

    /// Round-2 point 1: rich_paused and Previews::history() must persist across gaps in a run.
    #[tokio::test]
    async fn flood_wait_pauses_rich_and_map_across_gaps() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let mut config = Config::from_map([("BATCH_SIZE", "50"), ("GAP_THRESHOLD", "1")]).unwrap();
        config.backup_path = dir.path().to_owned();
        config.media_path = dir.path().join("media");
        let archive = Archive::open(db.clone(), dir.path().join("media"), OWNER, 1, "g")
            .await
            .unwrap();
        let scoped = config.for_account(1).unwrap();
        let names = synthetic_names();
        let profiles = synthetic_profiles();
        let now = chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
            .unwrap()
            .naive_utc();
        let mut seed_client = BackupClient::from_tl(
            &[
                base_msg(1, "a").into(),
                base_msg(10, "b").into(),
                base_msg(20, "c").into(),
                base_msg(30, "d").into(),
            ],
            &names,
            &profiles,
            &scoped,
            OWNER,
        );
        archive
            .sweep(
                &mut seed_client,
                now,
                std::num::NonZeroUsize::new(50).unwrap(),
            )
            .await
            .unwrap();

        let part = |id| {
            let mut m = base_msg(id, "");
            m.rich_message = Some(rich_tree("cut", true));
            e::Message::from(m)
        };
        let place = |id| {
            let mut m = base_msg(id, "");
            m.media = Some(
                t::MessageMediaGeo {
                    geo: t::GeoPoint {
                        long: -3.7,
                        lat: f64::from(id),
                        access_hash: 1,
                        accuracy_radius: Some(10),
                    }
                    .into(),
                }
                .into(),
            );
            e::Message::from(m)
        };
        let scan = Scan {
            db: &db,
            archive: &archive,
            config: scoped,
            owner: OWNER,
            source: RecordingSource {
                messages: vec![
                    part(2),
                    part(3),
                    place(4),
                    place(5),
                    part(12),
                    place(13),
                    part(22),
                    place(23),
                ],
                names,
                profiles,
                log: Mutex::new(vec![]),
                flood: true,
                media_bytes: vec![],
            },
        };
        let report = scan.run(Some(GROUP)).await.unwrap();
        assert_eq!(report.total_recovered, 8);
        assert_eq!(
            *scan.source.log.lock().unwrap(),
            vec!["rich 2", "dc", "map"],
            "FloodWait pause must persist across all three gaps"
        );
    }

    /// Round-2 point 2: topic filter runs before rich_message fetch, matching backup and 9.15.1.
    #[tokio::test]
    async fn skipped_topic_does_not_fetch_rich_message() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let mut config = Config::from_map([
            ("BATCH_SIZE", "50"),
            ("GAP_THRESHOLD", "1"),
            ("SKIP_TOPIC_IDS", "-1001234567890:100"),
        ])
        .unwrap();
        config.backup_path = dir.path().to_owned();
        config.media_path = dir.path().join("media");
        let archive = Archive::open(db.clone(), dir.path().join("media"), OWNER, 1, "g")
            .await
            .unwrap();
        let scoped = config.for_account(1).unwrap();
        let names = synthetic_names();
        let profiles = synthetic_profiles();
        let now = chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
            .unwrap()
            .naive_utc();
        let mut seed_client = BackupClient::from_tl(
            &[base_msg(1, "a").into(), base_msg(10, "b").into()],
            &names,
            &profiles,
            &scoped,
            OWNER,
        );
        archive
            .sweep(
                &mut seed_client,
                now,
                std::num::NonZeroUsize::new(50).unwrap(),
            )
            .await
            .unwrap();

        let mut hidden = base_msg(2, "");
        hidden.rich_message = Some(rich_tree("cut", true));
        let mut reply: t::MessageReplyHeader =
            t::MessageReplyHeader::from_bytes(&[0; 256]).unwrap();
        reply.forum_topic = true;
        reply.reply_to_msg_id = Some(100);
        hidden.reply_to = Some(reply.into());

        let scan = Scan {
            db: &db,
            archive: &archive,
            config: scoped,
            owner: OWNER,
            source: RecordingSource {
                messages: vec![hidden.into()],
                names,
                profiles,
                log: Mutex::new(vec![]),
                flood: false,
                media_bytes: vec![],
            },
        };
        let report = scan.run(Some(GROUP)).await.unwrap();
        assert_eq!(report.total_recovered, 0);
        assert!(
            scan.source.log.lock().unwrap().is_empty(),
            "skipped topic must not send a rich request: {:?}",
            *scan.source.log.lock().unwrap()
        );
    }

    /// Round-2 point 3: an absent reaction list counts as empty and reconciles stale stored reactions.
    #[tokio::test]
    async fn absent_reactions_clear_stale_stored_reactions_on_gap_fill() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let mut config = Config::from_map([("BATCH_SIZE", "50"), ("GAP_THRESHOLD", "1")]).unwrap();
        config.backup_path = dir.path().to_owned();
        config.media_path = dir.path().join("media");
        let archive = Archive::open(db.clone(), dir.path().join("media"), OWNER, 1, "g")
            .await
            .unwrap();
        let scoped = config.for_account(1).unwrap();
        let names = synthetic_names();
        let profiles = synthetic_profiles();
        let now = chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
            .unwrap()
            .naive_utc();
        let mut seed_client = BackupClient::from_tl(
            &[base_msg(1, "a").into(), base_msg(10, "b").into()],
            &names,
            &profiles,
            &scoped,
            OWNER,
        );
        archive
            .sweep(
                &mut seed_client,
                now,
                std::num::NonZeroUsize::new(50).unwrap(),
            )
            .await
            .unwrap();

        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let stale_ts = chrono::DateTime::from_timestamp((BASE_TS - 3600).into(), 0)
            .unwrap()
            .naive_utc();
        sqlx::query(
            "INSERT INTO messages(account_id,chat_id,id,sender_id,sender_name,date,text,is_outgoing,is_pinned) \
             VALUES(1,$1,5,$2,'Test User',$3,'with stale reaction',0,0)",
        )
        .bind(GROUP)
        .bind(SENDER_USER)
        .bind(stale_ts)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO reactions(account_id,chat_id,message_id,emoji,count,created_at) \
             VALUES(1,$1,5,'👍',4,$2)",
        )
        .bind(GROUP)
        .bind(stale_ts)
        .execute(pool)
        .await
        .unwrap();

        let mut absent = base_msg(5, "with stale reaction");
        absent.reactions = None;
        let scan = Scan {
            db: &db,
            archive: &archive,
            config: scoped,
            owner: OWNER,
            source: RecordingSource {
                messages: vec![absent.into()],
                names,
                profiles,
                log: Mutex::new(vec![]),
                flood: false,
                media_bytes: vec![],
            },
        };
        let peer = PeerId::channel(GROUP_BARE).unwrap().to_ambient_ref();
        let mut skipped = 0;
        let _ = scan
            .fill_range(
                peer,
                GROUP,
                1,
                10,
                &mut skipped,
                &mut 0,
                &mut false,
                &mut None,
                &mut Previews::history(),
            )
            .await
            .unwrap();

        let active: Vec<(String, i32)> = sqlx::query_as(
            "SELECT emoji,count FROM reactions \
             WHERE account_id=1 AND chat_id=$1 AND message_id=5 AND removed_at IS NULL",
        )
        .bind(GROUP)
        .fetch_all(pool)
        .await
        .unwrap();
        assert!(
            active.is_empty(),
            "absent reaction list must reconcile stale stored reactions as empty, got {active:?}"
        );
    }

    /// Round-2 point 4: open_archive must apply DEDUPLICATE_MEDIA=false and THUMBNAIL_CACHE_DIR.
    #[tokio::test]
    async fn open_archive_honors_deduplicate_media_false_and_thumbnail_cache_dir() {
        const ONE_BY_ONE_PNG: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 2, 0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 120, 156, 99, 248, 207,
            192, 0, 0, 3, 1, 1, 0, 201, 254, 146, 239, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ];
        let dir = tempfile::tempdir().unwrap();
        let thumb_dir = dir.path().join("custom_thumbs");
        std::fs::create_dir_all(&thumb_dir).unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let mut config = Config::from_map([
            ("BATCH_SIZE", "50"),
            ("GAP_THRESHOLD", "1"),
            ("DEDUPLICATE_MEDIA", "false"),
            ("THUMBNAIL_CACHE_DIR", thumb_dir.to_str().unwrap()),
        ])
        .unwrap();
        config.backup_path = dir.path().to_owned();
        config.media_path = dir.path().join("media");
        let scoped = config.for_account(1).unwrap();
        let archive = open_archive(&db, OWNER, &scoped).await.unwrap();
        let names = synthetic_names();
        let profiles = synthetic_profiles();
        let now = chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
            .unwrap()
            .naive_utc();
        let mut seed_client = BackupClient::from_tl(
            &[base_msg(1, "a").into(), base_msg(10, "b").into()],
            &names,
            &profiles,
            &scoped,
            OWNER,
        );
        archive
            .sweep(
                &mut seed_client,
                now,
                std::num::NonZeroUsize::new(50).unwrap(),
            )
            .await
            .unwrap();

        let png_doc = |id: i32, doc_id: i64, fname: &str| {
            let mut m = base_msg(id, fname);
            m.media = Some(
                t::MessageMediaDocument {
                    nopremium: false,
                    spoiler: false,
                    video: false,
                    round: false,
                    voice: false,
                    document: Some(
                        t::Document {
                            id: doc_id,
                            access_hash: 0,
                            file_reference: vec![1],
                            date: BASE_TS + id,
                            mime_type: "image/png".into(),
                            size: ONE_BY_ONE_PNG.len() as i64,
                            thumbs: None,
                            video_thumbs: None,
                            dc_id: 2,
                            attributes: vec![
                                t::DocumentAttributeFilename {
                                    file_name: fname.into(),
                                }
                                .into(),
                            ],
                        }
                        .into(),
                    ),
                    alt_documents: None,
                    video_cover: None,
                    video_timestamp: None,
                    ttl_seconds: None,
                }
                .into(),
            );
            e::Message::from(m)
        };
        let scan = Scan {
            db: &db,
            archive: &archive,
            config: scoped,
            owner: OWNER,
            source: RecordingSource {
                messages: vec![png_doc(2, 9501, "a.png"), png_doc(3, 9502, "b.png")],
                names,
                profiles,
                log: Mutex::new(vec![]),
                flood: false,
                media_bytes: ONE_BY_ONE_PNG.to_vec(),
            },
        };
        let report = scan.run(Some(GROUP)).await.unwrap();
        assert_eq!(report.total_recovered, 2);

        // DEDUPLICATE_MEDIA=false: no _shared directory and neither stored file is a symlink.
        assert!(
            !config.media_path.join("_shared").exists(),
            "DEDUPLICATE_MEDIA=false must not create _shared directory"
        );
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let paths: Vec<String> = sqlx::query_scalar(
            "SELECT file_path FROM media WHERE account_id=1 AND chat_id=$1 ORDER BY message_id",
        )
        .bind(GROUP)
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(paths.len(), 2);
        for p in &paths {
            let meta = std::fs::symlink_metadata(p).unwrap();
            assert!(
                !meta.file_type().is_symlink(),
                "DEDUPLICATE_MEDIA=false must store regular files, not symlink {p}"
            );
        }

        // THUMBNAIL_CACHE_DIR: pre-generated thumbnails must land in custom_thumbs, not media/.thumbnails.
        let mut thumb_files = Vec::new();
        for entry in std::fs::read_dir(&thumb_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                for sub in std::fs::read_dir(&path).unwrap() {
                    thumb_files.push(sub.unwrap().path());
                }
            } else {
                thumb_files.push(path);
            }
        }
        assert!(
            !thumb_files.is_empty(),
            "THUMBNAIL_CACHE_DIR must receive pre-generated thumbnails"
        );
        assert!(
            !config.media_path.join(".thumbs").exists(),
            "default media/.thumbs must not be used when THUMBNAIL_CACHE_DIR is set"
        );
    }

    struct RichAuthSource {
        messages: Vec<e::Message>,
        names: ta_capture::Names,
        profiles: HashMap<i64, SenderProfile>,
        rich_error: fn() -> ta_telegram::Error,
    }

    impl ta_assets::map::Source for RichAuthSource {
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

    impl Source for RichAuthSource {
        async fn resolve(&self, chat: i64) -> std::result::Result<Entity, Fault> {
            Ok(Entity {
                peer: PeerId::from_bot_api_dialog_id(chat)
                    .unwrap()
                    .to_ambient_ref(),
                name: "Test Group".into(),
            })
        }
        async fn page(
            &self,
            _: PeerRef,
            after: i32,
            before: i32,
        ) -> std::result::Result<Page, Fault> {
            Ok(Page {
                received: chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
                    .unwrap()
                    .naive_utc(),
                messages: self
                    .messages
                    .iter()
                    .filter(|m| m.id() > after && m.id() < before)
                    .cloned()
                    .collect(),
                names: self.names.clone(),
                profiles: self.profiles.clone(),
                next: None,
            })
        }
        async fn rich(&self, _: PeerRef, _: i32) -> ta_telegram::Result<Vec<e::Message>> {
            Err((self.rich_error)())
        }
        async fn download_to(
            &self,
            _: PeerRef,
            _: i64,
            _: &ta_capture::Attachment,
            _: &MediaConfig,
            _: &std::path::Path,
        ) -> Result<()> {
            Ok(())
        }
    }

    /// Round-3 point 1: Unauthorized / CodeExpired from rich_message fetch must fail Scan::run
    /// with Error::Unauthorized; other errors on this optional request stay nonfatal.
    #[tokio::test]
    async fn rich_message_auth_error_stops_scan_with_unauthorized() {
        for (label, mk_err) in [
            (
                "Unauthorized",
                (|| ta_telegram::Error::Unauthorized) as fn() -> ta_telegram::Error,
            ),
            (
                "CodeExpired",
                (|| ta_telegram::Error::CodeExpired) as fn() -> ta_telegram::Error,
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let db = Database::connect("sqlite::memory:").await.unwrap();
            db.migrate().await.unwrap();
            let mut config =
                Config::from_map([("BATCH_SIZE", "50"), ("GAP_THRESHOLD", "1")]).unwrap();
            config.backup_path = dir.path().to_owned();
            config.media_path = dir.path().join("media");
            let archive = Archive::open(db.clone(), dir.path().join("media"), OWNER, 1, "acc")
                .await
                .unwrap();
            let scoped = config.for_account(1).unwrap();
            let names = synthetic_names();
            let profiles = synthetic_profiles();
            let now = chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
                .unwrap()
                .naive_utc();
            let mut seed_client = BackupClient::from_tl(
                &[base_msg(1, "a").into(), base_msg(10, "b").into()],
                &names,
                &profiles,
                &scoped,
                OWNER,
            );
            archive
                .sweep(
                    &mut seed_client,
                    now,
                    std::num::NonZeroUsize::new(50).unwrap(),
                )
                .await
                .unwrap();

            let mut part = base_msg(2, "");
            part.rich_message = Some(rich_tree("cut", true));
            let scan = Scan {
                db: &db,
                archive: &archive,
                config: scoped,
                owner: OWNER,
                source: RichAuthSource {
                    messages: vec![part.into()],
                    names,
                    profiles,
                    rich_error: mk_err,
                },
            };
            let res = scan.run(Some(GROUP)).await;
            assert!(
                matches!(res, Err(Error::Unauthorized)),
                "rich() {label} must return Err(Error::Unauthorized), got {res:?}"
            );
        }

        // Non-auth error on optional rich() request stays nonfatal.
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let mut config = Config::from_map([("BATCH_SIZE", "50"), ("GAP_THRESHOLD", "1")]).unwrap();
        config.backup_path = dir.path().to_owned();
        config.media_path = dir.path().join("media");
        let archive = Archive::open(db.clone(), dir.path().join("media"), OWNER, 1, "acc")
            .await
            .unwrap();
        let scoped = config.for_account(1).unwrap();
        let names = synthetic_names();
        let profiles = synthetic_profiles();
        let now = chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
            .unwrap()
            .naive_utc();
        let mut seed_client = BackupClient::from_tl(
            &[base_msg(1, "a").into(), base_msg(10, "b").into()],
            &names,
            &profiles,
            &scoped,
            OWNER,
        );
        archive
            .sweep(
                &mut seed_client,
                now,
                std::num::NonZeroUsize::new(50).unwrap(),
            )
            .await
            .unwrap();
        let mut part = base_msg(2, "");
        part.rich_message = Some(rich_tree("cut", true));
        let scan = Scan {
            db: &db,
            archive: &archive,
            config: scoped,
            owner: OWNER,
            source: RichAuthSource {
                messages: vec![part.into()],
                names,
                profiles,
                rich_error: || ta_telegram::Error::Stopped,
            },
        };
        let summary = scan.run(Some(GROUP)).await.unwrap();
        assert_eq!(summary.errors, 0);
        assert_eq!(summary.total_recovered, 1);
    }

    /// Round-4: a database error while writing a map preview counts an error, prints one
    /// warning per run, and lets the range finish all remaining batches; a failed download
    /// stays nonfatal (while a DB error on messages still stops the range).
    #[tokio::test]
    async fn map_preview_db_error_counts_warns_once_and_finishes_range() {
        let make_messages = || -> Vec<e::Message> {
            (2..131)
                .map(|id| {
                    let mut m = base_msg(id, "tail message");
                    if id == 5 || id == 6 {
                        m.media = Some(
                            t::MessageMediaGeo {
                                geo: t::GeoPoint {
                                    long: -3.7,
                                    lat: f64::from(id),
                                    access_hash: 1,
                                    accuracy_radius: Some(10),
                                }
                                .into(),
                            }
                            .into(),
                        );
                    }
                    e::Message::from(m)
                })
                .collect()
        };

        // 1) Gap longer than one batch (129 missing, default BATCH_SIZE=100, GAP_THRESHOLD=50):
        //    first picture write fails -> all 129 messages stored, 1 error, 1 warning, right
        //    totals, and second run finds nothing to do.
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let mut config = Config::from_map(HashMap::<String, String>::new()).unwrap();
        config.backup_path = dir.path().to_owned();
        config.media_path = dir.path().join("media");
        let archive = Archive::open(db.clone(), dir.path().join("media"), OWNER, 1, "acc")
            .await
            .unwrap();
        let scoped = config.for_account(1).unwrap();
        let names = synthetic_names();
        let profiles = synthetic_profiles();
        let now = chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
            .unwrap()
            .naive_utc();
        let mut seed_client = BackupClient::from_tl(
            &[base_msg(1, "a").into(), base_msg(131, "b").into()],
            &names,
            &profiles,
            &scoped,
            OWNER,
        );
        archive
            .sweep(
                &mut seed_client,
                now,
                std::num::NonZeroUsize::new(50).unwrap(),
            )
            .await
            .unwrap();

        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query(
            "CREATE TRIGGER fail_first_geo_preview BEFORE UPDATE ON media \
             WHEN NEW.type = 'geo' AND NEW.message_id = 5 \
             BEGIN SELECT RAISE(ABORT, 'simulated map preview db failure'); END;",
        )
        .execute(pool)
        .await
        .unwrap();

        let scan = Scan {
            db: &db,
            archive: &archive,
            config: config.for_account(1).unwrap(),
            owner: OWNER,
            source: RecordingSource {
                messages: make_messages(),
                names: names.clone(),
                profiles: profiles.clone(),
                log: Mutex::new(vec![]),
                flood: false,
                media_bytes: vec![],
            },
        };
        let log = ta_say::capture();
        let report = scan.run(Some(GROUP)).await.unwrap();
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(
            stored, 131,
            "every message in the 129-message gap must be stored, got {stored}"
        );
        assert_eq!(report.total_recovered, 129);
        assert_eq!(report.errors, 1);
        let start =
            "ERROR - telegram_archive.telegram_backup - Gap-fill: could not store a map preview: ";
        let lines = log.take();
        assert_eq!(
            lines.iter().filter(|l| l.starts_with(start)).count(),
            1,
            "{lines:?}"
        );
        // The summary below goes to its own writer again.
        drop(log);
        let stats: String =
            sqlx::query_scalar("SELECT value FROM metadata WHERE key='cached_stats'")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&stats).unwrap()["messages"],
            131
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        report.print(&mut out, &mut err).unwrap();
        let err_str = String::from_utf8(err).unwrap();
        assert_eq!(
            err_str.matches("map preview").count(),
            1,
            "expected exactly one map preview warning, got: {err_str}"
        );
        assert!(
            err_str.contains("backfill-details"),
            "warning must name backfill-details, got: {err_str}"
        );
        assert!(
            !err_str.contains("Test Group")
                && !err_str.contains(&GROUP.to_string())
                && !err_str.contains("tail message"),
            "warning must not leak chat name, chat id, or message text: {err_str}"
        );

        // Second run finds nothing left to do.
        sqlx::query("DROP TRIGGER fail_first_geo_preview")
            .execute(pool)
            .await
            .unwrap();
        let scan2 = Scan {
            db: &db,
            archive: &archive,
            config: config.for_account(1).unwrap(),
            owner: OWNER,
            source: RecordingSource {
                messages: make_messages(),
                names: names.clone(),
                profiles: profiles.clone(),
                log: Mutex::new(vec![]),
                flood: false,
                media_bytes: vec![],
            },
        };
        let report2 = scan2.run(Some(GROUP)).await.unwrap();
        assert_eq!(
            (report2.total_gaps, report2.total_recovered, report2.errors),
            (0, 0, 0)
        );

        // 2) Two failed picture writes in one run still produce ONE warning (not per picture).
        let dir_two = tempfile::tempdir().unwrap();
        let db_two = Database::connect("sqlite::memory:").await.unwrap();
        db_two.migrate().await.unwrap();
        let mut config_two = Config::from_map(HashMap::<String, String>::new()).unwrap();
        config_two.backup_path = dir_two.path().to_owned();
        config_two.media_path = dir_two.path().join("media");
        let archive_two = Archive::open(
            db_two.clone(),
            dir_two.path().join("media"),
            OWNER,
            1,
            "acc",
        )
        .await
        .unwrap();
        let mut seed_two = BackupClient::from_tl(
            &[base_msg(1, "a").into(), base_msg(131, "b").into()],
            &names,
            &profiles,
            &config_two.for_account(1).unwrap(),
            OWNER,
        );
        archive_two
            .sweep(&mut seed_two, now, std::num::NonZeroUsize::new(50).unwrap())
            .await
            .unwrap();
        let Database::Sqlite(pool_two) = &db_two else {
            unreachable!()
        };
        sqlx::query(
            "CREATE TRIGGER fail_all_geo_previews BEFORE UPDATE ON media \
             WHEN NEW.type = 'geo' \
             BEGIN SELECT RAISE(ABORT, 'simulated map preview db failure'); END;",
        )
        .execute(pool_two)
        .await
        .unwrap();
        let scan_two = Scan {
            db: &db_two,
            archive: &archive_two,
            config: config_two.for_account(1).unwrap(),
            owner: OWNER,
            source: RecordingSource {
                messages: make_messages(),
                names: names.clone(),
                profiles: profiles.clone(),
                log: Mutex::new(vec![]),
                flood: false,
                media_bytes: vec![],
            },
        };
        let report_two = scan_two.run(Some(GROUP)).await.unwrap();
        assert_eq!(report_two.total_recovered, 129);
        assert_eq!(report_two.errors, 2);
        let (mut out_two, mut err_two) = (Vec::new(), Vec::new());
        report_two.print(&mut out_two, &mut err_two).unwrap();
        let err_two_str = String::from_utf8(err_two).unwrap();
        assert_eq!(
            err_two_str.matches("map preview").count(),
            1,
            "two failed picture writes must still produce one warning, got: {err_two_str}"
        );

        // 3) Failed download of the preview stays nonfatal (0 errors, no warning).
        let dir3 = tempfile::tempdir().unwrap();
        let db3 = Database::connect("sqlite::memory:").await.unwrap();
        db3.migrate().await.unwrap();
        let mut config3 = Config::from_map([("BATCH_SIZE", "50"), ("GAP_THRESHOLD", "1")]).unwrap();
        config3.backup_path = dir3.path().to_owned();
        config3.media_path = dir3.path().join("media");
        let archive3 = Archive::open(db3.clone(), dir3.path().join("media"), OWNER, 1, "acc")
            .await
            .unwrap();
        let scoped3 = config3.for_account(1).unwrap();
        let mut seed_client3 = BackupClient::from_tl(
            &[base_msg(1, "a").into(), base_msg(10, "b").into()],
            &names,
            &profiles,
            &scoped3,
            OWNER,
        );
        archive3
            .sweep(
                &mut seed_client3,
                now,
                std::num::NonZeroUsize::new(50).unwrap(),
            )
            .await
            .unwrap();
        let mut place2 = base_msg(2, "");
        place2.media = Some(
            t::MessageMediaGeo {
                geo: t::GeoPoint {
                    long: -3.7,
                    lat: 2.0,
                    access_hash: 1,
                    accuracy_radius: Some(10),
                }
                .into(),
            }
            .into(),
        );
        let scan3 = Scan {
            db: &db3,
            archive: &archive3,
            config: scoped3,
            owner: OWNER,
            source: RichAuthSource {
                messages: vec![place2.into()],
                names,
                profiles,
                rich_error: || ta_telegram::Error::Stopped,
            },
        };
        let summary3 = scan3.run(Some(GROUP)).await.unwrap();
        assert_eq!(summary3.errors, 0);
        assert_eq!(summary3.total_recovered, 1);
        let (mut out3, mut err3) = (Vec::new(), Vec::new());
        summary3.print(&mut out3, &mut err3).unwrap();
        assert!(String::from_utf8(err3).unwrap().is_empty());
    }

    #[cfg(unix)]
    async fn with_postgres_pair(f: impl AsyncFnOnce(Database, Database, &std::path::Path)) {
        use std::process::Command;
        struct Cluster(tempfile::TempDir);
        impl Drop for Cluster {
            fn drop(&mut self) {
                let _ = Command::new("pg_ctl")
                    .env("LC_ALL", "C")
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
                .env("LC_ALL", "C")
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
                .env("LC_ALL", "C")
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
        let admin = Database::connect(&format!(
            "postgresql://synthetic@localhost/postgres?host={}&sslmode=disable",
            socket.display()
        ))
        .await
        .unwrap();
        let Database::Postgres(admin_pool) = &admin else {
            unreachable!()
        };
        sqlx::query("CREATE DATABASE ta_backup_ref")
            .execute(admin_pool)
            .await
            .unwrap();
        sqlx::query("CREATE DATABASE ta_gap_ref")
            .execute(admin_pool)
            .await
            .unwrap();
        let db_b = Database::connect(&format!(
            "postgresql://synthetic@localhost/ta_backup_ref?host={}&sslmode=disable",
            socket.display()
        ))
        .await
        .unwrap();
        db_b.migrate().await.unwrap();
        let db_g = Database::connect(&format!(
            "postgresql://synthetic@localhost/ta_gap_ref?host={}&sslmode=disable",
            socket.display()
        ))
        .await
        .unwrap();
        db_g.migrate().await.unwrap();
        f(db_b, db_g, &socket).await;
    }

    /// 9.x gives one figure for BACKUP_PATH, whoever counts: the backup, the
    /// gap-fill, the viewer's daily job or its refresh.
    async fn every_count_gives_one_size(db: &Database, root: &std::path::Path) {
        const MIB: usize = 1024 * 1024;
        let backup = root.join("one_size");
        let media = backup.join("media");
        std::fs::create_dir_all(media.join("10")).unwrap();
        std::fs::write(media.join("10").join("a.bin"), vec![0; MIB]).unwrap();
        std::fs::write(backup.join("telegram_backup.db"), vec![0; 2 * MIB]).unwrap();
        #[allow(unused_mut)]
        let mut expected = 3.0;
        #[cfg(unix)]
        {
            let disk = root.join("one_size_disk");
            std::fs::create_dir(&disk).unwrap();
            std::fs::write(disk.join("b.bin"), vec![0; MIB]).unwrap();
            std::os::unix::fs::symlink(&disk, media.join("44")).unwrap();
            expected += 1.0;
        }
        let config = Config::from_map([("BACKUP_PATH", backup.to_str().unwrap())]).unwrap();
        let archive = Archive::open(db.clone(), config.media_path.clone(), OWNER, 1, "acc")
            .await
            .unwrap()
            .backup_path(config.backup_path.clone());
        let mut client = BackupClient::from_tl(
            &[base_msg(1, "first").into()],
            &synthetic_names(),
            &synthetic_profiles(),
            &config.for_account(1).unwrap(),
            OWNER,
        );
        let now = chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
            .unwrap()
            .naive_utc();
        archive
            .sweep(&mut client, now, std::num::NonZeroUsize::MIN)
            .await
            .unwrap();
        let size = async || {
            let sql = "SELECT value FROM metadata WHERE key='cached_stats'";
            let raw: String = match db {
                Database::Sqlite(p) => sqlx::query_scalar(sql).fetch_one(p).await.unwrap(),
                Database::Postgres(p) => sqlx::query_scalar(sql).fetch_one(p).await.unwrap(),
            };
            serde_json::from_str::<Value>(&raw).unwrap()["total_size_mb"]
                .as_f64()
                .unwrap()
        };
        assert_eq!(size().await, expected, "after a backup");
        ta_viewer_stats::calculate_and_store_statistics(db, Some(config.backup_path.clone()))
            .await
            .unwrap();
        assert_eq!(size().await, expected, "after the viewer or a gap-fill");
    }

    #[tokio::test]
    async fn every_count_gives_one_size_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        every_count_gives_one_size(&db, dir.path()).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "needs initdb, pg_ctl and pg_trgm"]
    async fn every_count_gives_one_size_postgres() {
        with_postgres_pair(async |db, _, root| every_count_gives_one_size(&db, root).await).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "needs initdb, pg_ctl and pg_trgm"]
    async fn gap_fill_matches_backup_whole_rows_postgres() {
        with_postgres_pair(async |db_b, db_g, root| {
            let (cases, snap_b, snap_g) = capture_both(&db_b, &db_g, root).await;
            assert_all_tables_equal(&cases, &snap_b, &snap_g);
        })
        .await;
    }
}

#[path = "../../../ta-db/tests/people/mod.rs"]
pub(crate) mod people;

/// A page that gap-fill reads carries the same people as a backup page.
async fn people_of_a_gap(db: Database) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::from_map([("GAP_THRESHOLD", "1")]).unwrap();
    let archive = Archive::open(db.clone(), dir.path().into(), OWNER, 1, "A")
        .await
        .unwrap();
    let mut wrong = Vec::new();
    for case in &people::CASES {
        people::seed(&db, CHAT, case.stored, case.gone).await;
        if case.stored.is_none() {
            let chat = "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
                 VALUES(1,17,'r','private',0)";
            people::run(&db, chat.into()).await;
        }
        let around = "INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
             VALUES(1,17,1,CURRENT_TIMESTAMP,0,0),(1,17,3,CURRENT_TIMESTAMP,0,0)";
        people::run(&db, around.into()).await;
        let mut bytes = vec![0; 8];
        bytes.extend(CHAT.to_bytes());
        let mut user = t::User::from_bytes(&bytes).unwrap();
        [user.first_name, user.last_name, user.username, user.phone] =
            case.sent.map(|f| f.map(str::to_owned));
        (user.min, user.deleted) = (case.min, case.deleted);
        let mut page = page(&[2], None).unwrap();
        page.profiles = ta_capture::profiles(&[user.into()]);
        let scan = Scan {
            db: &db,
            archive: &archive,
            config: config.for_account(1).unwrap(),
            owner: OWNER,
            source: Fake {
                requests: Mutex::new([(1, 3, Ok(page))].into()),
                ..Default::default()
            },
        };
        assert_eq!(scan.run(None).await.unwrap().total_recovered, 1);
        people::check(&db, CHAT, case, &["users"], &mut wrong).await;
    }
    assert_eq!(wrong, Vec::<String>::new());
}

#[tokio::test]
async fn a_gap_fill_empties_no_field_that_a_partial_user_lacks() {
    people_of_a_gap(people::sqlite().await).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_gap_fill_empties_no_field_that_a_partial_user_lacks_on_postgres() {
    let (_cluster, db) = people::postgres().await;
    people_of_a_gap(db).await;
}

// The shared `users` row names the person. A recovered message takes names
// from its own page only.
async fn recovered_texts_name_only_whom_the_page_names(open: impl AsyncFn() -> Database) {
    for (names, text) in [
        (vec![], "Someone was added to the group"),
        (
            vec![(7, "Known Person".to_string())],
            "Known Person was added to the group",
        ),
    ] {
        let f = Fixture::on(open().await, &[1, 4]).await;
        const SHARED: &str = "INSERT INTO users(id,first_name,is_bot) VALUES(7,'Shared',0)";
        match &f.db {
            Database::Sqlite(p) => sqlx::query(SHARED).execute(p).await.map(drop),
            Database::Postgres(p) => sqlx::query(SHARED).execute(p).await.map(drop),
        }
        .unwrap();
        let mut found = page(&[2], None).unwrap();
        let mut forwarded = message(2);
        let mut header = t::MessageFwdHeader::from_bytes(&[0; 8]).unwrap();
        header.from_id = Some(PeerId::user(7).unwrap().into());
        forwarded.fwd_from = Some(header.into());
        let service = t::MessageService {
            out: false,
            mentioned: false,
            media_unread: false,
            reactions_are_possible: false,
            silent: false,
            post: false,
            legacy: false,
            id: 3,
            from_id: Some(PeerId::user(9).unwrap().into()),
            peer_id: PeerId::user(CHAT).unwrap().into(),
            saved_peer_id: None,
            reply_to: None,
            date: 123,
            action: t::MessageActionChatAddUser { users: vec![7] }.into(),
            reactions: None,
            ttl_period: None,
        };
        found.messages = vec![forwarded.into(), e::Message::Service(service)];
        found.names = names.into_iter().collect();
        let report = f.scan([(1, 4, Ok(found))]).run(None).await.unwrap();
        assert_eq!((report.total_recovered, report.errors), (2, 0));
        const ROWS: &str = "SELECT text,raw_data FROM messages WHERE id IN (2,3) ORDER BY id";
        let rows: Vec<(String, String)> = match &f.db {
            Database::Sqlite(p) => sqlx::query_as(ROWS).fetch_all(p).await,
            Database::Postgres(p) => sqlx::query_as(ROWS).fetch_all(p).await,
        }
        .unwrap();
        assert_eq!(rows[1].0, text);
        assert!(!format!("{rows:?}").contains("Shared"));
    }
}

#[tokio::test]
async fn sqlite_recovered_texts_name_only_whom_the_page_names() {
    recovered_texts_name_only_whom_the_page_names(async || {
        Database::connect("sqlite::memory:").await.unwrap()
    })
    .await;
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL cluster from ci/integration.sh"]
async fn postgres_recovered_texts_name_only_whom_the_page_names() {
    let socket = std::env::var("TA_CLI_IDENTITY_TEST_SOCKET").unwrap();
    let url = format!("postgresql://fixture@localhost/gaps_test?host={socket}");
    recovered_texts_name_only_whom_the_page_names(async || {
        let db = Database::connect(&url).await.unwrap();
        let Database::Postgres(pool) = &db else {
            unreachable!()
        };
        sqlx::raw_sql("DROP SCHEMA public CASCADE; CREATE SCHEMA public;")
            .execute(pool)
            .await
            .unwrap();
        db
    })
    .await;
}
