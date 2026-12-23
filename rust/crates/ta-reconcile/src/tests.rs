// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use sqlx::SqlitePool;
use std::{cell::RefCell, collections::VecDeque};
use ta_telegram::{
    PeerId, Result as ReadResult,
    tl::{
        Deserializable, Serializable,
        enums::{self as e, messages::Messages},
        types as t,
    },
};

mod access;
mod edits;
#[cfg(unix)]
mod postgres;
#[cfg(unix)]
mod refused;

#[derive(Default)]
struct Synthetic {
    rich: RefCell<VecDeque<ReadResult<Messages>>>,
    lookups: RefCell<VecDeque<ReadResult<Messages>>>,
    pins: RefCell<VecDeque<ReadResult<Messages>>>,
    updates: RefCell<VecDeque<ReadResult<e::Updates>>>,
    access: RefCell<VecDeque<ReadResult<bool>>>,
    /// Telegram's own replies for the access check, instead of `access`.
    pages: Option<(e::messages::PeerDialogs, Option<e::messages::ChatFull>)>,
    requests: RefCell<Vec<Vec<i32>>>,
    /// The lookups and access checks, in their order.
    calls: RefCell<Vec<&'static str>>,
    /// Close this pool at the next lookup: the database is gone.
    lost: RefCell<Option<SqlitePool>>,
}

impl Synthetic {
    fn reply(&self, messages: Vec<e::Message>) {
        self.lookups.borrow_mut().push_back(Ok(page(messages)));
    }
}

impl Source for Synthetic {
    async fn resolve(&self, chat: i64) -> ReadResult<PeerRef> {
        Ok(PeerId::from_bot_api_dialog_id(chat)
            .unwrap()
            .to_ambient_ref())
    }
    async fn confirm(&self, peer: PeerRef, batch: &wire::Batch<'_>) -> ReadResult<Option<i32>> {
        self.calls.borrow_mut().push("access");
        if let Some((dialogs, full)) = &self.pages {
            let limit = full.as_ref().map_or(Some(0), |f| source::limit(peer, f));
            return Ok(limit.filter(|_| source::readable(peer, &batch.deleted, dialogs)));
        }
        let access = self.access.borrow_mut().pop_front();
        Ok(access.expect("unexpected deletion candidate")?.then_some(0))
    }
    async fn lookup(&self, _: PeerRef, ids: &[i32], _: bool) -> ReadResult<Messages> {
        self.requests.borrow_mut().push(ids.to_vec());
        self.calls.borrow_mut().push("lookup");
        let lost = self.lost.borrow_mut().take();
        if let Some(pool) = lost {
            pool.close().await;
        }
        self.lookups
            .borrow_mut()
            .pop_front()
            .expect("unexpected lookup")
    }
    async fn rich(&self, _: PeerRef, _: i32) -> ReadResult<Messages> {
        self.rich
            .borrow_mut()
            .pop_front()
            .expect("unexpected rich lookup")
    }
    async fn pins(&self, _: PeerRef) -> ReadResult<Messages> {
        self.pins.borrow_mut().pop_front().unwrap()
    }
    async fn reactions(&self, _: PeerRef, _: &[i32]) -> ReadResult<e::Updates> {
        self.updates.borrow_mut().pop_front().unwrap()
    }
}

fn page(messages: Vec<e::Message>) -> Messages {
    t::messages::Messages {
        messages,
        chats: vec![],
        users: vec![],
        topics: vec![],
    }
    .into()
}

fn message(id: i32, text: &str) -> t::Message {
    let mut raw = vec![0; 8];
    raw.extend(id.to_bytes());
    raw.extend(e::Peer::from(PeerId::user(42).unwrap()).to_bytes());
    raw.extend(10_i32.to_bytes());
    raw.extend(text.to_string().to_bytes());
    let mut m = t::Message::from_bytes(&raw).unwrap();
    m.edit_date = Some(1_700_000_000);
    m
}

fn empty(id: i32) -> e::Message {
    t::MessageEmpty { id, peer_id: None }.into()
}

fn reactions(min: bool, counts: &[i32]) -> e::MessageReactions {
    t::MessageReactions {
        min,
        can_see_list: false,
        reactions_as_tags: false,
        recent_reactions: None,
        top_reactors: None,
        results: counts
            .iter()
            .map(|&count| {
                t::ReactionCount {
                    chosen_order: None,
                    reaction: e::Reaction::Paid,
                    count,
                }
                .into()
            })
            .collect(),
    }
    .into()
}

fn flood() -> ReadError {
    ReadError::Flood {
        seconds: 15,
        premium: true,
    }
}

fn config() -> Config {
    Config::from_map([("SYNC_DELETIONS_EDITS", "true")]).unwrap()
}

