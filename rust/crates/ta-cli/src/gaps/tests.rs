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
        profiles: Default::default(),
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

mod parity_1029 {
    use super::*;
    use chrono::NaiveDateTime;
    use serde_json::json;
    use std::collections::HashMap;
    use ta_backup::{
        Client, Document, Folder, HistoryMetadata, MediaMetadata, Message, SenderProfile, User,
    };

    const GROUP_BARE: i64 = 1234567890;
    const GROUP: i64 = -1_001_234_567_890;
    const FWD_CHAN_BARE: i64 = 555001;
    const FWD_CHAN: i64 = -1_000_000_555_001;
    const FWD_USER: i64 = 555002;
    const SENDER_USER: i64 = 123456789;
    const EXISTING_USER: i64 = 123456790;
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
        async fn resolve(&self, chat: i64) -> Result<Option<Entity>> {
            Ok(Some(Entity {
                peer: PeerId::from_bot_api_dialog_id(chat)
                    .unwrap()
                    .to_ambient_ref(),
                name: "Test Group".into(),
            }))
        }
        async fn page(&self, _peer: PeerRef, _after: i32, _before: i32) -> Result<Page> {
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

    fn tl_peer(p: &e::Peer) -> i64 {
        match p {
            e::Peer::User(u) => u.user_id,
            e::Peer::Chat(c) => -c.chat_id,
            e::Peer::Channel(c) => -1_000_000_000_000 - c.channel_id,
        }
    }

    fn tl_entity(e: &e::MessageEntity) -> serde_json::Value {
        match e {
            e::MessageEntity::Bold(a) => {
                json!({"_":"MessageEntityBold","offset":a.offset,"length":a.length})
            }
            e::MessageEntity::Italic(a) => {
                json!({"_":"MessageEntityItalic","offset":a.offset,"length":a.length})
            }
            e::MessageEntity::TextUrl(a) => {
                json!({"_":"MessageEntityTextUrl","offset":a.offset,"length":a.length,"url":a.url})
            }
            e::MessageEntity::CustomEmoji(a) => {
                json!({"_":"MessageEntityCustomEmoji","offset":a.offset,"length":a.length,"document_id":a.document_id})
            }
            _ => json!({}),
        }
    }

    fn tl_media(m: &e::MessageMedia) -> serde_json::Value {
        match m {
            e::MessageMedia::Poll(v) => {
                let e::Poll::Poll(p) = &v.poll;
                let e::PollResults::Results(r) = &v.results;
                let answers: Vec<_> = p
                    .answers
                    .iter()
                    .filter_map(|a| {
                        let e::PollAnswer::Answer(a) = a else {
                            return None;
                        };
                        let e::TextWithEntities::Entities(t) = &a.text;
                        Some(json!({"text": t.text, "option": a.option}))
                    })
                    .collect();
                let e::TextWithEntities::Entities(q) = &p.question;
                let res: Vec<_> = r
                    .results
                    .iter()
                    .flatten()
                    .map(|e::PollAnswerVoters::Voters(a)| {
                        json!({"option": a.option, "voters": a.voters, "correct": a.correct})
                    })
                    .collect();
                json!({"_":"MessageMediaPoll","poll":{"id":p.id,"answers":answers,"question":q.text,"closed":p.closed,"public_voters":p.public_voters,"multiple_choice":p.multiple_choice,"quiz":p.quiz},"results":{"total_voters":r.total_voters,"results":res}})
            }
            e::MessageMedia::Geo(v) => {
                let e::GeoPoint::Point(g) = &v.geo else {
                    return serde_json::Value::Null;
                };
                json!({"_":"MessageMediaGeo","geo":{"lat":g.lat,"long":g.long,"accuracy_radius":g.accuracy_radius}})
            }
            e::MessageMedia::Contact(v) => {
                json!({"_":"MessageMediaContact","user_id":v.user_id,"first_name":v.first_name,"last_name":v.last_name,"phone_number":v.phone_number,"vcard":v.vcard})
            }
            _ => serde_json::Value::Null,
        }
    }

    struct BackupClient {
        items: VecDeque<(Message, HistoryMetadata)>,
        current_meta: Option<HistoryMetadata>,
    }

    impl BackupClient {
        fn from_tl(
            messages: &[e::Message],
            names: &ta_capture::Names,
            profiles: &HashMap<i64, SenderProfile>,
        ) -> Self {
            let mut items = VecDeque::new();
            for raw in messages {
                let mut raw = raw.clone();
                // Simulate normal backup's complete_rich for part=true rich messages.
                if let e::Message::Message(m) = &mut raw
                    && m.id == 20
                {
                    m.rich_message = Some(rich_tree("cut-off full text", false));
                }
                let id = i64::from(raw.id());
                let (from, out, date, edited, reply, reactions, media, mut input, top) = match raw {
                    e::Message::Message(m) => {
                        let top = match &m.reply_to {
                            Some(e::MessageReplyHeader::Header(r)) if r.forum_topic => {
                                r.reply_to_top_id.or(r.reply_to_msg_id).map(i64::from)
                            }
                            _ => None,
                        };
                        let mut input = json!({
                            "message": m.message,
                            "edit_hide": m.edit_hide,
                            "pinned": m.pinned,
                            "post_author": m.post_author,
                            "grouped_id": m.grouped_id,
                            "media": m.media.as_ref().map(tl_media),
                        });
                        input["rich_message"] =
                            m.rich_message.as_ref().map(ta_capture::rich_message).into();
                        input["entities"] = m.entities.iter().flatten().map(tl_entity).collect();
                        if let Some(e::MessageFwdHeader::Header(f)) = &m.fwd_from {
                            let fid = f.from_id.as_ref().map(tl_peer);
                            let fname = f
                                .from_name
                                .as_ref()
                                .filter(|s| !s.is_empty())
                                .or_else(|| fid.and_then(|i| names.get(&i)));
                            input["fwd_from"] = json!({"from_id": fid, "from_name": fname, "channel_post": f.channel_post});
                        }
                        (
                            m.from_id.clone(),
                            m.out,
                            m.date,
                            m.edit_date,
                            m.reply_to.clone(),
                            m.reactions.clone(),
                            m.media.clone(),
                            input,
                            top,
                        )
                    }
                    e::Message::Service(m) => {
                        let a = match &m.action {
                            e::MessageAction::ChatEditTitle(v) => {
                                json!({"_":"MessageActionChatEditTitle","title":v.title})
                            }
                            _ => json!({}),
                        };
                        (
                            m.from_id.clone(),
                            m.out,
                            m.date,
                            None,
                            m.reply_to.clone(),
                            m.reactions.clone(),
                            None,
                            json!({"action": a}),
                            None,
                        )
                    }
                    e::Message::Empty(_) => continue,
                };
                let sender_id = from.as_ref().map_or(GROUP, tl_peer);
                let sender_name = names.get(&sender_id).cloned().unwrap_or_default();
                let date_dt = chrono::DateTime::from_timestamp(date.into(), 0)
                    .unwrap()
                    .naive_utc();
                let edit_dt = edited.map(|s| {
                    chrono::DateTime::from_timestamp(s.into(), 0)
                        .unwrap()
                        .naive_utc()
                });
                input["id"] = id.into();
                input["sender_id"] = sender_id.into();
                input["sender"] = json!({"title": sender_name});
                input["date"] = date_dt.format("%FT%T").to_string().into();
                input["edit_date"] = json!(edit_dt.map(|d| d.format("%FT%T").to_string()));
                if let Some(e::MessageReplyHeader::Header(r)) = reply {
                    input["reply_to"] = json!({
                        "reply_to_msg_id": r.reply_to_msg_id,
                        "reply_to_top_id": r.reply_to_top_id,
                        "forum_topic": r.forum_topic,
                        "quote_text": r.quote_text,
                    });
                }
                let mut row = ta_messages::message_snapshot(&input);
                let reactions_min =
                    matches!(&reactions, Some(e::MessageReactions::Reactions(r)) if r.min);
                let rx_counts = match reactions {
                    Some(e::MessageReactions::Reactions(r)) => Some(
                        r.results
                            .into_iter()
                            .filter_map(|e::ReactionCount::Count(c)| match c.reaction {
                                e::Reaction::Paid => Some(("paid".into(), c.count)),
                                _ => None,
                            })
                            .collect(),
                    ),
                    None => Some(vec![]),
                };
                let mut meta = HistoryMetadata {
                    top,
                    quote: row["reply_to_text"].as_str().map(str::to_owned),
                    forward_from: row["forward_from_id"].as_i64(),
                    hidden: row["edit_hide"] == 1,
                    pinned: row["is_pinned"] == 1,
                    outgoing: out,
                    reactions_min,
                    sender: profiles.get(&sender_id).cloned(),
                    raw: row["raw_data"].take(),
                    ..Default::default()
                };
                let mut document = None;
                match media {
                    Some(e::MessageMedia::Photo(p)) => {
                        if let Some(e::Photo::Photo(ph)) = p.photo {
                            meta.media = Some(MediaMetadata {
                                kind: "photo",
                                file_id: Some(ph.id),
                                name: Some(ta_messages::fallback_media_filename(
                                    Some(&ph.id.to_string()),
                                    "photo",
                                    None,
                                    None,
                                )),
                                size: Some(4),
                                width: Some(640),
                                height: Some(480),
                                ..Default::default()
                            });
                            document = Some(Document {
                                id: ph.id,
                                name: String::new(),
                                size: 4,
                                mime_type: String::new(),
                            });
                        }
                    }
                    Some(e::MessageMedia::Document(d)) => {
                        if let Some(e::Document::Document(doc)) = d.document {
                            if doc.id == 9002 {
                                meta.media = Some(MediaMetadata {
                                    kind: "document",
                                    file_id: Some(doc.id),
                                    name: Some("9002_report.pdf".into()),
                                    size: Some(doc.size),
                                    mime: Some(doc.mime_type.clone()),
                                    ..Default::default()
                                });
                                document = Some(Document {
                                    id: doc.id,
                                    name: "report.pdf".into(),
                                    size: doc.size as u64,
                                    mime_type: doc.mime_type,
                                });
                            } else if doc.id == 9003 {
                                meta.media = Some(MediaMetadata {
                                    kind: "document",
                                    file_id: Some(doc.id),
                                    name: Some("9003_huge.pdf".into()),
                                    size: Some(doc.size),
                                    mime: Some(doc.mime_type),
                                    skip_reason: Some("oversize"),
                                    ..Default::default()
                                });
                            } else if doc.id == 9004 {
                                meta.media = Some(MediaMetadata {
                                    kind: "video",
                                    file_id: Some(doc.id),
                                    name: Some(ta_messages::fallback_media_filename(
                                        Some("9004"),
                                        "video",
                                        Some("video/mp4"),
                                        None,
                                    )),
                                    size: Some(doc.size),
                                    mime: Some(doc.mime_type),
                                    width: Some(320),
                                    height: Some(240),
                                    duration: Some(7),
                                    skip_reason: Some("filtered"),
                                });
                            }
                        }
                    }
                    Some(_) => {
                        if let Some(kind) = ta_messages::METADATA_ONLY_MEDIA_TYPES
                            .iter()
                            .copied()
                            .find(|&k| k != "poll" && meta.raw.get(k).is_some())
                        {
                            meta.media = Some(MediaMetadata {
                                kind,
                                size: (!ta_messages::MAP_PREVIEW_TYPES.contains(&kind))
                                    .then_some(0),
                                ..Default::default()
                            });
                        }
                    }
                    None => {}
                }
                let msg = Message {
                    id,
                    date: date_dt,
                    sender: User {
                        id: sender_id,
                        first_name: sender_name,
                    },
                    text: row["text"].as_str().unwrap_or_default().to_owned(),
                    reply_to: row["reply_to_msg_id"].as_i64(),
                    edit_date: edit_dt,
                    document,
                    reactions: rx_counts,
                };
                items.push_back((msg, meta));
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

    #[derive(Debug, PartialEq, Eq)]
    struct StoredMsg {
        id: i64,
        sender_id: Option<i64>,
        sender_name: Option<String>,
        date: String,
        text: Option<String>,
        reply_to_msg_id: Option<i64>,
        reply_to_top_id: Option<i64>,
        reply_to_text: Option<String>,
        forward_from_id: Option<i64>,
        edit_date: Option<String>,
        edit_hide: Option<i32>,
        raw_data: Option<String>,
        is_outgoing: i32,
        is_pinned: i32,
        is_deleted: i32,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct StoredMedia {
        message_id: i64,
        id: String,
        kind: String,
        file_name: Option<String>,
        file_size: Option<i64>,
        mime_type: Option<String>,
        width: Option<i32>,
        height: Option<i32>,
        duration: Option<i32>,
        downloaded: i32,
        skip_reason: Option<String>,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct StoredUser {
        id: i64,
        first_name: Option<String>,
        last_name: Option<String>,
        username: Option<String>,
        phone: Option<String>,
        is_bot: i32,
        deleted: bool,
    }

    #[derive(Debug, PartialEq, Eq)]
    struct FullSnapshot {
        messages: Vec<StoredMsg>,
        media: Vec<StoredMedia>,
        users: Vec<StoredUser>,
        custom_emoji: Vec<i64>,
        reactions: Vec<(i64, String, i32)>,
        reaction_history: Vec<(i64, String, i32, String)>,
    }

    type MsgTuple = (
        i64,
        Option<i64>,
        Option<String>,
        String,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<i32>,
        Option<String>,
        i32,
        i32,
        i32,
    );

    type MediaTuple = (
        i64,
        String,
        String,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<i32>,
        Option<i32>,
        Option<i32>,
        i32,
        Option<String>,
    );

    type UserTuple = (
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        i32,
        bool,
    );

    async fn snapshot_db(db: &Database) -> FullSnapshot {
        macro_rules! read_all {
            ($pool:expr) => {{
                let msgs: Vec<MsgTuple> = sqlx::query_as(
                    "SELECT id,sender_id,sender_name,CAST(date AS TEXT),text,reply_to_msg_id,\
                     reply_to_top_id,reply_to_text,forward_from_id,CAST(edit_date AS TEXT),\
                     edit_hide,raw_data,is_outgoing,is_pinned,is_deleted \
                     FROM messages WHERE account_id=1 AND chat_id=$1 AND id BETWEEN 2 AND 21 ORDER BY id",
                )
                .bind(GROUP)
                .fetch_all($pool)
                .await
                .unwrap();
                let media: Vec<MediaTuple> = sqlx::query_as(
                    "SELECT message_id,id,type,file_name,file_size,mime_type,width,height,\
                     duration,downloaded,skip_reason \
                     FROM media WHERE account_id=1 AND chat_id=$1 AND message_id BETWEEN 2 AND 21 \
                     ORDER BY message_id,id",
                )
                .bind(GROUP)
                .fetch_all($pool)
                .await
                .unwrap();
                let users: Vec<UserTuple> = sqlx::query_as(
                    "SELECT id,first_name,last_name,username,phone,is_bot,\
                     (account_deleted_at IS NOT NULL) \
                     FROM users WHERE id IN ($1,$2) ORDER BY id",
                )
                .bind(SENDER_USER)
                .bind(EXISTING_USER)
                .fetch_all($pool)
                .await
                .unwrap();
                let custom_emoji: Vec<i64> = sqlx::query_scalar(
                    "SELECT document_id FROM custom_emoji ORDER BY document_id",
                )
                .fetch_all($pool)
                .await
                .unwrap();
                let reactions: Vec<(i64, String, i32)> = sqlx::query_as(
                    "SELECT message_id,emoji,count FROM reactions \
                     WHERE account_id=1 AND chat_id=$1 AND message_id BETWEEN 2 AND 21 \
                     ORDER BY message_id,emoji",
                )
                .bind(GROUP)
                .fetch_all($pool)
                .await
                .unwrap();
                let reaction_history: Vec<(i64, String, i32, String)> = sqlx::query_as(
                    "SELECT message_id,emoji,count,source FROM reaction_history \
                     WHERE account_id=1 AND chat_id=$1 AND message_id BETWEEN 2 AND 21 \
                     ORDER BY message_id,emoji",
                )
                .bind(GROUP)
                .fetch_all($pool)
                .await
                .unwrap();
                FullSnapshot {
                    messages: msgs
                        .into_iter()
                        .map(|r| StoredMsg {
                            id: r.0,
                            sender_id: r.1,
                            sender_name: r.2,
                            date: r.3,
                            text: r.4,
                            reply_to_msg_id: r.5,
                            reply_to_top_id: r.6,
                            reply_to_text: r.7,
                            forward_from_id: r.8,
                            edit_date: r.9,
                            edit_hide: r.10,
                            raw_data: r.11,
                            is_outgoing: r.12,
                            is_pinned: r.13,
                            is_deleted: r.14,
                        })
                        .collect(),
                    media: media
                        .into_iter()
                        .map(|r| StoredMedia {
                            message_id: r.0,
                            id: r.1,
                            kind: r.2,
                            file_name: r.3,
                            file_size: r.4,
                            mime_type: r.5,
                            width: r.6,
                            height: r.7,
                            duration: r.8,
                            downloaded: r.9,
                            skip_reason: r.10,
                        })
                        .collect(),
                    users: users
                        .into_iter()
                        .map(|r| StoredUser {
                            id: r.0,
                            first_name: r.1,
                            last_name: r.2,
                            username: r.3,
                            phone: r.4,
                            is_bot: r.5,
                            deleted: r.6,
                        })
                        .collect(),
                    custom_emoji,
                    reactions,
                    reaction_history,
                }
            }};
        }
        match db {
            Database::Sqlite(p) => read_all!(p),
            Database::Postgres(p) => read_all!(p),
        }
    }

    async fn seed_existing_user(db: &Database) {
        let sql = "INSERT INTO users(id,first_name,last_name,username,phone,is_bot) \
                   VALUES($1,'Keep','Me','keepme','+10000000002',0)";
        match db {
            Database::Sqlite(p) => {
                sqlx::query(sql)
                    .bind(EXISTING_USER)
                    .execute(p)
                    .await
                    .unwrap();
            }
            Database::Postgres(p) => {
                sqlx::query(sql)
                    .bind(EXISTING_USER)
                    .execute(p)
                    .await
                    .unwrap();
            }
        }
    }

    async fn seed_gap_db(db: &Database) {
        seed_existing_user(db).await;
        macro_rules! seed {
            ($p:expr) => {{
                sqlx::query(
                    "INSERT INTO chats(account_id,id,type,title,ref,last_synced_message_id) \
                     VALUES(1,$1,'supergroup','Test Group','gap-ref',60)",
                )
                .bind(GROUP)
                .execute($p)
                .await
                .unwrap();
                for id in [1_i64, 60] {
                    sqlx::query(
                        "INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) \
                         VALUES(1,$1,$2,CURRENT_TIMESTAMP,0,0)",
                    )
                    .bind(GROUP)
                    .bind(id)
                    .execute($p)
                    .await
                    .unwrap();
                }
                sqlx::query(
                    "INSERT INTO sync_status(account_id,chat_id,last_message_id,message_count) \
                     VALUES(1,$1,60,2)",
                )
                .bind(GROUP)
                .execute($p)
                .await
                .unwrap();
            }};
        }
        match db {
            Database::Sqlite(p) => seed!(p),
            Database::Postgres(p) => seed!(p),
        }
    }

    async fn capture_both(
        db_b: &Database,
        db_g: &Database,
        root: &std::path::Path,
    ) -> (Vec<(&'static str, e::Message)>, FullSnapshot, FullSnapshot) {
        let cases = synthetic_messages();
        let names = synthetic_names();
        let profiles = synthetic_profiles();
        let raw_msgs: Vec<e::Message> = cases.iter().map(|(_, m)| m.clone()).collect();
        let now = chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
            .unwrap()
            .naive_utc();

        // 1) Normal backup (including map preview download for msg 8 location)
        let mut config_b = Config::from_map([
            ("BATCH_SIZE", "50"),
            ("GAP_THRESHOLD", "1"),
            ("MAX_MEDIA_SIZE_MB", "1"),
            ("DOWNLOAD_MEDIA_TYPES", "photo,document"),
        ])
        .unwrap();
        config_b.backup_path = root.join("backup_cfg");
        config_b.media_path = root.join("media_b");
        seed_existing_user(db_b).await;
        let archive_b = Archive::open(db_b.clone(), root.join("media_b"), OWNER, 1, "b")
            .await
            .unwrap();
        let mut client = BackupClient::from_tl(&raw_msgs, &names, &profiles);
        archive_b
            .sweep(&mut client, now, std::num::NonZeroUsize::new(50).unwrap())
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
                    .capture(
                        db_b,
                        1,
                        &config_b.for_account(1).unwrap(),
                        Some(&map_src),
                        loc,
                    )
                    .await
                    .unwrap();
            }
        }

        // 2) Gap-fill with matching config (MAX_MEDIA_SIZE_MB=1, DOWNLOAD_MEDIA_TYPES excludes video)
        let mut config = Config::from_map([
            ("BATCH_SIZE", "50"),
            ("GAP_THRESHOLD", "1"),
            ("MAX_MEDIA_SIZE_MB", "1"),
            ("DOWNLOAD_MEDIA_TYPES", "photo,document"),
        ])
        .unwrap();
        config.backup_path = root.join("gap_cfg");
        config.media_path = root.join("media_g");
        let archive_g = Archive::open(db_g.clone(), root.join("media_g"), OWNER, 1, "g")
            .await
            .unwrap();
        seed_gap_db(db_g).await;

        let scan = Scan {
            db: db_g,
            archive: &archive_g,
            config: config.for_account(1).unwrap(),
            owner: OWNER,
            source: GapSource {
                messages: raw_msgs.clone(),
                names: names.clone(),
                profiles: profiles.clone(),
                done: Mutex::new(false),
            },
        };
        let report = scan.run(Some(GROUP)).await.unwrap();
        assert_eq!(report.total_recovered, cases.len());

        (cases, snapshot_db(db_b).await, snapshot_db(db_g).await)
    }

    fn assert_full_message_rows(
        cases: &[(&'static str, e::Message)],
        snap_b: &FullSnapshot,
        snap_g: &FullSnapshot,
    ) {
        let mut diffs = Vec::new();
        for ((kind, _), (b, g)) in cases
            .iter()
            .zip(snap_b.messages.iter().zip(snap_g.messages.iter()))
        {
            if b != g {
                diffs.push(format!(
                    "msg {} ({kind}):\n  backup={b:?}\n  gap   ={g:?}",
                    b.id
                ));
            }
        }
        assert!(
            diffs.is_empty(),
            "gap-fill message rows diverged from backup ({} diffs):\n{}",
            diffs.len(),
            diffs.join("\n")
        );
    }

    fn assert_side_tables(snap_b: &FullSnapshot, snap_g: &FullSnapshot) {
        let mut diffs = Vec::new();
        if snap_b.media != snap_g.media {
            diffs.push(format!(
                "media:\n  backup={:?}\n  gap   ={:?}",
                snap_b.media, snap_g.media
            ));
        }
        if snap_b.users != snap_g.users {
            diffs.push(format!(
                "users:\n  backup={:?}\n  gap   ={:?}",
                snap_b.users, snap_g.users
            ));
        }
        if snap_b.custom_emoji != snap_g.custom_emoji {
            diffs.push(format!(
                "custom_emoji:\n  backup={:?}\n  gap   ={:?}",
                snap_b.custom_emoji, snap_g.custom_emoji
            ));
        }
        if snap_b.reactions != snap_g.reactions {
            diffs.push(format!(
                "reactions:\n  backup={:?}\n  gap   ={:?}",
                snap_b.reactions, snap_g.reactions
            ));
        }
        if snap_b.reaction_history != snap_g.reaction_history {
            diffs.push(format!(
                "reaction_history:\n  backup={:?}\n  gap   ={:?}",
                snap_b.reaction_history, snap_g.reaction_history
            ));
        }
        assert!(
            diffs.is_empty(),
            "gap-fill side tables diverged from backup ({} diffs):\n{}",
            diffs.len(),
            diffs.join("\n")
        );
        // Positive non-vacuous checks: map preview downloaded, skip_reasons recorded,
        // custom_emoji & min-reactions saved, and existing user profile not clobbered.
        assert!(
            snap_g
                .media
                .iter()
                .any(|m| m.message_id == 8 && m.kind == "geo" && m.downloaded == 1),
            "expected downloaded geo map preview for msg 8"
        );
        assert!(
            snap_g
                .media
                .iter()
                .any(|m| m.message_id == 18 && m.skip_reason.as_deref() == Some("oversize")),
            "expected oversize skip_reason for msg 18"
        );
        assert!(
            snap_g
                .media
                .iter()
                .any(|m| m.message_id == 19 && m.skip_reason.as_deref() == Some("filtered")),
            "expected filtered skip_reason for msg 19"
        );
        assert!(
            !snap_g.custom_emoji.is_empty(),
            "expected custom_emoji rows"
        );
        assert!(
            snap_g.reactions.iter().any(|r| r.0 == 21),
            "expected min=true reaction row for msg 21"
        );
        assert!(
            snap_g
                .users
                .iter()
                .any(|u| u.id == EXISTING_USER && u.username.as_deref() == Some("keepme")),
            "expected EXISTING_USER profile preserved without NULL overwrite"
        );
    }

    #[tokio::test]
    async fn gap_fill_matches_backup_full_message_rows_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let db_b = Database::connect("sqlite::memory:").await.unwrap();
        db_b.migrate().await.unwrap();
        let db_g = Database::connect("sqlite::memory:").await.unwrap();
        db_g.migrate().await.unwrap();
        let (cases, snap_b, snap_g) = capture_both(&db_b, &db_g, dir.path()).await;
        assert_full_message_rows(&cases, &snap_b, &snap_g);
    }

    #[tokio::test]
    async fn gap_fill_matches_backup_side_tables_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let db_b = Database::connect("sqlite::memory:").await.unwrap();
        db_b.migrate().await.unwrap();
        let db_g = Database::connect("sqlite::memory:").await.unwrap();
        db_g.migrate().await.unwrap();
        let (_, snap_b, snap_g) = capture_both(&db_b, &db_g, dir.path()).await;
        assert_side_tables(&snap_b, &snap_g);
    }

    #[tokio::test]
    async fn gap_fill_preserves_newer_listener_edit_and_min_reactions_guard() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let mut config = Config::from_map([("BATCH_SIZE", "50"), ("GAP_THRESHOLD", "1")]).unwrap();
        config.backup_path = dir.path().to_owned();
        let archive = Archive::open(db.clone(), dir.path().join("media"), OWNER, 1, "g")
            .await
            .unwrap();
        seed_gap_db(&db).await;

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
        let scoped = config.for_account(1).unwrap();
        let names = synthetic_names();
        let source = GapSource {
            messages: vec![older.clone().into()],
            names: names.clone(),
            profiles: synthetic_profiles(),
            done: Mutex::new(false),
        };
        let (mapped, meta) = ta_capture::convert(older.into(), &names, &scoped, OWNER, GROUP)
            .unwrap()
            .unwrap();
        let mut dl = telegram::DownloadOnly {
            received: chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
                .unwrap()
                .naive_utc(),
            source: &source,
            peer: PeerId::channel(GROUP_BARE).unwrap().to_ambient_ref(),
            message: 5,
            file: mapped.file,
            metadata: Some(meta),
            config: &scoped.base.media,
        };
        let prepared = archive
            .prepare_recovery(GROUP, mapped.message, &mut dl)
            .await
            .unwrap();
        archive
            .recover(
                GROUP,
                &[prepared],
                chrono::DateTime::from_timestamp(BASE_TS.into(), 0)
                    .unwrap()
                    .naive_utc(),
            )
            .await
            .unwrap();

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
            "SELECT emoji,count FROM reactions WHERE account_id=1 AND chat_id=$1 AND message_id=5 ORDER BY emoji",
        )
        .bind(GROUP)
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(rx, vec![("👍".into(), 9)]);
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

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "needs initdb, pg_ctl and pg_trgm"]
    async fn gap_fill_matches_backup_full_message_rows_postgres() {
        with_postgres_pair(async |db_b, db_g, root| {
            let (cases, snap_b, snap_g) = capture_both(&db_b, &db_g, root).await;
            assert_full_message_rows(&cases, &snap_b, &snap_g);
        })
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "needs initdb, pg_ctl and pg_trgm"]
    async fn gap_fill_matches_backup_side_tables_postgres() {
        with_postgres_pair(async |db_b, db_g, root| {
            let (_, snap_b, snap_g) = capture_both(&db_b, &db_g, root).await;
            assert_side_tables(&snap_b, &snap_g);
        })
        .await;
    }
}
