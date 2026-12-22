// SPDX-License-Identifier: GPL-3.0-or-later
use super::telegram::Page;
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

fn page(ids: &[i32], next: Option<i32>) -> Result<Page> {
    Ok(Page {
        received: chrono::DateTime::from_timestamp(1735689600, 0)
            .unwrap()
            .naive_utc(),
        messages: ids.iter().map(|&id| message(id).into()).collect(),
        names: [(CHAT, "Fixture".to_string())].into(),
        next,
    })
}

type Request = (i32, i32, Result<Page>);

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
}

impl Source for Fake {
    async fn resolve(&self, chat: i64) -> Result<Option<Entity>> {
        self.resolved.lock().unwrap().push(chat);
        match chat {
            18 => Ok(None),
            19 => Err(Error::Client),
            _ => Ok(Some(Entity {
                peer: PeerId::from_bot_api_dialog_id(chat)
                    .unwrap()
                    .to_ambient_ref(),
                name: "Fixture".into(),
            })),
        }
    }
    async fn page(&self, peer: PeerRef, after: i32, before: i32) -> Result<Page> {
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
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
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
        sqlx::query("INSERT INTO chats(account_id,id,type,ref,last_synced_message_id) VALUES($1,$2,'private',$3,73)")
            .bind(account).bind(chat).bind(format!("fixture-{account}-{chat}")).execute(self.pool()).await.unwrap();
        for &id in ids {
            sqlx::query("INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES($1,$2,$3,CURRENT_TIMESTAMP,0,1)")
                .bind(account).bind(chat).bind(id).execute(self.pool()).await.unwrap();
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
        (4, 8, Err(Error::Interrupted)),
        (8, 11, page(&[9, 10], None)),
    ]);
    let report = first.run(None).await.unwrap();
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
    assert!(!report.stats_failed);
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

#[tokio::test]
async fn strict_threshold_and_leading_holes_are_report_only() {
    let mut f = Fixture::new(&[5, 8]).await;
    f.config.gap_threshold = 3;
    f.seed(1, 20, &[4, 7]).await;
    let report = f.scan([]).run(None).await.unwrap();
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
    let report = f.scan([(1, 7, Ok(data))]).run(None).await.unwrap();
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

// A rejected session ends the scan at once, as it ends the sweep: the next
// range is never requested and the caller reports a sign-in problem. Before,
// each range and chat counted one error and the scan kept asking Telegram.
#[tokio::test]
async fn a_rejected_session_stops_the_scan_and_asks_nothing_more() {
    let f = Fixture::new(&[1, 8, 11]).await;
    let scan = f.scan([(1, 8, Err(Error::Unauthorized))]);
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
        (8, 11, Err(Error::Unauthorized)),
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
    use super::telegram::rejected;
    assert!(matches!(
        rejected(ta_telegram::Error::Unauthorized),
        Error::Unauthorized
    ));
    assert!(matches!(
        rejected(ta_telegram::Error::CodeExpired),
        Error::Unauthorized
    ));
    assert!(matches!(
        rejected(ta_telegram::Error::Stopped),
        Error::Client
    ));
}