async fn fixture() -> (Database, SqlitePool) {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = db.clone() else {
        unreachable!()
    };
    sqlx::raw_sql("UPDATE accounts SET telegram_user_id=10 WHERE id=1;
        INSERT INTO accounts(id,telegram_user_id) VALUES(2,20);
        INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
          (1,42,'first','private',0),(2,42,'second','private',0),(1,43,'third','private',0);
        INSERT INTO messages(account_id,id,chat_id,date,text,is_outgoing,is_pinned,raw_data)
          SELECT account_id,1,id,'2020-01-01 00:00:00.000000','before',0,1,'{\"entities\":[{\"type\":\"bold\",\"offset\":0,\"length\":3}],\"keep\":1}' FROM chats;
        INSERT INTO messages(account_id,id,chat_id,date,text,is_outgoing,is_pinned)
          SELECT account_id,2,id,CURRENT_TIMESTAMP,'second',0,0 FROM chats;
        INSERT INTO reactions(account_id,chat_id,message_id,emoji,count)
          SELECT account_id,id,1,'paid',2 FROM chats;
        INSERT INTO sync_status(account_id,chat_id,last_message_id,message_count) VALUES(1,42,70,91);")
        .execute(&pool).await.unwrap();
    (db, pool)
}

#[tokio::test]
async fn edit_versions_reactions_soft_delete_and_replay_are_scoped() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    assert!(Store::new(&db, 1, 20).await.is_err());
    let s = Synthetic::default();
    let mut m = message(1, "after");
    m.entities = Some(vec![
        t::MessageEntityItalic {
            offset: 0,
            length: 5,
        }
        .into(),
    ]);
    m.reactions = Some(reactions(false, &[3, 4]));
    s.reply(vec![empty(2), m.clone().into()]);
    s.access.borrow_mut().push_back(Ok(true));
    let r = run(&store, &s, &config(), vec![42, 42], false)
        .await
        .unwrap();
    assert_eq!((r.checked, r.edited, r.deleted), (2, 1, 1));
    let version: (String, String, String, String) =
        sqlx::query_as("SELECT text,entities,source,change_hash FROM message_versions")
            .fetch_one(&p)
            .await
            .unwrap();
    assert_eq!(version.0, "before");
    assert!(version.1.contains("bold"));
    assert_eq!(version.2, "sync");
    assert_eq!(
        version.3,
        "9ef7f1ae38b47ebd4be76c927e4593877ff33be4a30e9683645b249764344740"
    );
    let raw: String = sqlx::query_scalar(
        "SELECT raw_data FROM messages WHERE account_id=1 AND chat_id=42 AND id=1",
    )
    .fetch_one(&p)
    .await
    .unwrap();
    assert!(raw.contains("italic") && raw.contains("keep"));
    let history: Vec<(i32, Option<i32>, String)> =
        sqlx::query_as("SELECT count,previous_count,source FROM reaction_history ORDER BY id")
            .fetch_all(&p)
            .await
            .unwrap();
    assert_eq!(
        history,
        vec![(2, None, "baseline".into()), (7, Some(2), "backup".into())]
    );
    let deleted: String = sqlx::query_scalar("SELECT deleted_at FROM messages WHERE is_deleted=1")
        .fetch_one(&p)
        .await
        .unwrap();
    s.reply(vec![m.into()]);
    let r = run(&store, &s, &config(), vec![42], false).await.unwrap();
    assert_eq!((r.checked, r.edited, r.deleted), (1, 0, 0));
    let stats:(i64,i64,i64,i64,String) = sqlx::query_as("SELECT (SELECT COUNT(*) FROM message_versions),
        (SELECT COUNT(*) FROM reaction_history),(SELECT COUNT(*) FROM messages WHERE is_deleted=0),
        (SELECT COUNT(*) FROM messages WHERE text='before'),(SELECT deleted_at FROM messages WHERE is_deleted=1)").fetch_one(&p).await.unwrap();
    assert_eq!(stats, (1, 2, 5, 2, deleted));
}

#[tokio::test]
async fn refusals_never_delete_and_partial_reads_match_by_id() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let mut wrong = message(1, "foreign");
    wrong.peer_id = PeerId::user(43).unwrap().into();
    s.reply(vec![empty(2), wrong.into()]);
    s.reply(vec![empty(2)]);
    s.reply(vec![empty(2), empty(2)]);
    s.reply(vec![message(1, "matched").into(), empty(2)]);
    s.lookups
        .borrow_mut()
        .push_back(Ok(t::messages::MessagesSlice {
            inexact: true,
            count: 2,
            next_rate: None,
            offset_id_offset: None,
            search_flood: None,
            messages: vec![empty(2), empty(1)],
            chats: vec![],
            users: vec![],
            topics: vec![],
        }
        .into()));
    s.lookups
        .borrow_mut()
        .push_back(Err(ReadError::Disconnected));
    s.reply(vec![empty(2), empty(1)]);
    s.reply(vec![empty(2), empty(1)]);
    s.access
        .borrow_mut()
        .extend([Ok(false), Err(ReadError::Disconnected)]);
    let mut cfg = config();
    cfg.listener.deletion_mode = ta_config::DeletionMode::Hard;
    for _ in 0..8 {
        let r = run(&store, &s, &cfg, vec![42], false).await.unwrap();
        assert_eq!(r.deleted, 0);
    }
    assert!(s.access.borrow().is_empty());
    let (count,text):(i64,String) = sqlx::query_as("SELECT COUNT(*),MIN(text) FROM messages WHERE account_id=1 AND chat_id=42 AND is_deleted=0").fetch_one(&p).await.unwrap();
    assert_eq!((count, text), (2, "matched".into()));
}

#[tokio::test]
async fn late_failure_rolls_back_version_edit_reaction_and_deletion() {
    let (db, p) = fixture().await;
    sqlx::raw_sql("CREATE TRIGGER refuse BEFORE INSERT ON reaction_history BEGIN SELECT RAISE(ABORT,'synthetic failure'); END;").execute(&p).await.unwrap();
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    s.reply(vec![empty(2), message(1, "after").into()]);
    s.access.borrow_mut().push_back(Ok(true));
    // The whole batch rolls back and counts as failed. The scan goes on.
    let r = run(&store, &s, &config(), vec![42], false).await.unwrap();
    assert_eq!((r.failed_batches, r.edited, r.deleted), (1, 0, 0));
    let stats:(i64,i64,i64,i64) = sqlx::query_as("SELECT (SELECT COUNT(*) FROM message_versions),
       (SELECT COUNT(*) FROM reactions WHERE removed_at IS NULL),(SELECT COUNT(*) FROM messages WHERE is_deleted=0),
       (SELECT COUNT(*) FROM messages WHERE text='before')").fetch_one(&p).await.unwrap();
    assert_eq!(stats, (0, 3, 6, 3));
}

#[tokio::test]
async fn pins_are_independent_and_transactional() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let cfg = Config::from_map([("SYNC_DELETIONS_EDITS", "false")]).unwrap();
    s.pins.borrow_mut().extend([
        Err(ReadError::Disconnected),
        Ok(page(vec![empty(2)])),
        Ok(page(vec![message(2, "").into()])),
        Ok(page(vec![])),
    ]);
    for expected in [Some(1), Some(1), Some(2), None] {
        run(&store, &s, &cfg, vec![42], true).await.unwrap();
        let id: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM messages WHERE account_id=1 AND chat_id=42 AND is_pinned=1",
        )
        .fetch_optional(&p)
        .await
        .unwrap();
        assert_eq!(id, expected);
    }
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM messages WHERE is_pinned=1")
            .fetch_one(&p)
            .await
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn replacement_keeps_media_then_hard_delete_cleans_only_target_dependencies() {
    let (db, p) = fixture().await;
    sqlx::raw_sql("INSERT INTO media(account_id,id,chat_id,message_id,type,telegram_file_id,file_path,downloaded)
        SELECT account_id,'original',42,1,'photo','100','kept.jpg',1 FROM chats WHERE id=42;
        INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at)
        SELECT account_id,'original','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP FROM chats WHERE id=42;
        INSERT INTO message_snapshots(account_id,chat_id,message_id,kind,payload,observed_at)
        SELECT account_id,42,1,'poll','{}',CURRENT_TIMESTAMP FROM chats WHERE id=42;").execute(&p).await.unwrap();
    let s = Synthetic::default();
    let store = Store::new(&db, 1, 10).await.unwrap();
    let mut m = message(1, "before");
    m.media = Some(
        t::MessageMediaPhoto {
            spoiler: false,
            live_photo: false,
            ttl_seconds: None,
            video: None,
            photo: Some(
                t::Photo {
                    has_stickers: false,
                    id: 200,
                    access_hash: 0,
                    file_reference: vec![],
                    date: 0,
                    sizes: vec![],
                    video_sizes: None,
                    dc_id: 1,
                }
                .into(),
            ),
        }
        .into(),
    );
    s.reply(vec![message(2, "second").into(), m.into()]);
    let mut cfg = config();
    cfg.listener.deletion_mode = ta_config::DeletionMode::Hard;
    assert_eq!(
        run(&store, &s, &cfg, vec![42], false).await.unwrap().edited,
        1
    );
    let old: (String, String) = sqlx::query_as("SELECT media_id,file_path FROM media_versions")
        .fetch_one(&p)
        .await
        .unwrap();
    assert_eq!(old, ("original".into(), "kept.jpg".into()));
    sqlx::raw_sql(
        "INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at)
        SELECT 1,id,'done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP FROM media WHERE account_id=1;",
    )
    .execute(&p)
    .await
    .unwrap();
    sqlx::query("INSERT INTO metadata(key,value) VALUES ('reaction_observed_us:1:42:1','4'),('reaction_observed_us:2:42:1','5')")
        .execute(&p).await.unwrap();
    // Message 2's current media reuses message 1's earlier ID and owns the
    // same transcript key, so deleting message 1 must keep that transcript.
    sqlx::raw_sql(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,downloaded)
        VALUES (1,'original',42,2,'photo',0)",
    )
    .execute(&p)
    .await
    .unwrap();
    let owned: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_transcripts WHERE media_id='original'")
            .fetch_one(&p)
            .await
            .unwrap();
    assert!(owned > 0);
    s.reply(vec![message(2, "second").into(), empty(1)]);
    s.access.borrow_mut().push_back(Ok(true));
    assert_eq!(
        run(&store, &s, &cfg, vec![42], false)
            .await
            .unwrap()
            .deleted,
        1
    );
    let remaining:Vec<String> = sqlx::query_scalar("SELECT key FROM metadata WHERE key IN ('reaction_observed_us:1:42:1','reaction_observed_us:2:42:1')").fetch_all(&p).await.unwrap();
    assert_eq!(remaining, ["reaction_observed_us:2:42:1"]);
    let rows:(i64,i64,i64,i64,i64,i64,i64,i64) = sqlx::query_as("SELECT (SELECT COUNT(*) FROM messages),
        (SELECT COUNT(*) FROM reactions),(SELECT COUNT(*) FROM message_snapshots),(SELECT COUNT(*) FROM media_transcripts),
        (SELECT COUNT(*) FROM media),(SELECT COUNT(*) FROM media_versions),(SELECT COUNT(*) FROM message_versions),
        (SELECT COUNT(*) FROM reaction_history)").fetch_one(&p).await.unwrap();
    assert_eq!(rows, (5, 2, 1, 2, 2, 0, 0, 0));
    let kept: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media_transcripts WHERE media_id='original'")
            .fetch_one(&p)
            .await
            .unwrap();
    assert_eq!(kept, owned);
}

#[tokio::test]
async fn reaction_only_minimal_and_equal_date_flag_fill() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    sqlx::raw_sql(
        "UPDATE messages SET edit_date='2023-11-14 22:13:20.000000' WHERE id=1;
        INSERT INTO reactions(account_id,chat_id,message_id,emoji,count) VALUES(1,42,1,'paid',3);",
    )
    .execute(&p)
    .await
    .unwrap();
    let mut m = message(1, "ignored");
    m.edit_hide = true;
    m.reactions = Some(reactions(true, &[9]));
    s.reply(vec![message(2, "second").into(), m.clone().into()]);
    assert_eq!(
        run(&store, &s, &config(), vec![42], false)
            .await
            .unwrap()
            .edited,
        0
    );
    let row:(String,i32,i64,i64) = sqlx::query_as("SELECT text,edit_hide,
        (SELECT COUNT(*) FROM messages WHERE edit_date IS NOT NULL),(SELECT COUNT(*) FROM reaction_history)
        FROM messages WHERE account_id=1 AND chat_id=42 AND id=1").fetch_one(&p).await.unwrap();
    assert_eq!(row, ("before".into(), 1, 3, 0));
    m.reactions = None;
    s.reply(vec![m.clone().into()]);
    run(&store, &s, &config(), vec![42], false).await.unwrap();
    let tombstone:(i32,i64) = sqlx::query_as("SELECT count,(SELECT COUNT(*) FROM reaction_history) FROM reactions WHERE removed_at IS NOT NULL").fetch_one(&p).await.unwrap();
    assert_eq!(tombstone, (5, 2));
    m.reactions = Some(reactions(false, &[1]));
    s.reply(vec![m.into()]);
    run(&store, &s, &config(), vec![42], false).await.unwrap();
    let revived: (i32, i32) = sqlx::query_as(
        "SELECT count,previous_count FROM reaction_history ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&p)
    .await
    .unwrap();
    assert_eq!(revived, (1, 0));
}

#[tokio::test]
async fn rotation_budget_flood_resume_and_forward_checkpoint() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let mut cfg = config();
    cfg.sync_deletions_edits_days = 0.5;
    cfg.sync_deletions_edits_older_per_run = 1;
    for error in [flood(), ReadError::Disconnected] {
        s.reply(vec![]);
        s.reply(vec![]);
        let stop = matches!(error, ReadError::Flood { .. });
        s.lookups.borrow_mut().push_back(Err(error));
        let r = run(&store, &s, &cfg, vec![43, 42], false).await.unwrap();
        assert_eq!(r.rotation_flood, stop);
        assert_eq!(
            store.rotation(42).await.unwrap(),
            ((!stop).then_some(1), None)
        );
        assert_eq!(store.rotation(43).await.unwrap(), (None, None));
    }
    s.reply(vec![]);
    s.reply(vec![]);
    s.reply(vec![message(1, "wrong peer").into()]);
    run(&store, &s, &cfg, vec![43, 42], false).await.unwrap();
    assert!(store.rotation(42).await.unwrap().1.is_some());
    assert_eq!(store.rotation(43).await.unwrap().0, Some(1));
    let forward: (i64, i32) = sqlx::query_as(
        "SELECT last_message_id,message_count FROM sync_status WHERE account_id=1 AND chat_id=42",
    )
    .fetch_one(&p)
    .await
    .unwrap();
    assert_eq!(forward, (70, 91));
    assert_eq!(
        *s.requests.borrow(),
        vec![
            vec![2],
            vec![2],
            vec![1],
            vec![2],
            vec![2],
            vec![1],
            vec![2],
            vec![2],
            vec![1]
        ]
    );
}

#[tokio::test]
async fn resweep_is_paced_echo_only_resumable_and_scoped() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 2, 20).await.unwrap();
    let s = Synthetic::default();
    let mut cfg = config();
    cfg.sync_deletions_edits = false;
    cfg.listener.reaction_resweep_days = 1.;
    cfg.listener.reaction_resweep_batch_delay_seconds = 0.;
    sqlx::raw_sql("UPDATE messages SET date=CURRENT_TIMESTAMP,is_deleted=1 WHERE id=1;
        WITH RECURSIVE ids(i) AS (SELECT 3 UNION ALL SELECT i+1 FROM ids WHERE i<101)
        INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) SELECT 2,42,i,CURRENT_TIMESTAMP,0,0 FROM ids;
        INSERT INTO metadata(key,value) VALUES('reaction_resweep_cycle_done','untouched');").execute(&p).await.unwrap();
    let update = |id| {
        t::UpdateMessageReactions {
            peer: PeerId::user(42).unwrap().into(),
            msg_id: id,
            top_msg_id: None,
            saved_peer_id: None,
            reactions: reactions(false, &[6]),
        }
        .into()
    };
    s.updates.borrow_mut().extend([
        Ok(t::Updates {
            updates: vec![update(2), update(1)],
            users: vec![],
            chats: vec![],
            date: 0,
            seq: 0,
        }
        .into()),
        Err(flood()),
    ]);
    let r = run(&store, &s, &cfg, vec![42], false).await.unwrap();
    assert_eq!(r.deferred, 1);
    let key = "reaction_resweep_cycle_done_account_2";
    let data: serde_json::Value =
        serde_json::from_str(&store.meta(key).await.unwrap().unwrap()).unwrap();
    assert_eq!(data["partial"]["42"], 100);
    let counts: Vec<(i64, i32)> = sqlx::query_as(
        "SELECT message_id,count FROM reactions WHERE account_id=2 ORDER BY message_id",
    )
    .fetch_all(&p)
    .await
    .unwrap();
    assert_eq!(counts, [(1, 2), (2, 6)]);
    s.updates
        .borrow_mut()
        .push_back(Err(ReadError::Disconnected));
    s.reply(vec![message(1, "no edit on fallback").into()]);
    cfg.listener.reaction_resweep_batch_delay_seconds = 0.01;
    let start = tokio::time::Instant::now();
    run(&store, &s, &cfg, vec![42], false).await.unwrap();
    assert!(start.elapsed() >= std::time::Duration::from_millis(10));
    assert_eq!(*s.requests.borrow(), vec![vec![1]]);
    assert_eq!(store.meta(key).await.unwrap().as_deref(), Some("{}"));
    assert_eq!(
        store
            .meta("reaction_resweep_cycle_done")
            .await
            .unwrap()
            .as_deref(),
        Some("untouched")
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM reactions WHERE account_id=2 AND removed_at IS NOT NULL"
        )
        .fetch_one(&p)
        .await
        .unwrap(),
        1
    );
}

#[tokio::test]
async fn reconciliation_rejects_a_mismatched_account_owner_before_any_write() {
    let (db, _) = fixture().await;
    assert!(Store::new(&db, 1, 10).await.is_ok());
    assert!(Store::new(&db, 1, 999).await.is_err());
}

#[test]
fn channel_evidence_ignores_the_count_and_refuses_a_forbidden_entity() {
    let peer = PeerId::channel(8).unwrap().to_ambient_ref();
    let mut r = t::messages::ChannelMessages {
        inexact: false,
        pts: 1,
        count: 1,
        offset_id_offset: None,
        messages: vec![empty(1)],
        topics: vec![],
        chats: vec![],
        users: vec![],
    };
    let candidate =
        |r: &t::messages::ChannelMessages| wire::batch(peer, &[1], &r.clone().into()).deleted;
    assert_eq!(candidate(&r), [1]);
    // `count` says nothing about a lookup by ids: Telegram may count only the
    // messages that exist, or every message of the channel.
    for count in [0, 900] {
        r.count = count;
        assert_eq!(candidate(&r), [1]);
    }
    r.inexact = true;
    assert!(candidate(&r).is_empty());
    r.inexact = false;
    r.offset_id_offset = Some(1);
    assert!(candidate(&r).is_empty());
    r.offset_id_offset = None;
    r.chats.push(
        t::ChannelForbidden {
            broadcast: false,
            megagroup: true,
            monoforum: false,
            id: 8,
            access_hash: 0,
            title: String::new(),
            until_date: None,
        }
        .into(),
    );
    assert!(candidate(&r).is_empty());
    assert!(!source::accessible(peer, &[], &r.chats));
    assert!(
        wire::batch(peer, &[1], &page(vec![empty(1)]))
            .deleted
            .is_empty()
    );
}

const CHANNEL: i64 = -1_000_000_000_008;

fn posted(id: i32, text: &str) -> t::Message {
    let mut m = message(id, text);
    m.peer_id = PeerId::channel(8).unwrap().into();
    m
}

fn channel_page(count: i32, messages: Vec<e::Message>) -> t::messages::ChannelMessages {
    t::messages::ChannelMessages {
        inexact: false,
        pts: 1,
        count,
        offset_id_offset: None,
        messages,
        topics: vec![],
        chats: vec![],
        users: vec![],
    }
}

async fn channel_fixture() -> (Database, SqlitePool) {
    let (db, p) = fixture().await;
    sqlx::raw_sql(
        "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
           VALUES(1,-1000000000008,'channel','channel',0);
         INSERT INTO messages(account_id,id,chat_id,date,text,is_outgoing,is_pinned)
           SELECT 1,id,-1000000000008,CURRENT_TIMESTAMP,'before',0,0
           FROM (SELECT 1 id UNION SELECT 2 UNION SELECT 3);",
    )
    .execute(&p)
    .await
    .unwrap();
    (db, p)
}

async fn channel_states(p: &SqlitePool) -> Vec<(i64, i64, String)> {
    sqlx::query_as("SELECT id,is_deleted,text FROM messages WHERE chat_id=$1 ORDER BY id")
        .bind(CHANNEL)
        .fetch_all(p)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_channel_deletion_is_recorded_whatever_the_count_says() {
    for count in [2, 900] {
        let (db, p) = channel_fixture().await;
        let store = Store::new(&db, 1, 10).await.unwrap();
        let s = Synthetic::default();
        s.lookups.borrow_mut().push_back(Ok(channel_page(
            count,
            vec![
                posted(3, "before").into(),
                empty(2),
                posted(1, "before").into(),
            ],
        )
        .into()));
        s.access.borrow_mut().push_back(Ok(true));
        s.lookups
            .borrow_mut()
            .push_back(Ok(channel_page(count, vec![empty(2)]).into()));
        let r = run(&store, &s, &config(), vec![CHANNEL], false)
            .await
            .unwrap();
        assert_eq!((r.deleted, r.unknown), (1, 0), "count {count}");
        // The second lookup comes after the access check, or it proves nothing.
        assert!(s.lookups.borrow().is_empty());
        assert_eq!(*s.calls.borrow(), ["lookup", "access", "lookup"]);
        let deleted: Vec<_> = channel_states(&p).await.iter().map(|m| m.1).collect();
        assert_eq!(deleted, [0, 1, 0]);
    }
}

#[tokio::test]
async fn a_flood_wait_in_the_second_lookup_records_no_deletion() {
    for mode in [ta_config::DeletionMode::Soft, ta_config::DeletionMode::Hard] {
        let (db, p) = channel_fixture().await;
        let store = Store::new(&db, 1, 10).await.unwrap();
        let s = Synthetic::default();
        let missing = channel_page(3, vec![empty(3), empty(2), empty(1)]);
        s.lookups.borrow_mut().push_back(Ok(missing.into()));
        s.access.borrow_mut().push_back(Ok(true));
        s.lookups.borrow_mut().push_back(Err(ReadError::Flood {
            seconds: 4000,
            premium: false,
        }));
        let mut cfg = config();
        cfg.listener.deletion_mode = mode;
        let r = run(&store, &s, &cfg, vec![CHANNEL], false).await.unwrap();
        assert!(s.lookups.borrow().is_empty());
        assert_eq!((r.deleted, r.failed_batches), (0, 1));
        let left: Vec<_> = channel_states(&p).await.iter().map(|m| m.1).collect();
        assert_eq!(left, [0, 0, 0]);
    }
}

#[tokio::test]
async fn an_incomplete_channel_reply_records_no_deletion() {
    let live = |id| e::Message::from(posted(id, "before"));
    let mut inexact = channel_page(3, vec![live(3), empty(2), live(1)]);
    inexact.inexact = true;
    for reply in [
        channel_page(3, vec![live(3), empty(2)]),
        channel_page(3, vec![live(3), live(1), empty(2)]),
        inexact,
    ] {
        let (db, p) = channel_fixture().await;
        let store = Store::new(&db, 1, 10).await.unwrap();
        let s = Synthetic::default();
        s.lookups.borrow_mut().push_back(Ok(reply.into()));
        let mut cfg = config();
        cfg.listener.deletion_mode = ta_config::DeletionMode::Hard;
        let r = run(&store, &s, &cfg, vec![CHANNEL], false).await.unwrap();
        assert_eq!(r.deleted, 0);
        assert!(channel_states(&p).await.iter().all(|m| m.1 == 0));
        assert_eq!(channel_states(&p).await.len(), 3);
    }
}

#[test]
fn a_pin_search_still_needs_its_whole_count() {
    let peer = PeerId::channel(8).unwrap().to_ambient_ref();
    let pins = |count| {
        wire::pins(
            peer,
            &channel_page(count, vec![posted(1, "").into()]).into(),
        )
    };
    assert_eq!(pins(1), Some(BTreeSet::from([1])));
    assert_eq!(pins(2), None);
}

#[tokio::test]
async fn partial_rich_and_older_edits_do_not_displace_full_content() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let mut m = message(1, "");
    m.rich_message = Some(
        t::RichMessage {
            rtl: false,
            part: true,
            photos: vec![],
            documents: vec![],
            blocks: vec![
                t::PageBlockParagraph {
                    text: t::TextPlain { text: "bef".into() }.into(),
                }
                .into(),
            ],
        }
        .into(),
    );
    s.rich.borrow_mut().push_back(Err(ReadError::Disconnected));
    s.reply(vec![m.clone().into()]);
    assert_eq!(
        run(&store, &s, &config(), vec![42], false)
            .await
            .unwrap()
            .edited,
        0
    );
    let Some(e::RichMessage::Message(tree)) = &mut m.rich_message else {
        unreachable!()
    };
    tree.part = false;
    s.reply(vec![m.into()]);
    assert_eq!(
        run(&store, &s, &config(), vec![42], false)
            .await
            .unwrap()
            .edited,
        1
    );
    let mut old = message(1, "obsolete");
    old.edit_date = Some(1_600_000_000);
    s.reply(vec![old.into()]);
    assert_eq!(
        run(&store, &s, &config(), vec![42], false)
            .await
            .unwrap()
            .edited,
        0
    );
    let row: (String, String) = sqlx::query_as(
        "SELECT text,raw_data FROM messages WHERE account_id=1 AND chat_id=42 AND id=1",
    )
    .fetch_one(&p)
    .await
    .unwrap();
    assert_eq!(row.0, "bef");
    assert!(row.1.contains("rich_message"));
}

#[tokio::test]
async fn pin_write_failure_restores_old_set() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    sqlx::raw_sql(
        "CREATE TRIGGER refuse_pin BEFORE UPDATE OF is_pinned ON messages WHEN NEW.id=2
        BEGIN SELECT RAISE(ABORT,'synthetic failure'); END;",
    )
    .execute(&p)
    .await
    .unwrap();
    assert!(store.pins(42, BTreeSet::from([2])).await.is_err());
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT id FROM messages WHERE account_id=1 AND chat_id=42 AND is_pinned=1"
        )
        .fetch_one(&p)
        .await
        .unwrap(),
        1
    );
}

#[tokio::test]
async fn legacy_photo_replaced_with_caption_does_not_keep_the_old_file_current() {
    let (db, pool) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    sqlx::query(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,file_name,file_path,downloaded)
         VALUES(1,'legacy',42,1,'photo','9007199254740993.jpg','kept.jpg',1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut m = message(1, "new photo");
    m.media = Some(
        t::MessageMediaPhoto {
            spoiler: false,
            live_photo: false,
            ttl_seconds: None,
            video: None,
            photo: Some(
                t::Photo {
                    has_stickers: false,
                    id: 9007199254740994,
                    access_hash: 0,
                    file_reference: vec![],
                    date: 0,
                    sizes: vec![],
                    video_sizes: None,
                    dc_id: 1,
                }
                .into(),
            ),
        }
        .into(),
    );
    let source = Synthetic::default();
    for expected in [1, 0] {
        source.reply(vec![message(2, "second").into(), m.clone().into()]);
        let changes = run(&store, &source, &config(), vec![42], false)
            .await
            .unwrap();
        assert_eq!(changes.edited, expected);
    }
    let current: (String, Option<String>, i32) = sqlx::query_as(
        "SELECT text,telegram_file_id,downloaded FROM messages m JOIN media f
         ON m.account_id=f.account_id AND m.chat_id=f.chat_id AND m.id=f.message_id
         WHERE m.account_id=1 AND m.chat_id=42 AND m.id=1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        current,
        ("new photo".into(), Some("9007199254740994".into()), 0)
    );
    let kept: Vec<String> = sqlx::query_scalar(
        "SELECT file_path FROM media_versions WHERE account_id=1 AND chat_id=42
         AND message_id=1 AND telegram_file_id='9007199254740993' AND downloaded=1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(kept, ["kept.jpg"]);
}

// A failed write skips its batch, and the next read stops the pass if the
// database is gone. The last, short batch must get that read too.
#[tokio::test]
async fn a_database_lost_on_the_last_batch_fails_the_pass() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    s.reply(vec![message(1, "after").into()]);
    *s.lost.borrow_mut() = Some(p);
    assert!(
        run(&store, &s, &config(), vec![42, 43], false)
            .await
            .is_err()
    );
    assert_eq!(
        s.requests.borrow().len(),
        1,
        "the next chat was still checked"
    );
}

/// Messages 3 and 5 hold a damaged value and message 6 an old version that the
/// database refuses. The other edits and the deletion of the batch are saved.
async fn damaged_rows_cost_only_themselves(db: &Database, refuse: &'static str) {
    let seed = "INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned,raw_data)
          VALUES(1,42,3,CURRENT_TIMESTAMP,'before',0,0,'[1]'),(1,42,4,CURRENT_TIMESTAMP,'before',0,0,NULL),
          (1,42,5,CURRENT_TIMESTAMP,'before',0,0,'{'),(1,42,6,CURRENT_TIMESTAMP,'before',0,0,NULL),
          (1,42,7,CURRENT_TIMESTAMP,'before',0,0,NULL)";
    for sql in [seed, refuse] {
        match db {
            Database::Sqlite(p) => sqlx::raw_sql(sql).execute(p).await.map(drop),
            Database::Postgres(p) => sqlx::raw_sql(sql).execute(p).await.map(drop),
        }
        .unwrap();
    }
    let store = Store::new(db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    // Telegram answers every requested id in order. Only then is an empty
    // entry a deletion. Message 1 has no edit.
    let mut page: Vec<e::Message> = (3..=7)
        .rev()
        .map(|id| message(id, "after").into())
        .collect();
    let mut unedited = message(1, "before");
    unedited.edit_date = None;
    page.extend([empty(2), unedited.into()]);
    s.reply(page);
    s.access.borrow_mut().push_back(Ok(true));
    let r = run(&store, &s, &config(), vec![42], false).await.unwrap();
    assert_eq!((r.failed_batches, r.edited, r.deleted), (0, 3, 1));
    const READ: &str =
        "SELECT id FROM messages WHERE account_id=1 AND chat_id=42 AND text='after' ORDER BY id";
    const VERSIONS: &str = "SELECT message_id FROM message_versions ORDER BY message_id";
    let mut found: Vec<Vec<i64>> = vec![];
    for sql in [READ, VERSIONS] {
        found.push(
            match db {
                Database::Sqlite(p) => sqlx::query_scalar(sql).fetch_all(p).await,
                Database::Postgres(p) => sqlx::query_scalar(sql).fetch_all(p).await,
            }
            .unwrap(),
        );
    }
    assert_eq!(found, [vec![4, 6, 7], vec![4, 7]]);
}

#[tokio::test]
async fn a_damaged_row_does_not_undo_its_batch() {
    let (db, _) = fixture().await;
    let refuse = "CREATE TRIGGER no_version BEFORE INSERT ON message_versions
        WHEN NEW.message_id=6 BEGIN SELECT RAISE(ABORT,'synthetic'); END";
    damaged_rows_cost_only_themselves(&db, refuse).await;
}

#[tokio::test]
async fn a_failed_batch_write_does_not_end_the_recent_scan() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    sqlx::raw_sql(
        "WITH RECURSIVE ids(i) AS (SELECT 3 UNION ALL SELECT i+1 FROM ids WHERE i<101)
        INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
            SELECT 1,42,i,CURRENT_TIMESTAMP,0,0 FROM ids;
        CREATE TRIGGER reject BEFORE UPDATE OF text ON messages WHEN NEW.id=101
            BEGIN SELECT RAISE(ABORT,'constraint'); END;",
    )
    .execute(&p)
    .await
    .unwrap();
    s.reply(vec![message(101, "rejected").into()]);
    s.reply(vec![message(1, "after").into()]);
    let r = run(&store, &s, &config(), vec![42], false).await.unwrap();
    assert_eq!((r.checked, r.edited, r.failed_batches), (101, 1, 1));
    let text: String =
        sqlx::query_scalar("SELECT text FROM messages WHERE account_id=1 AND chat_id=42 AND id=1")
            .fetch_one(&p)
            .await
            .unwrap();
    assert_eq!(text, "after");
}

#[tokio::test]
async fn a_rejected_pin_write_does_not_block_later_chats() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let cfg = Config::from_map([("SYNC_DELETIONS_EDITS", "false")]).unwrap();
    sqlx::raw_sql(
        "CREATE TRIGGER reject BEFORE UPDATE OF is_pinned ON messages WHEN NEW.chat_id=43
            BEGIN SELECT RAISE(ABORT,'constraint'); END;",
    )
    .execute(&p)
    .await
    .unwrap();
    s.pins
        .borrow_mut()
        .extend([Ok(page(vec![])), Ok(page(vec![message(2, "").into()]))]);
    let r = run(&store, &s, &cfg, vec![43, 42], true).await.unwrap();
    assert_eq!(r.failed_batches, 1);
    let pinned: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT chat_id,id FROM messages WHERE account_id=1 AND is_pinned=1 ORDER BY chat_id,id",
    )
    .fetch_all(&p)
    .await
    .unwrap();
    assert_eq!(pinned, [(42, 2), (43, 1)]);
}

#[tokio::test]
async fn reconciliation_keeps_a_newer_committed_reaction_receipt() {
    let (db, p) = fixture().await;
    let s = Synthetic::default();
    // Live receipts newer than these reads: one in history, one as a stamp.
    sqlx::raw_sql(
        "INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,previous_count,observed_at,source)
            VALUES(1,42,1,'paid',2,NULL,'2999-01-01 00:00:00.000000','listener');
        INSERT INTO metadata(key,value) VALUES('reaction_observed_us:1:43:1','32503680000000000.500');
        UPDATE messages SET date=CURRENT_TIMESTAMP WHERE chat_id=43;",
    )
    .execute(&p)
    .await
    .unwrap();
    let store = Store::new(&db, 1, 10).await.unwrap();
    let mut stale = message(1, "before");
    stale.reactions = Some(reactions(false, &[1]));
    s.reply(vec![stale.into()]);
    run(&store, &s, &config(), vec![42], false).await.unwrap();
    s.updates.borrow_mut().push_back(Ok(t::Updates {
        updates: vec![
            t::UpdateMessageReactions {
                peer: PeerId::user(43).unwrap().into(),
                msg_id: 1,
                top_msg_id: None,
                saved_peer_id: None,
                reactions: reactions(false, &[9]),
            }
            .into(),
        ],
        users: vec![],
        chats: vec![],
        date: 0,
        seq: 0,
    }
    .into()));
    let mut cfg = config();
    cfg.sync_deletions_edits = false;
    cfg.listener.reaction_resweep_days = 1.;
    cfg.listener.reaction_resweep_batch_delay_seconds = 0.;
    run(&store, &s, &cfg, vec![43], false).await.unwrap();
    let kept: Vec<(i64, i32, i64)> = sqlx::query_as(
        "SELECT chat_id,count,(SELECT COUNT(*) FROM reaction_history h WHERE h.account_id=1
            AND h.chat_id=r.chat_id AND h.message_id=1)
         FROM reactions r WHERE account_id=1 AND message_id=1 ORDER BY chat_id",
    )
    .fetch_all(&p)
    .await
    .unwrap();
    assert_eq!(kept, [(42, 2, 1), (43, 2, 0)]);
    // A read that changes nothing leaves its receipt for later live writes.
    let other = Store::new(&db, 2, 20).await.unwrap();
    for _ in 0..2 {
        let mut same = message(1, "before");
        same.reactions = Some(reactions(false, &[2]));
        s.reply(vec![same.into()]);
        run(&other, &s, &config(), vec![42], false).await.unwrap();
    }
    let stamp: String =
        sqlx::query_scalar("SELECT value FROM metadata WHERE key='reaction_observed_us:2:42:1'")
            .fetch_one(&p)
            .await
            .unwrap();
    assert!(stamp.parse::<i64>().unwrap() > 1_700_000_000_000_000);
}

#[tokio::test]
async fn a_failed_rotation_batch_does_not_stop_older_batches() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let mut cfg = config();
    cfg.sync_deletions_edits_days = 0.5;
    cfg.sync_deletions_edits_older_per_run = 101;
    sqlx::raw_sql(
        "WITH RECURSIVE ids(i) AS (SELECT 3 UNION ALL SELECT i+1 FROM ids WHERE i<102)
        INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
            SELECT 1,42,i,'2020-01-01 00:00:00.000000',0,0 FROM ids;
        CREATE TRIGGER reject BEFORE UPDATE OF text ON messages WHEN NEW.id=102
            BEGIN SELECT RAISE(ABORT,'constraint'); END;",
    )
    .execute(&p)
    .await
    .unwrap();
    s.reply(vec![]);
    s.reply(vec![message(102, "rejected").into()]);
    s.reply(vec![message(1, "after").into()]);
    let r = run(&store, &s, &cfg, vec![42], false).await.unwrap();
    assert_eq!((r.edited, r.failed_batches), (1, 1));
    let text: String =
        sqlx::query_scalar("SELECT text FROM messages WHERE account_id=1 AND chat_id=42 AND id=1")
            .fetch_one(&p)
            .await
            .unwrap();
    assert_eq!(text, "after");
}

// 9.x leaves a chat whose reaction write failed out of the cycle's done set
// (telegram_backup.py:4225-4236), so a deferred cycle comes back to it.
#[tokio::test]
async fn a_rejected_reaction_write_leaves_the_chat_for_the_deferred_cycle() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let mut cfg = config();
    cfg.sync_deletions_edits = false;
    cfg.listener.reaction_resweep_days = 1.;
    cfg.listener.reaction_resweep_batch_delay_seconds = 0.;
    sqlx::raw_sql(
        "CREATE TRIGGER reject BEFORE INSERT ON reactions WHEN NEW.chat_id=42
            BEGIN SELECT RAISE(ABORT,'constraint'); END;",
    )
    .execute(&p)
    .await
    .unwrap();
    let updates = |chat| {
        Ok(t::Updates {
            updates: vec![
                t::UpdateMessageReactions {
                    peer: PeerId::user(chat).unwrap().into(),
                    msg_id: 2,
                    top_msg_id: None,
                    saved_peer_id: None,
                    reactions: reactions(false, &[6]),
                }
                .into(),
            ],
            users: vec![],
            chats: vec![],
            date: 0,
            seq: 0,
        }
        .into())
    };
    s.updates.borrow_mut().extend([updates(42), Err(flood())]);
    let r = run(&store, &s, &cfg, vec![42, 43], false).await.unwrap();
    assert_eq!((r.failed_batches, r.deferred), (1, 1));
    let data: serde_json::Value = serde_json::from_str(
        &store
            .meta("reaction_resweep_cycle_done")
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(data["done"], serde_json::json!([]));
    sqlx::raw_sql("DROP TRIGGER reject")
        .execute(&p)
        .await
        .unwrap();
    s.updates.borrow_mut().extend([updates(42), updates(43)]);
    run(&store, &s, &cfg, vec![42, 43], false).await.unwrap();
    let counts: Vec<(i64, i32)> = sqlx::query_as(
        "SELECT chat_id,count FROM reactions WHERE account_id=1 AND message_id=2 ORDER BY chat_id",
    )
    .fetch_all(&p)
    .await
    .unwrap();
    assert_eq!(counts, [(42, 6), (43, 6)]);
}

#[tokio::test]
async fn a_rejected_reaction_write_does_not_stop_the_resweep() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let mut cfg = config();
    cfg.sync_deletions_edits = false;
    cfg.listener.reaction_resweep_days = 1.;
    cfg.listener.reaction_resweep_batch_delay_seconds = 0.;
    sqlx::raw_sql(
        "CREATE TRIGGER reject BEFORE INSERT ON reactions WHEN NEW.chat_id=42
            BEGIN SELECT RAISE(ABORT,'constraint'); END;",
    )
    .execute(&p)
    .await
    .unwrap();
    let updates = |chat| {
        Ok(t::Updates {
            updates: vec![
                t::UpdateMessageReactions {
                    peer: PeerId::user(chat).unwrap().into(),
                    msg_id: 2,
                    top_msg_id: None,
                    saved_peer_id: None,
                    reactions: reactions(false, &[6]),
                }
                .into(),
            ],
            users: vec![],
            chats: vec![],
            date: 0,
            seq: 0,
        }
        .into())
    };
    s.updates.borrow_mut().extend([updates(42), updates(43)]);
    let r = run(&store, &s, &cfg, vec![42, 43], false).await.unwrap();
    assert_eq!(r.failed_batches, 1);
    let counts: Vec<(i64, i32)> =
        sqlx::query_as("SELECT chat_id,count FROM reactions WHERE account_id=1 AND message_id=2")
            .fetch_all(&p)
            .await
            .unwrap();
    assert_eq!(counts, [(43, 6)]);
}

fn reaction_updates(chat: i64, id: i32) -> ReadResult<e::Updates> {
    Ok(t::Updates {
        updates: vec![
            t::UpdateMessageReactions {
                peer: PeerId::user(chat).unwrap().into(),
                msg_id: id,
                top_msg_id: None,
                saved_peer_id: None,
                reactions: reactions(false, &[6]),
            }
            .into(),
        ],
        users: vec![],
        chats: vec![],
        date: 0,
        seq: 0,
    }
    .into())
}

// 9.x leaves any chat that raised out of the cycle's done set
// (telegram_backup.py:4225-4236), a failed read as much as a failed write.
#[tokio::test]
async fn a_failed_reaction_read_leaves_the_chat_for_the_deferred_cycle() {
    let (db, _) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let mut cfg = config();
    cfg.sync_deletions_edits = false;
    cfg.listener.reaction_resweep_days = 1.;
    cfg.listener.reaction_resweep_batch_delay_seconds = 0.;
    s.updates
        .borrow_mut()
        .extend([Err(ReadError::Disconnected), Err(flood())]);
    s.lookups
        .borrow_mut()
        .push_back(Err(ReadError::Disconnected));
    let r = run(&store, &s, &cfg, vec![42, 43], false).await.unwrap();
    assert_eq!((r.failed_batches, r.deferred), (1, 1));
    let data: serde_json::Value = serde_json::from_str(
        &store
            .meta("reaction_resweep_cycle_done")
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(data["done"], serde_json::json!([]));
    assert_eq!(data["partial"], serde_json::json!({"43": 0}));
}

// A batch that did not land is read again: a later flood in the same chat
// saves the resume point at that batch, not past it.
#[tokio::test]
async fn a_flood_after_a_failed_batch_resumes_at_the_failed_batch() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let mut cfg = config();
    cfg.sync_deletions_edits = false;
    cfg.listener.reaction_resweep_days = 1.;
    cfg.listener.reaction_resweep_batch_delay_seconds = 0.;
    sqlx::raw_sql(
        "UPDATE messages SET date=CURRENT_TIMESTAMP WHERE account_id=1 AND chat_id=42;
        WITH RECURSIVE ids(i) AS (SELECT 3 UNION ALL SELECT i+1 FROM ids WHERE i<101)
        INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) SELECT 1,42,i,CURRENT_TIMESTAMP,0,0 FROM ids;
        CREATE TRIGGER reject BEFORE INSERT ON reactions WHEN NEW.chat_id=42
            BEGIN SELECT RAISE(ABORT,'constraint'); END;",
    )
    .execute(&p)
    .await
    .unwrap();
    s.updates
        .borrow_mut()
        .extend([reaction_updates(42, 2), Err(flood())]);
    let r = run(&store, &s, &cfg, vec![42], false).await.unwrap();
    assert_eq!((r.failed_batches, r.deferred), (1, 1));
    let data: serde_json::Value = serde_json::from_str(
        &store
            .meta("reaction_resweep_cycle_done")
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(data["partial"], serde_json::json!({"42": 0}));
}

/// An unreadable cycle starts again from its first chat and says so. The end
/// of a cycle and a cycle of other settings are no failure.
#[tokio::test]
async fn an_unreadable_reaction_cycle_is_logged() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 2, 20).await.unwrap();
    let mut cfg = config();
    cfg.listener.reaction_resweep_days = 1.;
    let key = "reaction_resweep_cycle_done_account_2";
    let log = ta_say::capture();
    let line = "WARNING - telegram_archive.telegram_backup - Could not load reaction resweep cycle state: ";
    for (value, expected) in [
        ("not json", vec![format!("{line}it is not valid JSON")]),
        ("{}", vec![]),
        (r#"{"days":9,"saved_at":"2026-01-01T00:00:00"}"#, vec![]),
        (r#"{"days":1,"saved_at":"2026-01-01T00:00:00"}"#, vec![]),
        (
            r#"{"days":1,"saved_at":"yesterday"}"#,
            vec![format!("{line}it has no valid time")],
        ),
        (
            r#"{"days":1,"saved_at":"9999-01-01T00:00:00","done":"all"}"#,
            vec![format!("{line}its list of chats is not valid")],
        ),
    ] {
        store.save_meta(key, value.into()).await.unwrap();
        cycle::Cycle::load(&store, &cfg.listener).await;
        assert_eq!(log.take(), expected, "{value}");
    }
    p.close().await;
    cycle::Cycle::load(&store, &cfg.listener).await;
    assert_eq!(
        log.take(),
        [format!("{line}{}", ta_backup::Error::Disconnected)]
    );
}

/// Any key but the row id says nothing about the counter of PostgreSQL.
#[tokio::test]
async fn a_reaction_row_that_collides_is_logged() {
    let (db, p) = fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let mut cfg = config();
    cfg.sync_deletions_edits = false;
    cfg.listener.reaction_resweep_days = 1.;
    cfg.listener.reaction_resweep_batch_delay_seconds = 0.;
    // The fixture's reaction to message 1 has the count 2.
    sqlx::raw_sql("CREATE UNIQUE INDEX used ON reactions(account_id,chat_id,count)")
        .execute(&p)
        .await
        .unwrap();
    s.updates.borrow_mut().push_back(Ok(t::Updates {
        updates: vec![
            t::UpdateMessageReactions {
                peer: PeerId::user(42).unwrap().into(),
                msg_id: 2,
                top_msg_id: None,
                saved_peer_id: None,
                reactions: reactions(false, &[2]),
            }
            .into(),
        ],
        users: vec![],
        chats: vec![],
        date: 0,
        seq: 0,
    }
    .into()));
    let log = ta_say::capture();
    let r = run(&store, &s, &cfg, vec![42], false).await.unwrap();
    assert_eq!(r.failed_batches, 1);
    let line = "WARNING - telegram_archive.db.adapter - A reaction is already stored with the same key; this batch is not stored";
    assert_eq!(log.take().iter().filter(|l| *l == line).count(), 1);
}

/// Two chats with one recent and one old message each. In the first chat one
/// stored value cannot be read, so its check fails with a database error.
async fn first_chat_unreadable(sql: &'static str) -> (Database, SqlitePool) {
    let (db, pool) = fixture().await;
    sqlx::raw_sql(
        "DELETE FROM reactions; DELETE FROM messages; DELETE FROM sync_status; DELETE FROM chats;
         INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES(1,42,'a','private',0),(1,43,'b','private',0);
         INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
            SELECT 1,c.id,m.id,m.date,0,0 FROM chats c,
            (SELECT 7 AS id,datetime('now') AS date UNION SELECT 3,'2020-01-01 00:00:00') m;
         INSERT INTO sync_status(account_id,chat_id,last_message_id,message_count) VALUES(1,42,7,2),(1,43,7,2)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::raw_sql(sql).execute(&pool).await.unwrap();
    (db, pool)
}

async fn passes(pool: &SqlitePool) -> Vec<(i64, bool)> {
    sqlx::query_as(
        "SELECT chat_id,full_sync_completed_at IS NOT NULL FROM sync_status ORDER BY chat_id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

const RECENT: &str = "UPDATE messages SET id=7.5 WHERE chat_id=42 AND id=7";
const OLD: &str = "UPDATE messages SET id=3.5 WHERE chat_id=42 AND id=3";
const CURSOR: &str = "UPDATE sync_status SET full_sync_cursor='x' WHERE chat_id=42";

#[tokio::test]
async fn an_unreadable_chat_does_not_stop_the_edit_check_or_the_rotation() {
    let cfg = Config::from_map([
        ("SYNC_DELETIONS_EDITS", "true"),
        ("SYNC_DELETIONS_EDITS_DAYS", "30"),
        ("SYNC_DELETIONS_EDITS_OLDER_PER_RUN", "1000"),
    ])
    .unwrap();
    for (name, broken, requests) in [
        ("edit check", RECENT, &[vec![7], vec![3]][..]),
        ("rotation state", CURSOR, &[vec![7], vec![7], vec![3]]),
        ("rotation", OLD, &[vec![7], vec![7], vec![3]]),
    ] {
        for pins in [false, true] {
            let (db, pool) = first_chat_unreadable(broken).await;
            let store = Store::new(&db, 1, 10).await.unwrap();
            let source = Synthetic::default();
            for _ in requests {
                source.reply(vec![]);
            }
            for _ in 0..2 {
                source.pins.borrow_mut().push_back(Ok(page(vec![])));
            }
            let changes = run(&store, &source, &cfg, vec![42, 43], pins)
                .await
                .unwrap();
            assert_eq!(*source.requests.borrow(), requests, "{name}");
            assert!(changes.failed_batches > 0, "{name}");
            assert_eq!(passes(&pool).await, [(42, false), (43, true)], "{name}");
        }
    }
}

#[tokio::test]
async fn an_unreadable_chat_does_not_stop_the_reaction_check_and_is_not_done() {
    let cfg = Config::from_map([
        ("REACTION_RESWEEP_DAYS", "30"),
        ("REACTION_RESWEEP_BATCH_DELAY_SECONDS", "0"),
    ])
    .unwrap();
    let (db, pool) = first_chat_unreadable(RECENT).await;
    // A third chat waits after a flood, so the progress of the cycle is kept.
    sqlx::raw_sql(
        "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES(1,44,'c','private',0);
         INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
            VALUES(1,44,7,datetime('now'),0,0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let store = Store::new(&db, 1, 10).await.unwrap();
    let source = Synthetic::default();
    source
        .updates
        .borrow_mut()
        .extend([reaction_updates(43, 7), Err(flood())]);
    let changes = run(&store, &source, &cfg, vec![42, 43, 44], false)
        .await
        .unwrap();
    assert_eq!((changes.failed_batches, changes.deferred), (1, 1));
    assert!(source.updates.borrow().is_empty());
    let kept = store
        .meta("reaction_resweep_cycle_done")
        .await
        .unwrap()
        .unwrap();
    let kept: serde_json::Value = serde_json::from_str(&kept).unwrap();
    assert_eq!(kept["done"], serde_json::json!([43]));
}

fn labelled(id: i32, text: &str) -> t::Message {
    let mut m = posted(id, text);
    m.restriction_reason = Some(vec![
        t::RestrictionReason {
            platform: "all".into(),
            reason: "synthetic".into(),
            text: String::new(),
        }
        .into(),
    ]);
    m
}

/// 9.16.0 never reads the label (telegram_backup.py:3867-3988).
#[tokio::test]
async fn a_message_with_a_restriction_label_is_present_and_blocks_nothing() {
    let (db, p) = channel_fixture().await;
    let store = Store::new(&db, 1, 10).await.unwrap();
    let s = Synthetic::default();
    let mut m = labelled(3, "after");
    m.reactions = Some(reactions(false, &[5]));
    s.lookups.borrow_mut().push_back(Ok(channel_page(
        3,
        vec![m.into(), empty(2), posted(1, "before").into()],
    )
    .into()));
    s.access.borrow_mut().push_back(Ok(true));
    s.lookups
        .borrow_mut()
        .push_back(Ok(channel_page(1, vec![empty(2)]).into()));
    let r = run(&store, &s, &config(), vec![CHANNEL], false)
        .await
        .unwrap();
    // The text of message 1 is the stored one, so only message 3 is an edit.
    assert_eq!((r.edited, r.deleted, r.unknown), (1, 1, 0));
    let states = channel_states(&p).await;
    assert_eq!(states[1].1, 1);
    assert_eq!(states[2], (3, 0, "after".into()));
    let count: i32 =
        sqlx::query_scalar("SELECT count FROM reactions WHERE chat_id=$1 AND message_id=3")
            .bind(CHANNEL)
            .fetch_one(&p)
            .await
            .unwrap();
    assert_eq!(count, 5);
}
