// SPDX-License-Identifier: GPL-3.0-or-later
use grammers_session::updates::State;
use serde_json::Value;
use sqlx::SqlitePool;
use std::{collections::VecDeque, future::pending};
use ta_backup::{Client, Document, Folder, Message, Result, User};
use ta_config::Config;
use ta_db::Database;
use ta_listener::{Listener, ScopeReload, Source};
use ta_telegram::{
    PeerId, UpdateAndPeers,
    tl::{enums as e, types as t},
};

struct Offline;
impl Client for Offline {
    async fn dialogs(&mut self, _: bool) -> Result<Vec<User>> {
        panic!()
    }
    async fn history(&mut self, _: i64, _: i64) -> Result<()> {
        panic!()
    }
    fn history_observed_at(&self) -> chrono::NaiveDateTime {
        unreachable!("a listener never returns history rows")
    }
    async fn next_message(&mut self) -> Result<Option<Message>> {
        panic!()
    }
    async fn pinned(&mut self, _: i64, _: usize) -> Result<Vec<i64>> {
        panic!()
    }
    async fn folders(&mut self) -> Result<Vec<Folder>> {
        panic!()
    }
    async fn download(&mut self, _: i64, _: i64, doc: &Document) -> Result<Vec<u8>> {
        assert_eq!(doc.id, 12345);
        Ok(vec![1, 2, 3])
    }
}
async fn setup(config: &Config) -> (Listener<'_>, SqlitePool) {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let listener = Listener::open(db.clone(), config.for_account(1).unwrap(), 100)
        .await
        .unwrap();
    let Database::Sqlite(pool) = db else { panic!() };
    (listener, pool)
}
fn batch(updates: Vec<e::Update>) -> UpdateAndPeers {
    (
        updates
            .into_iter()
            .map(|u| {
                (
                    u,
                    State {
                        date: 10,
                        seq: 1,
                        message_box: None,
                    },
                )
            })
            .collect(),
        vec![],
        vec![],
    )
}
fn msg(chat: i64, id: i32, text: &str) -> t::Message {
    t::Message {
        id,
        peer_id: PeerId::from_bot_api_dialog_id(chat).unwrap().into(),
        date: 40,
        message: text.into(),
        out: false,
        mentioned: false,
        media_unread: false,
        silent: false,
        post: false,
        from_scheduled: false,
        legacy: false,
        edit_hide: false,
        pinned: false,
        noforwards: false,
        invert_media: false,
        offline: false,
        video_processing_pending: false,
        paid_suggested_post_stars: false,
        paid_suggested_post_ton: false,
        from_id: None,
        from_boosts_applied: None,
        from_rank: None,
        saved_peer_id: None,
        fwd_from: None,
        via_bot_id: None,
        via_business_bot_id: None,
        guestchat_via_from: None,
        reply_to: None,
        media: None,
        reply_markup: None,
        entities: None,
        views: None,
        forwards: None,
        replies: None,
        edit_date: None,
        post_author: None,
        grouped_id: None,
        reactions: None,
        restriction_reason: None,
        ttl_period: None,
        quick_reply_shortcut_id: None,
        effect: None,
        factcheck: None,
        report_delivery_until_date: None,
        paid_message_stars: None,
        suggested_post: None,
        schedule_repeat_period: None,
        summary_from_language: None,
        rich_message: None,
    }
}
fn new(m: t::Message) -> e::Update {
    t::UpdateNewMessage {
        message: m.into(),
        pts: 3,
        pts_count: 1,
    }
    .into()
}
fn edit(mut m: t::Message, stamp: i32) -> e::Update {
    m.edit_date = Some(stamp);
    t::UpdateEditMessage {
        message: m.into(),
        pts: 4,
        pts_count: 1,
    }
    .into()
}
fn delete(ids: &[i32]) -> e::Update {
    t::UpdateDeleteMessages {
        messages: ids.to_vec(),
        pts: 3,
        pts_count: 1,
    }
    .into()
}
fn aggregate(n: i32, min: bool) -> e::MessageReactions {
    t::MessageReactions {
        min,
        can_see_list: false,
        reactions_as_tags: false,
        recent_reactions: None,
        top_reactors: None,
        results: if n == 0 {
            vec![]
        } else {
            vec![
                t::ReactionCount {
                    chosen_order: None,
                    reaction: t::ReactionCustomEmoji { document_id: 99 }.into(),
                    count: n,
                }
                .into(),
            ]
        },
    }
    .into()
}
fn react(n: i32, min: bool) -> e::Update {
    t::UpdateMessageReactions {
        peer: t::PeerUser { user_id: 7 }.into(),
        msg_id: 2,
        top_msg_id: None,
        saved_peer_id: None,
        reactions: aggregate(n, min),
    }
    .into()
}
async fn scalar(pool: &SqlitePool, q: &'static str) -> i64 {
    sqlx::query_scalar(q).fetch_one(pool).await.unwrap()
}
async fn meta(pool: &SqlitePool, k: &str) -> String {
    sqlx::query_scalar("SELECT value FROM metadata WHERE key=$1")
        .bind(k)
        .fetch_one(pool)
        .await
        .unwrap()
}
fn config(pairs: &[(&str, &str)]) -> Config {
    Config::from_map(pairs.iter().copied()).unwrap()
}

/// The old version of message 2 can never be stored, and every edit is.
async fn a_version_that_fails_costs_only_itself(db: Database, refuse: &'static str) {
    let config = config(&[]);
    let mut l = Listener::open(db.clone(), config.for_account(1).unwrap(), 100)
        .await
        .unwrap();
    let (first, second): (Vec<_>, Vec<_>) = (1..=3)
        .map(|id| (new(msg(7, id, "first")), edit(msg(7, id, "second"), 52)))
        .unzip();
    l.apply(&mut Offline, &batch(first)).await.unwrap();
    match &db {
        Database::Sqlite(p) => sqlx::raw_sql(refuse).execute(p).await.map(drop),
        Database::Postgres(p) => sqlx::raw_sql(refuse).execute(p).await.map(drop),
    }
    .unwrap();
    l.apply(&mut Offline, &batch(second)).await.unwrap();
    const READ: &str = "SELECT (SELECT COUNT(*) FROM messages WHERE text='second'),
        (SELECT COUNT(*) FROM message_versions WHERE message_id<>2),
        (SELECT COUNT(*) FROM message_versions)";
    let row: (i64, i64, i64) = match &db {
        Database::Sqlite(p) => sqlx::query_as(READ).fetch_one(p).await.unwrap(),
        Database::Postgres(p) => sqlx::query_as(READ).fetch_one(p).await.unwrap(),
    };
    assert_eq!(row, (3, 2, 2));
    assert_eq!(l.stats().edits_applied, 3);
}

#[tokio::test]
async fn a_failed_message_version_costs_only_itself() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let refuse = "CREATE TRIGGER no_version BEFORE INSERT ON message_versions
        WHEN NEW.message_id=2 BEGIN SELECT RAISE(ABORT,'synthetic'); END";
    a_version_that_fails_costs_only_itself(db, refuse).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_failed_message_version_costs_only_itself_on_postgres() {
    let (_cluster, db) = postgres::cluster().await;
    let refuse = "CREATE FUNCTION no_version() RETURNS trigger LANGUAGE plpgsql
        AS 'BEGIN RAISE EXCEPTION ''synthetic''; END';
        CREATE TRIGGER no_version BEFORE INSERT ON message_versions FOR EACH ROW
        WHEN (NEW.message_id=2) EXECUTE FUNCTION no_version()";
    a_version_that_fails_costs_only_itself(db.clone(), refuse).await;
    db.close().await;
}

#[tokio::test]
async fn quiet_backfill_formatting_history_and_cursor() {
    let config = config(&[]);
    let (mut l, p) = setup(&config).await;
    let mut rx = l.subscribe();
    l.apply(&mut Offline, &batch(vec![edit(msg(7, 2, "first"), 50)]))
        .await
        .unwrap();
    assert_eq!(l.stats().edits_stored_as_new, 1);
    assert!(rx.try_recv().is_err());
    sqlx::query(
        "INSERT INTO sync_status(account_id,chat_id,last_message_id,message_count) VALUES(1,7,1,1)",
    )
    .execute(&p)
    .await
    .unwrap();
    let mut formatted = msg(7, 2, "first");
    formatted.entities = Some(vec![
        t::MessageEntityBold {
            offset: 0,
            length: 5,
        }
        .into(),
    ]);
    let mut hidden = msg(7, 2, "first");
    hidden.edit_hide = true;
    let updates = batch(vec![
        edit(formatted, 50),
        edit(hidden, 51),
        edit(msg(7, 2, "second"), 52),
        edit(msg(7, 2, "stale"), 51),
        new(msg(7, 50, "new")),
    ]);
    l.apply(&mut Offline, &updates).await.unwrap();
    l.apply(&mut Offline, &updates).await.unwrap();
    assert_eq!(l.stats().edits_applied, 2);
    assert_eq!(scalar(&p, "SELECT count(*) FROM message_versions").await, 2);
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM messages WHERE text='second'").await,
        1
    );
    assert_eq!(
        scalar(&p, "SELECT last_message_id FROM sync_status").await,
        1
    );
    assert_eq!(
        scalar(&p, "SELECT last_synced_message_id FROM chats").await,
        0
    );
    let frame = rx.try_recv().unwrap();
    assert_eq!(frame["data"]["entities"][0]["type"], "bold");
}

#[tokio::test]
async fn disabled_new_and_reaction_switches_apply_to_backfills_too() {
    let config = config(&[
        ("LISTEN_NEW_MESSAGES", "false"),
        ("LISTEN_REACTIONS", "false"),
    ]);
    let (mut l, p) = setup(&config).await;
    l.apply(
        &mut Offline,
        &batch(vec![
            new(msg(7, 2, "new")),
            edit(msg(7, 2, "edit"), 50),
            react(1, false),
            delete(&[2, 3]),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(scalar(&p, "SELECT count(*) FROM messages").await, 0);
    assert_eq!(l.stats().new_messages_received, 1);
    assert_eq!(l.stats().edits_skipped, 1);
    assert_eq!(l.stats().deletions_skipped, 2);
    assert_eq!(l.stats().reactions_received, 0);
    assert!(l.stats().last_update.is_some());
}

#[tokio::test]
async fn filter_whitelist_migrations_and_general() {
    let config = config(&[
        ("CHAT_IDS", "7"),
        ("FOLLOW_CHAT_MIGRATIONS", "true"),
        ("SKIP_TOPIC_IDS", "7:1"),
    ]);
    let (mut l, p) = setup(&config).await;
    sqlx::query(
        "INSERT INTO metadata(key,value) VALUES('followed_migrations','[-1000000000008,\"9\"]')",
    )
    .execute(&p)
    .await
    .unwrap();
    l.reload_scope().await.unwrap();
    l.apply(
        &mut Offline,
        &batch(vec![
            new(msg(7, 1, "general")),
            new(msg(9, 1, "filtered")),
            new(msg(-1000000000008, 1, "migration")),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(scalar(&p, "SELECT count(*) FROM messages").await, 1);
    assert_eq!(
        scalar(&p, "SELECT chat_id FROM messages").await,
        -1000000000008
    );
    sqlx::query("UPDATE metadata SET value='bad'")
        .execute(&p)
        .await
        .unwrap();
    l.reload_scope().await.unwrap();
    l.apply(
        &mut Offline,
        &batch(vec![new(msg(-1000000000008, 2, "no longer followed"))]),
    )
    .await
    .unwrap();
    assert_eq!(scalar(&p, "SELECT count(*) FROM messages").await, 1);
}

#[tokio::test]
async fn first_contact_and_reaction_order_clear_and_replay() {
    let config = config(&[
        ("CHAT_TYPES", "private"),
        ("EXCLUDE_CHAT_IDS", "9"),
        ("INCLUDE_CHAT_IDS", "7,9"),
    ]);
    let (mut l, p) = setup(&config).await;
    let mut m = msg(7, 2, "body");
    m.reactions = Some(aggregate(1, false));
    l.apply(
        &mut Offline,
        &batch(vec![
            new(msg(9, 4, "excluded")),
            new(msg(-8, 3, "group")),
            react(4, false),
            new(m),
            react(7, true),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(scalar(&p, "SELECT count(*) FROM messages").await, 1);
    assert_eq!(scalar(&p, "SELECT count FROM reactions").await, 4);
    assert_eq!(scalar(&p, "SELECT document_id FROM custom_emoji").await, 99);
    let clear = batch(vec![react(0, false)]);
    l.apply(&mut Offline, &clear).await.unwrap();
    l.apply(&mut Offline, &clear).await.unwrap();
    assert_eq!(l.stats().reactions_applied, 2);
    assert_eq!(
        scalar(
            &p,
            "SELECT count(*) FROM reactions WHERE removed_at IS NOT NULL"
        )
        .await,
        1
    );
    assert_eq!(scalar(&p, "SELECT count(*) FROM reaction_history").await, 2);
    assert_eq!(
        scalar(
            &p,
            "SELECT previous_count FROM reaction_history WHERE count=0"
        )
        .await,
        4
    );
}

#[tokio::test]
async fn peerless_ambiguity_channel_namespace_limiter_and_account_isolation() {
    let config = config(&[
        ("LISTEN_DELETIONS", "true"),
        ("MASS_OPERATION_THRESHOLD", "1"),
        ("INCLUDE_CHAT_IDS", "7,8,-1000000000009"),
    ]);
    let (mut l, p) = setup(&config).await;
    let mut other = Listener::open(
        Database::Sqlite(p.clone()),
        config.for_account(1).unwrap(),
        200,
    )
    .await
    .unwrap();
    let seed = batch(vec![
        new(msg(7, 1, "a")),
        new(msg(8, 1, "ambiguous")),
        new(msg(7, 2, "b")),
        new(msg(-1000000000009, 2, "channel")),
        new(msg(7, 3, "c")),
        new(msg(8, 4, "d")),
    ]);
    l.apply(&mut Offline, &seed).await.unwrap();
    other.apply(&mut Offline, &seed).await.unwrap();
    l.apply(&mut Offline, &batch(vec![delete(&[1, 2, 3, 4])]))
        .await
        .unwrap();
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM messages WHERE is_deleted=1").await,
        2
    );
    assert_eq!(scalar(&p,"SELECT count(*) FROM messages WHERE is_deleted=1 AND (account_id!=1 OR chat_id<0 OR id=1)").await,0);
    assert_eq!(l.stats().operations_discarded, 1);
    assert_eq!(l.stats().rate_limit_trips, 1);
}

#[tokio::test]
async fn hard_delete_removes_dependent_rows_after_soft_mark() {
    let soft = config(&[("LISTEN_DELETIONS", "true")]);
    let (mut l, p) = setup(&soft).await;
    l.apply(
        &mut Offline,
        &batch(vec![
            new(msg(7, 2, "body")),
            edit(msg(7, 2, "edited"), 55),
            react(2, false),
            delete(&[2]),
        ]),
    )
    .await
    .unwrap();
    assert_eq!(scalar(&p, "SELECT is_deleted FROM messages").await, 1);
    // The listener may already hold message 2's key: it writes one when the
    // event time has a sub-microsecond remainder, which depends on the clock.
    sqlx::query("INSERT OR REPLACE INTO metadata(key,value) VALUES ('reaction_observed_us:1:7:2','3'), ('reaction_observed_us:1:7:20','4')")
        .execute(&p).await.unwrap();
    let hard = config(&[("LISTEN_DELETIONS", "true"), ("DELETION_MODE", "hard")]);
    let mut l = Listener::open(
        Database::Sqlite(p.clone()),
        hard.for_account(1).unwrap(),
        100,
    )
    .await
    .unwrap();
    l.apply(&mut Offline, &batch(vec![delete(&[2])]))
        .await
        .unwrap();
    assert_eq!(
        scalar(
            &p,
            "SELECT count(*) FROM metadata WHERE key='reaction_observed_us:1:7:20'"
        )
        .await,
        1
    );
    for q in [
        "SELECT count(*) FROM metadata WHERE key='reaction_observed_us:1:7:2'",
        "SELECT count(*) FROM messages",
        "SELECT count(*) FROM reactions",
        "SELECT count(*) FROM reaction_history",
        "SELECT count(*) FROM message_versions",
    ] {
        assert_eq!(scalar(&p, q).await, 0);
    }
}

struct Feed {
    queue: VecDeque<UpdateAndPeers>,
    acks: usize,
    fail_ack: bool,
    held: Option<u64>,
}
impl Source for Feed {
    async fn batch(&mut self) -> ta_telegram::Result<&UpdateAndPeers> {
        let envelope = self.queue.front().ok_or(ta_telegram::Error::Stopped)?;
        self.held.get_or_insert_with(ta_telegram::envelope_id);
        Ok(envelope)
    }
    fn pending_id(&self) -> u64 {
        self.held.unwrap_or(0)
    }
    async fn ack(&mut self) -> ta_telegram::Result<()> {
        if self.fail_ack {
            return Err(ta_telegram::Error::Store);
        }
        self.acks += 1;
        self.queue.pop_front();
        self.held = None;
        Ok(())
    }
}
#[tokio::test]
async fn failure_keeps_entire_batch_for_retry_and_status_survives_restart() {
    let config = config(&[]);
    let (mut l, p) = setup(&config).await;
    let mut feed = Feed {
        queue: VecDeque::from([
            batch(vec![]),
            batch(vec![new(msg(7, 2, "one")), react(2, false)]),
        ]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    sqlx::query("CREATE TRIGGER fail_history BEFORE INSERT ON reaction_history BEGIN SELECT RAISE(ABORT,'retry'); END").execute(&p).await.unwrap();
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(feed.acks, 1);
    assert_eq!(scalar(&p, "SELECT count(*) FROM messages").await, 1);
    assert_eq!(scalar(&p, "SELECT count(*) FROM reactions").await, 0);
    assert_eq!(meta(&p, "listener_active_since").await, "");
    assert!(!meta(&p, "listener_heartbeat").await.is_empty());
    assert!(!meta(&p, "listener_last_update").await.is_empty());
    sqlx::query("DROP TRIGGER fail_history")
        .execute(&p)
        .await
        .unwrap();
    feed.fail_ack = true;
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(feed.acks, 1);
    feed.fail_ack = false;
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(feed.acks, 2);
    assert_eq!(scalar(&p, "SELECT count(*) FROM reaction_history").await, 1);
    assert_eq!(scalar(&p, "SELECT count(*) FROM messages").await, 1);
    let raw: String = sqlx::query_scalar("SELECT raw_data FROM messages")
        .fetch_one(&p)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&raw).unwrap()["entities"],
        serde_json::json!([])
    );
}

fn doc(id: i64) -> t::Message {
    sized(id, 3)
}
fn sized(id: i64, size: i64) -> t::Message {
    let mut m = msg(7, 2, "file");
    let d = t::Document {
        id,
        access_hash: 0,
        file_reference: vec![],
        date: 40,
        mime_type: "application/octet-stream".into(),
        size,
        thumbs: None,
        video_thumbs: None,
        dc_id: 1,
        attributes: vec![
            t::DocumentAttributeFilename {
                file_name: "dir/test.bin".into(),
            }
            .into(),
        ],
    };
    m.media = Some(
        t::MessageMediaDocument {
            nopremium: false,
            spoiler: false,
            video: false,
            round: false,
            voice: false,
            document: Some(d.into()),
            alt_documents: None,
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
        }
        .into(),
    );
    m
}

/// A transport that refuses every file transfer.
struct NoTransfer;
impl Client for NoTransfer {
    async fn dialogs(&mut self, _: bool) -> Result<Vec<User>> {
        panic!()
    }
    async fn history(&mut self, _: i64, _: i64) -> Result<()> {
        panic!()
    }
    fn history_observed_at(&self) -> chrono::NaiveDateTime {
        unreachable!("a listener never returns history rows")
    }
    async fn next_message(&mut self) -> Result<Option<Message>> {
        panic!()
    }
    async fn pinned(&mut self, _: i64, _: usize) -> Result<Vec<i64>> {
        panic!()
    }
    async fn folders(&mut self) -> Result<Vec<Folder>> {
        panic!()
    }
    async fn download(&mut self, _: i64, _: i64, _: &Document) -> Result<Vec<u8>> {
        panic!("a file transfer was requested")
    }
}

// As in 9.x, a document declared as 0 bytes is stored as an empty file and
// marked downloaded. There is nothing to transfer, so the client is not asked.
#[tokio::test]
async fn a_document_declared_as_empty_is_stored_without_a_transfer() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", temp.path().to_str().unwrap())]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(&mut NoTransfer, &batch(vec![new(sized(5, 0))]))
        .await
        .unwrap();
    let (downloaded, path): (i64, String) =
        sqlx::query_as("SELECT downloaded,file_path FROM media WHERE message_id=2")
            .fetch_one(&p)
            .await
            .unwrap();
    assert_eq!(downloaded, 1);
    assert_eq!(std::fs::metadata(path).unwrap().len(), 0);
}

#[tokio::test]
async fn replacement_retains_file_and_version_even_when_capture_is_off() {
    let temp = tempfile::tempdir().unwrap();
    let enabled = config(&[("BACKUP_PATH", temp.path().to_str().unwrap())]);
    let (mut l, p) = setup(&enabled).await;
    l.apply(&mut Offline, &batch(vec![new(doc(12345))]))
        .await
        .unwrap();
    let path: String = sqlx::query_scalar("SELECT file_path FROM media")
        .fetch_one(&p)
        .await
        .unwrap();
    assert!(path.ends_with("12345_test.bin"));
    let disabled = config(&[("DOWNLOAD_MEDIA", "false")]);
    let mut l = Listener::open(
        Database::Sqlite(p.clone()),
        disabled.for_account(1).unwrap(),
        100,
    )
    .await
    .unwrap();
    let updates = batch(vec![edit(doc(98765), 51), edit(doc(12345), 50)]);
    l.apply(&mut Offline, &updates).await.unwrap();
    l.apply(&mut Offline, &updates).await.unwrap();
    assert_eq!(
        scalar(
            &p,
            "SELECT count(*) FROM media_versions WHERE telegram_file_id='12345' AND downloaded=1"
        )
        .await,
        1
    );
    assert_eq!(scalar(&p,"SELECT count(*) FROM media WHERE telegram_file_id='98765' AND downloaded=0 AND file_path IS NULL").await,1);
    assert_eq!(std::fs::read(path).unwrap(), [1, 2, 3]);
}

fn tally(n: i32) -> e::PollResults {
    t::PollResults {
        min: false,
        has_unread_votes: false,
        can_view_stats: false,
        results: None,
        total_voters: Some(n),
        recent_voters: None,
        solution: None,
        solution_entities: None,
        solution_media: None,
    }
    .into()
}
fn label(s: &str) -> e::TextWithEntities {
    t::TextWithEntities {
        text: s.into(),
        entities: vec![],
    }
    .into()
}
fn poll_message() -> t::Message {
    let poll = t::Poll {
        id: 101,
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
        question: label("Question"),
        answers: vec![
            t::PollAnswer {
                text: label("Option"),
                option: vec![255],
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
    };
    let mut m = msg(7, 2, "");
    m.media = Some(
        t::MessageMediaPoll {
            poll: poll.into(),
            results: tally(0),
            attached_media: None,
        }
        .into(),
    );
    m
}

#[tokio::test]
async fn poll_miss_then_local_insert_results_only_and_duplicate() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let progress = e::Update::MessagePoll(t::UpdateMessagePoll {
        peer: None,
        msg_id: None,
        top_msg_id: None,
        poll_id: 101,
        poll: None,
        results: tally(3),
    });
    let m = poll_message();
    l.apply(
        &mut Offline,
        &batch(vec![progress.clone(), new(m), progress.clone(), progress]),
    )
    .await
    .unwrap();
    assert_eq!(l.stats().snapshots_kept, 1);
    let payload: String = sqlx::query_scalar("SELECT payload FROM message_snapshots")
        .fetch_one(&p)
        .await
        .unwrap();
    let v = serde_json::from_str::<Value>(&payload).unwrap();
    assert_eq!(v["results"]["total_voters"], 3);
    assert_eq!(v["answers"][0]["option"], "/w==");
    let raw: String = sqlx::query_scalar("SELECT raw_data FROM messages")
        .fetch_one(&p)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&raw).unwrap()["poll"]["results"]["total_voters"],
        0
    );
}

#[path = "offline/excludes.rs"]
mod excludes;

#[path = "offline/log.rs"]
mod log;

fn rename_and_pin() -> UpdateAndPeers {
    let group = e::Peer::Chat(t::PeerChat { chat_id: 11 });
    let m = t::MessageService {
        out: false,
        mentioned: false,
        media_unread: false,
        reactions_are_possible: false,
        silent: false,
        post: false,
        legacy: false,
        id: 88,
        from_id: Some(t::PeerUser { user_id: 7 }.into()),
        peer_id: group.clone(),
        saved_peer_id: None,
        reply_to: None,
        date: 40,
        action: t::MessageActionChatEditTitle {
            title: "Updated".into(),
        }
        .into(),
        reactions: None,
        ttl_period: None,
    };
    let service = t::UpdateNewMessage {
        message: m.into(),
        pts: 1,
        pts_count: 1,
    }
    .into();
    let pins = t::UpdatePinnedMessages {
        pinned: true,
        peer: group,
        messages: vec![88, 99],
        pts: 2,
        pts_count: 1,
    }
    .into();
    batch(vec![service, pins])
}

#[tokio::test]
async fn stored_exclusions_stop_service_and_pin_updates() {
    let cfg = config(&[
        ("GROUPS_EXCLUDE_CHAT_IDS", "11"),
        ("GROUPS_INCLUDE_CHAT_IDS", "11"),
    ]);
    let (mut l, p) = setup(&cfg).await;
    sqlx::query("INSERT INTO chats(account_id,id,type,ref,title,last_synced_message_id) VALUES(1,-11,'group','room','original',0)").execute(&p).await.unwrap();
    l.reload_scope().await.unwrap();
    let mut rx = l.subscribe();
    l.apply(&mut Offline, &rename_and_pin()).await.unwrap();
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM chats WHERE title='original'").await,
        1
    );
    assert_eq!(scalar(&p, "SELECT count(*) FROM messages").await, 0);
    assert_eq!((l.stats().pins, l.stats().chat_actions), (0, 0));
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn service_and_pin_use_the_real_group_and_message_id() {
    let cfg = config(&[("INCLUDE_CHAT_IDS", "-11")]);
    let (mut l, p) = setup(&cfg).await;
    let mut rx = l.subscribe();
    l.apply(&mut Offline, &rename_and_pin()).await.unwrap();
    assert_eq!(scalar(&p,"SELECT count(*) FROM messages WHERE chat_id=-11 AND id=88 AND sender_id=7 AND is_pinned=1").await,1);
    assert_eq!(
        scalar(
            &p,
            "SELECT count(*) FROM chats WHERE title='Updated' AND type='group'"
        )
        .await,
        1
    );
    assert_eq!(rx.try_recv().unwrap()["type"], "pin");
    assert!(rx.try_recv().is_err());
}
struct Idle(tokio::sync::Notify);
impl Source for &Idle {
    async fn batch(&mut self) -> ta_telegram::Result<&UpdateAndPeers> {
        self.0.notify_one();
        pending().await
    }
    fn pending_id(&self) -> u64 {
        0
    }
    async fn ack(&mut self) -> ta_telegram::Result<()> {
        panic!()
    }
}
#[tokio::test]
async fn heartbeat_retries_and_cleans_only_its_own_account() {
    let cfg = config(&[]);
    let (_, p) = setup(&cfg).await;
    let mut l = Listener::open(
        Database::Sqlite(p.clone()),
        cfg.for_account(1).unwrap(),
        200,
    )
    .await
    .unwrap();
    let idle = Idle(tokio::sync::Notify::new());
    sqlx::query("CREATE TRIGGER fail_beat BEFORE INSERT ON metadata WHEN NEW.key='listener_heartbeat_account_2' BEGIN SELECT RAISE(ABORT,'retry'); END").execute(&p).await.unwrap();
    let shutdown = async {
        idle.0.notified().await;
        let since = meta(&p, "listener_active_since_account_2").await;
        let start = chrono::DateTime::parse_from_rfc3339(&since).unwrap();
        assert!(since.ends_with('Z'), "{since}");
        assert!((chrono::Utc::now() - start.to_utc()).num_seconds().abs() < 60);
        sqlx::query("DROP TRIGGER fail_beat")
            .execute(&p)
            .await
            .unwrap();
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(31)).await;
        tokio::time::resume();
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while scalar(
                &p,
                "SELECT count(*) FROM metadata WHERE key='listener_heartbeat_account_2'",
            )
            .await
                == 0
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    };
    l.drive(&mut &idle, &mut Offline, shutdown).await.unwrap();
    assert_eq!(meta(&p, "listener_active_since_account_2").await, "");
    assert_eq!(meta(&p, "listener_deletions_blocked_account_2").await, "0");
    assert_eq!(
        scalar(
            &p,
            "SELECT count(*) FROM metadata WHERE key='listener_heartbeat'"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn private_writer_uses_envelope_identity_and_preserves_tombstone_on_replay() {
    use ta_telegram::tl::{Deserializable, Serializable};
    let cfg = config(&[("LISTEN_DELETIONS", "true")]);
    let (mut l, p) = setup(&cfg).await;
    // The only optional field of this synthetic User is first_name.
    let mut bytes = Vec::new();
    for field in [
        2i32.to_bytes(),
        0i32.to_bytes(),
        7i64.to_bytes(),
        "Example".to_owned().to_bytes(),
    ] {
        bytes.extend(field);
    }
    sqlx::query("INSERT INTO users(id,first_name,is_bot) VALUES(7,'Old name',0)")
        .execute(&p)
        .await
        .unwrap();
    let mut first = batch(vec![new(msg(7, 2, "first"))]);
    first.1.push(t::User::from_bytes(&bytes).unwrap().into());
    l.apply(&mut Offline, &first).await.unwrap();
    l.apply(&mut Offline, &batch(vec![delete(&[2])]))
        .await
        .unwrap();
    l.apply(&mut Offline, &first).await.unwrap();
    assert_eq!(scalar(&p,"SELECT count(*) FROM messages WHERE sender_name='Example' AND is_deleted=1 AND deleted_at IS NOT NULL").await,1);
    assert_eq!(
        scalar(
            &p,
            "SELECT count(*) FROM users WHERE id=7 AND first_name='Example'"
        )
        .await,
        1
    );
    assert_eq!(scalar(&p, "SELECT count(*) FROM sync_status").await, 0);
}

// As 9.x does, a sender that drops a field clears it, and a deleted sender
// keeps the archived identity.
#[tokio::test]
async fn a_sender_profile_clears_a_removed_field_and_a_deleted_one_keeps_it() {
    use ta_telegram::tl::{Deserializable, Serializable};
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    // A synthetic User: flags, flags2, id, then the flagged strings in order.
    let user = |flags: i32, fields: &[&str]| {
        let mut bytes = Vec::new();
        bytes.extend(flags.to_bytes());
        bytes.extend(0i32.to_bytes());
        bytes.extend(7i64.to_bytes());
        for field in fields {
            bytes.extend(field.to_string().to_bytes());
        }
        t::User::from_bytes(&bytes).unwrap()
    };
    for (id, sent) in [
        (
            2,
            user(2 | 4 | 8 | 16, &["Example", "Person", "example", "100"]),
        ),
        (3, user(1 << 13, &[])),
    ] {
        let mut b = batch(vec![new(msg(7, id, "text"))]);
        b.1.push(sent.into());
        l.apply(&mut Offline, &b).await.unwrap();
    }
    let full = "SELECT count(*) FROM users WHERE id=7 AND first_name='Example' \
        AND last_name='Person' AND username='example' AND phone='100'";
    assert_eq!(scalar(&p, full).await, 1);
    // A phone keeps this row off the plain private path.
    let mut b = batch(vec![new(msg(7, 4, "text"))]);
    b.1.push(user(2 | 16, &["Example", "100"]).into());
    l.apply(&mut Offline, &b).await.unwrap();
    let cleared = "SELECT count(*) FROM users WHERE id=7 AND first_name='Example' \
        AND last_name IS NULL AND username IS NULL AND phone='100'";
    assert_eq!(scalar(&p, cleared).await, 1);
    // A first name alone clears the rest.
    let mut b = batch(vec![new(msg(7, 5, "text"))]);
    b.1.push(user(2, &["Example"]).into());
    l.apply(&mut Offline, &b).await.unwrap();
    let plain = "SELECT count(*) FROM users WHERE id=7 AND first_name='Example' \
        AND last_name IS NULL AND username IS NULL AND phone IS NULL";
    assert_eq!(scalar(&p, plain).await, 1);
}

// As 9.x does, a chat identity that drops a name clears it on the chat row.
// An envelope without the chat's identity keeps the archived names.
#[tokio::test]
async fn a_chat_identity_clears_a_removed_name_and_a_missing_one_keeps_it() {
    use ta_telegram::tl::{Deserializable, Serializable};
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let user = |flags: i32, fields: &[&str]| {
        let mut bytes = Vec::new();
        bytes.extend(flags.to_bytes());
        bytes.extend(0i32.to_bytes());
        bytes.extend(7i64.to_bytes());
        for field in fields {
            bytes.extend(field.to_string().to_bytes());
        }
        t::User::from_bytes(&bytes).unwrap()
    };
    let mut b = batch(vec![new(msg(7, 2, "text"))]);
    b.1.push(user(2 | 4 | 8, &["Example", "Person", "example"]).into());
    l.apply(&mut Offline, &b).await.unwrap();
    l.apply(&mut Offline, &batch(vec![new(msg(7, 3, "text"))]))
        .await
        .unwrap();
    let full = "SELECT count(*) FROM chats WHERE id=7 AND first_name='Example' \
        AND last_name='Person' AND username='example'";
    assert_eq!(scalar(&p, full).await, 1);
    // A chat last name keeps this row off the plain private path.
    let mut b = batch(vec![new(msg(7, 4, "text"))]);
    b.1.push(user(2 | 4, &["Example", "Person"]).into());
    l.apply(&mut Offline, &b).await.unwrap();
    let cleared = "SELECT count(*) FROM chats WHERE id=7 AND first_name='Example' \
        AND last_name='Person' AND username IS NULL";
    assert_eq!(scalar(&p, cleared).await, 1);
    // A first name alone clears the rest.
    let mut b = batch(vec![new(msg(7, 5, "text"))]);
    b.1.push(user(2, &["Example"]).into());
    l.apply(&mut Offline, &b).await.unwrap();
    let plain = "SELECT count(*) FROM chats WHERE id=7 AND first_name='Example' \
        AND last_name IS NULL AND username IS NULL";
    assert_eq!(scalar(&p, plain).await, 1);
}

// A cleared name and its message are one write: a failed message insert
// leaves the archived identity as it was.
#[tokio::test]
async fn a_failed_message_keeps_the_identity_it_would_have_cleared() {
    use ta_telegram::tl::{Deserializable, Serializable};
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    let user = |flags: i32, fields: &[&str]| {
        let mut bytes = Vec::new();
        bytes.extend(flags.to_bytes());
        bytes.extend(0i32.to_bytes());
        bytes.extend(7i64.to_bytes());
        for field in fields {
            bytes.extend(field.to_string().to_bytes());
        }
        t::User::from_bytes(&bytes).unwrap()
    };
    let mut b = batch(vec![new(msg(7, 2, "text"))]);
    b.1.push(user(2 | 4 | 8 | 16, &["Example", "Person", "example", "100"]).into());
    l.apply(&mut Offline, &b).await.unwrap();
    let full = "SELECT count(*) FROM users u JOIN chats c ON c.id=u.id WHERE u.id=7 \
        AND u.last_name='Person' AND u.username='example' AND u.phone='100' \
        AND c.last_name='Person' AND c.username='example'";
    assert_eq!(scalar(&p, full).await, 1);
    sqlx::query("CREATE TRIGGER fail_message BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT,'retry'); END")
        .execute(&p)
        .await
        .unwrap();
    let mut b = batch(vec![new(msg(7, 3, "text"))]);
    b.1.push(user(2, &["Example"]).into());
    let _ = l.apply(&mut Offline, &b).await;
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM messages WHERE id=3").await,
        0
    );
    assert_eq!(scalar(&p, full).await, 1);
    sqlx::query("DROP TRIGGER fail_message")
        .execute(&p)
        .await
        .unwrap();
    l.apply(&mut Offline, &b).await.unwrap();
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM messages WHERE id=3").await,
        1
    );
    let cleared = "SELECT count(*) FROM users u JOIN chats c ON c.id=u.id WHERE u.id=7 \
        AND u.first_name='Example' AND u.last_name IS NULL AND u.username IS NULL \
        AND u.phone IS NULL AND c.last_name IS NULL AND c.username IS NULL";
    assert_eq!(scalar(&p, cleared).await, 1);
}

#[tokio::test]
async fn topic_creation_and_channel_deletion_use_separate_gates() {
    let chat = -1_000_000_000_012;
    let cfg = config(&[
        ("LISTEN_DELETIONS", "true"),
        ("CHAT_IDS", "-1000000000012"),
        ("SKIP_TOPIC_IDS", "-1000000000012:1"),
    ]);
    let (mut l, p) = setup(&cfg).await;
    let m = t::MessageService {
        out: false,
        mentioned: false,
        media_unread: false,
        reactions_are_possible: false,
        silent: false,
        post: false,
        legacy: false,
        id: 88,
        from_id: Some(t::PeerUser { user_id: 7 }.into()),
        peer_id: t::PeerChannel { channel_id: 12 }.into(),
        saved_peer_id: None,
        reply_to: None,
        date: 40,
        action: t::MessageActionTopicCreate {
            title_missing: false,
            title: "Topic".into(),
            icon_color: 0,
            icon_emoji_id: None,
        }
        .into(),
        reactions: None,
        ttl_period: None,
    };
    let service = t::UpdateNewChannelMessage {
        message: m.into(),
        pts: 1,
        pts_count: 1,
    }
    .into();
    let removed = t::UpdateDeleteChannelMessages {
        channel_id: 12,
        messages: vec![88],
        pts: 2,
        pts_count: 1,
    }
    .into();
    l.apply(
        &mut Offline,
        &batch(vec![service, new(msg(chat, 89, "general")), removed]),
    )
    .await
    .unwrap();
    assert_eq!(scalar(&p, "SELECT count(*) FROM messages").await, 1);
    assert_eq!(
        scalar(
            &p,
            "SELECT reply_to_top_id FROM messages WHERE is_deleted=1 AND id=88"
        )
        .await,
        88
    );
}

#[path = "offline/delivery.rs"]
mod delivery;
#[path = "offline/files.rs"]
mod files;
#[path = "offline/names.rs"]
mod names;
#[path = "offline/new_message.rs"]
mod new_message;
#[path = "offline/postgres.rs"]
mod postgres;
#[path = "offline/reactions.rs"]
mod reactions;
#[cfg(unix)]
#[path = "offline/refused.rs"]
mod refused;
#[path = "offline/retry.rs"]
mod retry;

#[tokio::test]
async fn cached_venue_reaches_the_live_frame_only_when_media_is_enabled() {
    let temp = tempfile::tempdir().unwrap();
    let base = temp.path().to_str().unwrap();
    let mut m = msg(7, 1, "");
    m.media = Some(
        t::MessageMediaVenue {
            geo: t::GeoPoint {
                lat: 1.5,
                long: 2.5,
                access_hash: 11,
                accuracy_radius: None,
            }
            .into(),
            title: "Example".into(),
            address: "Demo".into(),
            provider: String::new(),
            venue_id: String::new(),
            venue_type: String::new(),
        }
        .into(),
    );
    for (setting, enabled) in [
        (("LISTEN_NEW_MESSAGES_MEDIA", "true"), true),
        // Python exempts metadata cards from the ordinary file type filter.
        (("DOWNLOAD_MEDIA_TYPES", "document"), true),
        (("LISTEN_NEW_MESSAGES_MEDIA", "false"), false),
        (("DOWNLOAD_MEDIA", "false"), false),
        (("SKIP_MEDIA_CHAT_IDS", "7"), false),
    ] {
        let config = config(&[("BACKUP_PATH", base), setting]);
        let dir = config.media_path.join("7");
        std::fs::create_dir_all(&dir).unwrap();
        let name = "map_1bffa8fb3d467ca2.png";
        std::fs::write(dir.join(name), b"\x89PNG\r\n\x1a\n").unwrap();
        let (mut listener, pool) = setup(&config).await;
        let mut rx = listener.subscribe();
        for _ in 0..2 {
            listener
                .apply(&mut Offline, &batch(vec![new(m.clone())]))
                .await
                .unwrap();
            let frame = rx.try_recv().unwrap();
            let row = &frame["data"]["message"];
            assert_eq!(row["raw_data"]["venue"]["title"], "Example");
            assert!(row["raw_data"]["venue"].get("access_hash").is_none());
            if enabled {
                assert_eq!(row["media"]["file_name"], name);
                assert_eq!(row["media"]["width"], 640);
                assert_eq!(row["media"]["height"], 480);
                assert_eq!(row["media"]["mime_type"], "image/png");
            } else {
                assert!(row["media"].is_null());
            }
        }
        assert_eq!(
            scalar(&pool, "SELECT count(*) FROM media WHERE downloaded=1").await,
            i64::from(enabled)
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn live_copy_of_a_shared_document_has_a_media_row_at_acknowledgement() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", root.path().to_str().unwrap())]);
    let (mut listener, pool) = setup(&cfg).await;
    let shared = cfg.media_path.join("_shared/03");
    let chat = cfg.media_path.join("7");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::create_dir_all(&chat).unwrap();
    std::fs::write(shared.join("12345_test.bin"), [1, 2, 3]).unwrap();
    symlink("../_shared/03/12345_test.bin", chat.join("12345_test.bin")).unwrap();

    let mut feed = Feed {
        queue: VecDeque::from([batch(vec![new(doc(12345))])]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    // The offline source stops immediately after its only batch.
    assert!(
        listener
            .drive(&mut feed, &mut Offline, pending())
            .await
            .is_err()
    );
    assert_eq!(feed.acks, 1);
    assert_eq!(listener.stats().new_messages_saved, 1);
    let paths: Vec<String> = sqlx::query_scalar(
        "SELECT file_path FROM media WHERE account_id=1 AND chat_id=7 AND message_id=2
         AND telegram_file_id='12345' AND downloaded=1 AND file_size=3",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(paths.len(), 1);
    assert_eq!(std::fs::read(&paths[0]).unwrap(), [1, 2, 3]);
}

#[tokio::test]
async fn marked_inline_text_survives_live_capture() {
    let cfg = config(&[]);
    let (mut listener, pool) = setup(&cfg).await;
    let mut message = msg(7, 2, "");
    message.rich_message = Some(
        t::RichMessage {
            rtl: false,
            part: false,
            photos: vec![],
            documents: vec![],
            blocks: vec![
                t::PageBlockParagraph {
                    text: t::TextConcat {
                        texts: vec![
                            t::TextPlain {
                                text: "Gate ".into(),
                            }
                            .into(),
                            t::TextMarked {
                                text: t::TextPlain { text: "B".into() }.into(),
                            }
                            .into(),
                        ],
                    }
                    .into(),
                }
                .into(),
            ],
        }
        .into(),
    );
    listener
        .apply(&mut Offline, &batch(vec![new(message)]))
        .await
        .unwrap();
    let (text, raw): (String, String) = sqlx::query_as(
        "SELECT text,raw_data FROM messages WHERE account_id=1 AND chat_id=7 AND id=2",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(text, "Gate B");
    let raw: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        raw["rich_message"]["blocks"][0]["text"]["texts"][1]["text"]["text"],
        "B"
    );
}

// A message deleted while its file downloads must not get a media row, and
// its envelope must still apply instead of failing on the missing parent.
struct Vanishing(SqlitePool);
impl Client for Vanishing {
    async fn dialogs(&mut self, _: bool) -> Result<Vec<User>> {
        panic!()
    }
    async fn history(&mut self, _: i64, _: i64) -> Result<()> {
        panic!()
    }
    fn history_observed_at(&self) -> chrono::NaiveDateTime {
        unreachable!("a listener never returns history rows")
    }
    async fn next_message(&mut self) -> Result<Option<Message>> {
        panic!()
    }
    async fn pinned(&mut self, _: i64, _: usize) -> Result<Vec<i64>> {
        panic!()
    }
    async fn folders(&mut self) -> Result<Vec<Folder>> {
        panic!()
    }
    async fn download(&mut self, _: i64, _: i64, doc: &Document) -> Result<Vec<u8>> {
        assert_eq!(doc.id, 12345);
        for table in ["message_versions", "messages"] {
            let id = if table == "messages" {
                "id"
            } else {
                "message_id"
            };
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM {table} WHERE account_id=1 AND chat_id=7 AND {id}=2"
            )))
            .execute(&self.0)
            .await
            .unwrap();
        }
        Ok(vec![1, 2, 3])
    }
}

#[tokio::test]
async fn message_deleted_during_download_gets_no_media_row() {
    let root = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", root.path().to_str().unwrap())]);
    let (mut listener, pool) = setup(&cfg).await;
    let mut feed = Feed {
        queue: VecDeque::from([batch(vec![new(doc(12345))])]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    let mut client = Vanishing(pool.clone());
    // The offline source stops immediately after its only batch.
    let stopped = listener.drive(&mut feed, &mut client, pending()).await;
    assert!(stopped.is_err());
    assert_eq!(feed.acks, 1, "{stopped:?}");
    assert_eq!(
        scalar(
            &pool,
            "SELECT COUNT(*) FROM messages WHERE chat_id=7 AND id=2"
        )
        .await,
        0
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT COUNT(*) FROM media WHERE chat_id=7 AND message_id=2"
        )
        .await,
        0
    );
}

// 9.x writes SQLite times with exactly six fractional digits, and SQLite
// compares them as text, so a sub-microsecond clock must not leak through.
#[tokio::test]
async fn listener_times_keep_six_fractional_digits() {
    let at = chrono::DateTime::from_timestamp(1_735_689_600, 123_456_789)
        .unwrap()
        .naive_utc();
    let _clock = ta_clock::fix(at.and_utc());
    let cfg = config(&[("LISTEN_DELETIONS", "true")]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(
        &mut Offline,
        &batch(vec![
            new(msg(7, 2, "body")),
            edit(msg(7, 2, "edited"), 55),
            delete(&[2]),
        ]),
    )
    .await
    .unwrap();
    for q in [
        "SELECT created_at FROM messages WHERE chat_id=7 AND id=2",
        "SELECT deleted_at FROM messages WHERE chat_id=7 AND id=2",
        "SELECT created_at FROM chats WHERE id=7",
        "SELECT MIN(captured_at) FROM message_versions WHERE chat_id=7 AND message_id=2",
    ] {
        let text: String = sqlx::query_scalar(q).fetch_one(&p).await.unwrap();
        assert_eq!(text, "2025-01-01 00:00:00.123456", "{q}");
    }
}

// File 12345 as an earlier message in chat 8 archived it, with these bytes.
#[cfg(unix)]
async fn archived_copy(pool: &SqlitePool, bytes: &[u8]) {
    use sha2::{Digest, Sha256};
    sqlx::raw_sql(
        "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
             VALUES(1,8,'other','private',0);
         INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
             VALUES(1,8,1,'1970-01-01 00:00:51.000000','old',0,0);",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,telegram_file_id,file_path,
            file_name,file_size,content_hash,downloaded)
         VALUES (1,'8_1_document',8,1,'document','12345','8/12345_test.bin','12345_test.bin',3,$1,1)",
    )
    .bind(hex::encode(Sha256::digest(bytes)))
    .execute(pool)
    .await
    .unwrap();
}

// A shared file with this name and size is not proof of the bytes, even
// when the archive knows this file. The listener fetches the file from
// Telegram and stores those bytes, and the other shared file stays as it is.
#[cfg(unix)]
#[tokio::test]
async fn a_shared_file_with_this_name_and_size_but_other_bytes_is_not_linked() {
    use sha2::{Digest, Sha256};
    for archived in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let cfg = config(&[("BACKUP_PATH", root.path().to_str().unwrap())]);
        let (mut listener, pool) = setup(&cfg).await;
        let other = cfg.media_path.join("_shared/ab/12345_test.bin");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        std::fs::write(&other, [9, 9, 9]).unwrap();
        if archived {
            // The archive knows file 12345, with Telegram's bytes.
            archived_copy(&pool, &[1, 2, 3]).await;
        }
        let mut feed = Feed {
            queue: VecDeque::from([batch(vec![new(doc(12345))])]),
            acks: 0,
            fail_ack: false,
            held: None,
        };
        assert!(
            listener
                .drive(&mut feed, &mut Offline, pending())
                .await
                .is_err()
        );
        let link = cfg.media_path.join("7/12345_test.bin");
        assert_eq!(std::fs::read(&link).unwrap(), [1, 2, 3], "{archived}");
        assert_eq!(std::fs::read(&other).unwrap(), [9, 9, 9], "{archived}");
        let hash: String =
            sqlx::query_scalar("SELECT content_hash FROM media WHERE chat_id=7 AND downloaded=1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(hash, hex::encode(Sha256::digest([1, 2, 3])), "{archived}");
    }
}

// A reused shared file that is a link inside _shared, as shared migration
// keeps them, is resolved to its regular file. The chat entry links to that
// file, and the media row is stored before the envelope is acknowledged.
#[cfg(unix)]
#[tokio::test]
async fn a_live_download_reuses_a_shared_alias_through_its_regular_file() {
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", root.path().to_str().unwrap())]);
    let (mut listener, pool) = setup(&cfg).await;
    let shared = cfg.media_path.join("_shared");
    std::fs::create_dir_all(shared.join("03")).unwrap();
    std::fs::create_dir_all(shared.join("ab")).unwrap();
    std::fs::write(shared.join("ab/real.bin"), [1, 2, 3]).unwrap();
    std::os::unix::fs::symlink("../ab/real.bin", shared.join("03/99999_old.bin")).unwrap();
    sqlx::raw_sql(
        "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
             VALUES(1,8,'other','private',0);
         INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
             VALUES(1,8,1,'1970-01-01 00:00:51.000000','old',0,0);",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,telegram_file_id,file_path,
            file_name,file_size,content_hash,downloaded)
         VALUES (1,'8_1_document',8,1,'document','99999','8/99999_old.bin','99999_old.bin',3,$1,1)",
    )
    .bind(hex::encode(Sha256::digest([1, 2, 3])))
    .execute(&pool)
    .await
    .unwrap();
    let mut feed = Feed {
        queue: VecDeque::from([batch(vec![new(doc(12345))])]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    assert!(
        listener
            .drive(&mut feed, &mut Offline, pending())
            .await
            .is_err()
    );
    assert_eq!(feed.acks, 1);
    let link = cfg.media_path.join("7/12345_test.bin");
    assert_eq!(
        link.canonicalize().unwrap(),
        shared.join("ab/real.bin").canonicalize().unwrap()
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM media WHERE chat_id=7 AND downloaded=1 AND file_size=3"
        )
        .await,
        1
    );
}

// A chat link to a shared entry that is itself a link inside _shared is
// read through to its regular file: the media row is stored with no second
// download.
#[cfg(unix)]
#[tokio::test]
async fn a_chat_link_to_a_shared_alias_is_read_through_to_its_file() {
    let root = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", root.path().to_str().unwrap())]);
    let (mut listener, pool) = setup(&cfg).await;
    let shared = cfg.media_path.join("_shared");
    std::fs::create_dir_all(shared.join("03")).unwrap();
    std::fs::create_dir_all(shared.join("ab")).unwrap();
    std::fs::create_dir_all(cfg.media_path.join("7")).unwrap();
    std::fs::write(shared.join("ab/real.bin"), [1, 2, 3]).unwrap();
    std::os::unix::fs::symlink("../ab/real.bin", shared.join("03/12345_test.bin")).unwrap();
    let link = cfg.media_path.join("7/12345_test.bin");
    std::os::unix::fs::symlink("../_shared/03/12345_test.bin", &link).unwrap();
    let mut feed = Feed {
        queue: VecDeque::from([batch(vec![new(doc(12345))])]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    assert!(
        listener
            .drive(&mut feed, &mut Offline, pending())
            .await
            .is_err()
    );
    assert_eq!(feed.acks, 1);
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        std::path::Path::new("../_shared/03/12345_test.bin")
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM media WHERE chat_id=7 AND downloaded=1 AND file_size=3"
        )
        .await,
        1
    );
}

// A chat link whose target is gone is restored as 9.x restores it: the file
// is downloaded into the target under its own name, with _shared and the
// bucket made as needed, and the row is stored before the acknowledgment.
#[cfg(unix)]
#[tokio::test]
async fn a_dangling_live_link_restores_its_target() {
    for dedup in ["true", "false"] {
        for shared_present in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let cfg = config(&[
                ("BACKUP_PATH", root.path().to_str().unwrap()),
                ("DEDUPLICATE_MEDIA", dedup),
            ]);
            let (mut listener, pool) = setup(&cfg).await;
            let shared = cfg.media_path.join("_shared");
            if shared_present {
                // _shared is there, but the link's bucket is gone.
                std::fs::create_dir_all(shared.join("03")).unwrap();
            }
            std::fs::create_dir_all(cfg.media_path.join("7")).unwrap();
            let link = cfg.media_path.join("7/12345_test.bin");
            let target = std::path::Path::new("../_shared/ab/12345_test.bin");
            std::os::unix::fs::symlink(target, &link).unwrap();
            let mut feed = Feed {
                queue: VecDeque::from([batch(vec![new(doc(12345))])]),
                acks: 0,
                fail_ack: false,
                held: None,
            };
            assert!(
                listener
                    .drive(&mut feed, &mut Offline, pending())
                    .await
                    .is_err()
            );
            let case = format!("dedup {dedup}, _shared present {shared_present}");
            assert_eq!(feed.acks, 1, "{case}");
            assert_eq!(std::fs::read_link(&link).unwrap(), target, "{case}");
            assert_eq!(std::fs::read(&link).unwrap(), [1, 2, 3], "{case}");
            assert_eq!(
                scalar(
                    &pool,
                    "SELECT count(*) FROM media WHERE chat_id=7 AND downloaded=1 AND file_size=3"
                )
                .await,
                1,
                "{case}"
            );
        }
    }
}

// A short file at the chat path is repaired by the download, even when
// _shared holds a whole file under the same name.
#[tokio::test]
async fn a_short_live_file_is_repaired_when_shared_has_the_whole_file() {
    let root = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", root.path().to_str().unwrap())]);
    let (mut listener, pool) = setup(&cfg).await;
    let shared = cfg.media_path.join("_shared/03");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("12345_test.bin"), [1, 2, 3]).unwrap();
    let chat = cfg.media_path.join("7");
    std::fs::create_dir_all(&chat).unwrap();
    std::fs::write(chat.join("12345_test.bin"), [1]).unwrap();
    let mut feed = Feed {
        queue: VecDeque::from([batch(vec![new(doc(12345))])]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    assert!(
        listener
            .drive(&mut feed, &mut Offline, pending())
            .await
            .is_err()
    );
    assert_eq!(feed.acks, 1);
    assert_eq!(
        std::fs::read(chat.join("12345_test.bin")).unwrap(),
        [1, 2, 3]
    );
    assert_eq!(
        scalar(
            &pool,
            "SELECT count(*) FROM media WHERE chat_id=7 AND downloaded=1 AND file_size=3"
        )
        .await,
        1
    );
}

// A live download whose bytes this account already archived under another
// name links that shared file and publishes no second copy.
#[cfg(unix)]
#[tokio::test]
async fn a_live_download_reuses_a_shared_file_with_the_same_bytes() {
    use sha2::{Digest, Sha256};
    let root = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", root.path().to_str().unwrap())]);
    let (mut listener, pool) = setup(&cfg).await;
    let shared = cfg.media_path.join("_shared/03");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::write(shared.join("99999_old.bin"), [1, 2, 3]).unwrap();
    sqlx::raw_sql(
        "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
             VALUES(1,8,'other','private',0);
         INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
             VALUES(1,8,1,'1970-01-01 00:00:51.000000','old',0,0);",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,telegram_file_id,file_path,
            file_name,file_size,content_hash,downloaded)
         VALUES (1,'8_1_document',8,1,'document','99999','8/99999_old.bin','99999_old.bin',3,$1,1)",
    )
    .bind(hex::encode(Sha256::digest([1, 2, 3])))
    .execute(&pool)
    .await
    .unwrap();
    let mut feed = Feed {
        queue: VecDeque::from([batch(vec![new(doc(12345))])]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    assert!(
        listener
            .drive(&mut feed, &mut Offline, pending())
            .await
            .is_err()
    );
    let link = cfg.media_path.join("7/12345_test.bin");
    assert_eq!(std::fs::read(&link).unwrap(), [1, 2, 3]);
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        std::path::Path::new("../_shared/03/99999_old.bin")
    );
    assert!(!shared.join("12345_test.bin").exists());
}

enum Step {
    Envelope(UpdateAndPeers),
    /// A sweep changes the archive and asks the running listener to reload.
    Change(&'static str),
}
const NEW_CHAT: &str = "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
    VALUES(1,9,'new','private',0)";
struct Sweep {
    steps: VecDeque<Step>,
    pool: SqlitePool,
    reload: ScopeReload,
    held: Option<u64>,
    /// Yield after the reload request, before the envelope is returned.
    yields: bool,
}
impl Source for Sweep {
    async fn batch(&mut self) -> ta_telegram::Result<&UpdateAndPeers> {
        if let Some(&Step::Change(sql)) = self.steps.front() {
            self.steps.pop_front();
            sqlx::raw_sql(sql).execute(&self.pool).await.unwrap();
            self.reload.request();
            // Give the listener its turn: the reload comes before this envelope.
            if self.yields {
                tokio::task::yield_now().await;
            }
        }
        match self.steps.front() {
            Some(Step::Envelope(b)) => {
                self.held.get_or_insert_with(ta_telegram::envelope_id);
                Ok(b)
            }
            _ => Err(ta_telegram::Error::Stopped),
        }
    }
    fn pending_id(&self) -> u64 {
        self.held.unwrap_or(0)
    }
    async fn ack(&mut self) -> ta_telegram::Result<()> {
        self.steps.pop_front();
        self.held = None;
        Ok(())
    }
}

// A scope change reaches the running listener in place: no reconnect, and the
// mass-deletion window keeps counting across it.
#[tokio::test]
async fn a_scope_change_applies_in_place_and_keeps_the_deletion_window() {
    let config = config(&[
        ("LISTEN_DELETIONS", "true"),
        ("MASS_OPERATION_THRESHOLD", "1"),
        ("INCLUDE_CHAT_IDS", "7"),
    ]);
    let (mut l, p) = setup(&config).await;
    let mut sweep = Sweep {
        steps: VecDeque::from([
            Step::Envelope(batch(vec![new(msg(7, 1, "a")), new(msg(7, 2, "b"))])),
            Step::Envelope(batch(vec![delete(&[1])])),
            Step::Change(NEW_CHAT),
            Step::Envelope(batch(vec![new(msg(9, 50, "found")), delete(&[2])])),
        ]),
        pool: p.clone(),
        reload: l.scope_reload(),
        held: None,
        yields: true,
    };
    // The source ends with Stopped once every envelope is acknowledged.
    assert!(l.drive(&mut sweep, &mut Offline, pending()).await.is_err());
    assert!(sweep.steps.is_empty());
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM messages WHERE chat_id=9").await,
        1
    );
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM messages WHERE is_deleted=1").await,
        1
    );
    assert_eq!(l.stats().operations_discarded, 1);
}

// A reload requested while the envelope arrives, in the same poll, still
// applies to that envelope.
#[tokio::test]
async fn a_scope_change_with_the_envelope_applies_to_it() {
    let config = config(&[("INCLUDE_CHAT_IDS", "7")]);
    let (mut l, p) = setup(&config).await;
    let mut sweep = Sweep {
        steps: VecDeque::from([
            Step::Change(NEW_CHAT),
            Step::Envelope(batch(vec![new(msg(9, 50, "found"))])),
        ]),
        pool: p.clone(),
        reload: l.scope_reload(),
        held: None,
        yields: false,
    };
    assert!(l.drive(&mut sweep, &mut Offline, pending()).await.is_err());
    assert!(sweep.steps.is_empty());
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM messages WHERE chat_id=9").await,
        1
    );
}

// A reaction carries no update counter, so a stop during the reload would lose
// it. The one that arrives with the reload is stored.
#[tokio::test]
async fn a_reaction_that_arrives_during_a_scope_reload_is_stored() {
    for yields in [false, true] {
        let config = config(&[("INCLUDE_CHAT_IDS", "7")]);
        let (mut l, p) = setup(&config).await;
        let update = t::UpdateMessageReactions {
            peer: PeerId::from_bot_api_dialog_id(7).unwrap().into(),
            msg_id: 1,
            top_msg_id: None,
            saved_peer_id: None,
            reactions: aggregate(2, false),
        };
        let mut sweep = Sweep {
            steps: VecDeque::from([
                Step::Envelope(batch(vec![new(msg(7, 1, "a"))])),
                Step::Change(NEW_CHAT),
                Step::Envelope(batch(vec![update.into()])),
            ]),
            pool: p.clone(),
            reload: l.scope_reload(),
            held: None,
            yields,
        };
        assert!(l.drive(&mut sweep, &mut Offline, pending()).await.is_err());
        assert!(sweep.steps.is_empty());
        let q = "SELECT count(*) FROM reactions WHERE message_id=1 AND count=2";
        assert_eq!(scalar(&p, q).await, 1, "{yields}");
    }
}

// As in 9.x, a reload that cannot read the archive changes nothing: the same
// connection goes on with the chats it has, and the next reload applies.
#[tokio::test]
async fn a_failed_scope_reload_keeps_the_chats_and_the_connection() {
    // A list that is no text cannot be read.
    const UNREADABLE: &str = "INSERT INTO metadata(key,value) VALUES('followed_migrations',x'ff')";
    let config = config(&[
        ("INCLUDE_CHAT_IDS", "7"),
        ("FOLLOW_CHAT_MIGRATIONS", "true"),
    ]);
    for yields in [false, true] {
        let (mut l, p) = setup(&config).await;
        sqlx::raw_sql(NEW_CHAT).execute(&p).await.unwrap();
        let reaction = t::UpdateMessageReactions {
            peer: PeerId::from_bot_api_dialog_id(7).unwrap().into(),
            msg_id: 1,
            top_msg_id: None,
            saved_peer_id: None,
            reactions: aggregate(2, false),
        };
        let mut sweep = Sweep {
            steps: VecDeque::from([
                Step::Envelope(batch(vec![new(msg(7, 1, "a"))])),
                Step::Change(UNREADABLE),
                Step::Envelope(batch(vec![
                    new(msg(7, 2, "b")),
                    reaction.into(),
                    new(msg(9, 50, "not followed yet")),
                ])),
                Step::Change("DELETE FROM metadata WHERE key='followed_migrations'"),
                Step::Envelope(batch(vec![new(msg(9, 51, "found"))])),
            ]),
            pool: p.clone(),
            reload: l.scope_reload(),
            held: None,
            yields,
        };
        // One run takes every envelope. Only then the source ends it.
        assert!(l.drive(&mut sweep, &mut Offline, pending()).await.is_err());
        assert_eq!(sweep.steps.len(), 0, "{yields}");
        let stored: Vec<(i64, i64)> =
            sqlx::query_as("SELECT chat_id,id FROM messages ORDER BY chat_id,id")
                .fetch_all(&p)
                .await
                .unwrap();
        assert_eq!(stored, [(7, 1), (7, 2), (9, 51)], "{yields}");
        let q = "SELECT count(*) FROM reactions WHERE message_id=1 AND count=2";
        assert_eq!(scalar(&p, q).await, 1, "{yields}");

        // The first read has no set to keep: that start fails.
        sqlx::raw_sql(UNREADABLE).execute(&p).await.unwrap();
        let start = Listener::open(
            Database::Sqlite(p.clone()),
            config.for_account(1).unwrap(),
            100,
        );
        assert!(start.await.is_err());
        sqlx::raw_sql("DELETE FROM metadata WHERE key='followed_migrations'")
            .execute(&p)
            .await
            .unwrap();
        let start = Listener::open(
            Database::Sqlite(p.clone()),
            config.for_account(1).unwrap(),
            100,
        );
        assert!(start.await.is_ok());
    }
}

#[tokio::test]
async fn failed_checkpoint_does_not_spend_the_deletion_budget_twice() {
    let cfg = config(&[
        ("LISTEN_DELETIONS", "true"),
        ("MASS_OPERATION_THRESHOLD", "2"),
    ]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(
        &mut Offline,
        &batch(vec![new(msg(7, 2, "one")), new(msg(7, 3, "two"))]),
    )
    .await
    .unwrap();
    let mut feed = Feed {
        queue: VecDeque::from([batch(vec![delete(&[2])]), batch(vec![delete(&[3])])]),
        acks: 0,
        fail_ack: true,
        held: None,
    };
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    feed.fail_ack = false;
    // The source stops once both envelopes are checkpointed.
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(feed.acks, 2);
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM messages WHERE is_deleted=1").await,
        2
    );
    assert_eq!(l.stats().operations_discarded, 0);
}

#[tokio::test]
async fn a_failed_envelope_keeps_its_committed_deletion_charges() {
    let cfg = config(&[
        ("LISTEN_DELETIONS", "true"),
        ("DELETION_MODE", "hard"),
        ("MASS_OPERATION_THRESHOLD", "2"),
    ]);
    let (mut l, p) = setup(&cfg).await;
    let rows = (2..=5).map(|id| new(msg(7, id, "row"))).collect();
    l.apply(&mut Offline, &batch(rows)).await.unwrap();
    sqlx::query("CREATE TRIGGER fail_edit BEFORE UPDATE OF text ON messages WHEN NEW.id=5 BEGIN SELECT RAISE(ABORT,'retry'); END")
        .execute(&p)
        .await
        .unwrap();
    // Peerless deletions: once committed, 2 and 3 no longer resolve.
    let mut feed = Feed {
        queue: VecDeque::from([batch(vec![
            delete(&[2, 3, 4]),
            edit(msg(7, 5, "edited"), 55),
        ])]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(feed.acks, 0);
    sqlx::query("DROP TRIGGER fail_edit")
        .execute(&p)
        .await
        .unwrap();
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(feed.acks, 1);
    assert_eq!(
        scalar(
            &p,
            "SELECT count(*) FROM messages WHERE chat_id=7 AND id IN (2,3)"
        )
        .await,
        0
    );
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM messages WHERE chat_id=7 AND id=4").await,
        1
    );
    assert_eq!(
        scalar(
            &p,
            "SELECT count(*) FROM messages WHERE id=5 AND text='edited'"
        )
        .await,
        1
    );
    assert_eq!(l.stats().operations_discarded, 1);
}

#[tokio::test]
async fn a_failed_envelope_is_not_charged_again_on_retry() {
    let cfg = config(&[
        ("LISTEN_DELETIONS", "true"),
        ("MASS_OPERATION_THRESHOLD", "2"),
    ]);
    let (mut l, p) = setup(&cfg).await;
    let rows = (2..=4).map(|id| new(msg(7, id, "row"))).collect();
    l.apply(&mut Offline, &batch(rows)).await.unwrap();
    sqlx::query("CREATE TRIGGER fail_edit BEFORE UPDATE OF text ON messages WHEN NEW.id=4 BEGIN SELECT RAISE(ABORT,'retry'); END")
        .execute(&p)
        .await
        .unwrap();
    let mut feed = Feed {
        queue: VecDeque::from([
            batch(vec![delete(&[2]), edit(msg(7, 4, "edited"), 55)]),
            batch(vec![delete(&[3])]),
        ]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    sqlx::query("DROP TRIGGER fail_edit")
        .execute(&p)
        .await
        .unwrap();
    // The soft-deleted row still resolves, so the retry meets 2 again.
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(feed.acks, 2);
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM messages WHERE is_deleted=1").await,
        2
    );
    assert_eq!(l.stats().operations_discarded, 0);
}

#[tokio::test]
async fn retried_envelope_keeps_its_reaction_receipt_time() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(&mut Offline, &batch(vec![new(msg(7, 2, "one"))]))
        .await
        .unwrap();
    let mut feed = Feed {
        queue: VecDeque::from([batch(vec![react(4, false)])]),
        acks: 0,
        fail_ack: true,
        held: None,
    };
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(scalar(&p, "SELECT count FROM reactions").await, 4);
    // A newer observation commits while the source still holds the envelope.
    l.apply(&mut Offline, &batch(vec![react(6, false)]))
        .await
        .unwrap();
    feed.fail_ack = false;
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(feed.acks, 1);
    assert_eq!(scalar(&p, "SELECT count FROM reactions").await, 6);
}

#[tokio::test]
async fn a_held_receipt_does_not_move_to_another_envelope() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(&mut Offline, &batch(vec![new(msg(7, 2, "one"))]))
        .await
        .unwrap();
    let mut first = Feed {
        queue: VecDeque::from([batch(vec![react(4, false)])]),
        acks: 0,
        fail_ack: true,
        held: None,
    };
    assert!(l.drive(&mut first, &mut Offline, pending()).await.is_err());
    l.apply(&mut Offline, &batch(vec![react(6, false)]))
        .await
        .unwrap();
    // A fresh count from another source is newer than both.
    let mut second = Feed {
        queue: VecDeque::from([batch(vec![react(8, false)])]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    assert!(l.drive(&mut second, &mut Offline, pending()).await.is_err());
    assert_eq!(second.acks, 1);
    assert_eq!(scalar(&p, "SELECT count FROM reactions").await, 8);
}

#[tokio::test]
async fn immediate_reaction_frame_follows_the_committed_aggregate() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(
        &mut Offline,
        &batch(vec![new(msg(7, 2, "one")), react(2, false)]),
    )
    .await
    .unwrap();
    // A backup page received after this listener's next receipt holds 2.
    sqlx::query(
        "INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,previous_count,observed_at,source)
         SELECT account_id,chat_id,message_id,emoji,2,2,'2999-01-01 00:00:00.000000','backup' FROM reactions",
    )
    .execute(&p)
    .await
    .unwrap();
    let mut rx = l.subscribe();
    l.apply(&mut Offline, &batch(vec![react(1, false)]))
        .await
        .unwrap();
    assert_eq!(scalar(&p, "SELECT count FROM reactions").await, 2);
    while let Ok(frame) = rx.try_recv() {
        assert_ne!(frame["type"], "reaction");
    }
}

// The reaction writer registers a custom emoji in its own transaction. No
// second write after the commit may fail and cost the viewer its frame.
#[tokio::test]
async fn a_custom_reaction_is_registered_once_and_framed() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(&mut Offline, &batch(vec![new(msg(7, 2, "one"))]))
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER one_registration BEFORE INSERT ON custom_emoji
         WHEN EXISTS (SELECT 1 FROM custom_emoji WHERE document_id=NEW.document_id)
         BEGIN SELECT RAISE(ABORT,'second registration'); END",
    )
    .execute(&p)
    .await
    .unwrap();
    let mut rx = l.subscribe();
    l.apply(&mut Offline, &batch(vec![react(2, false)]))
        .await
        .unwrap();
    let mut frames = 0;
    while let Ok(frame) = rx.try_recv() {
        frames += usize::from(frame["type"] == "reaction");
    }
    assert_eq!(frames, 1);
    assert_eq!(scalar(&p, "SELECT document_id FROM custom_emoji").await, 99);
}

#[tokio::test]
async fn reaction_frame_follows_the_change_decided_under_the_write_lock() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(
        &mut Offline,
        &batch(vec![new(msg(7, 2, "one")), react(2, false)]),
    )
    .await
    .unwrap();
    // A backup observation of 3 that the writer meets under its lock, while
    // the aggregate an earlier read sees still holds 2.
    sqlx::query(
        "INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,previous_count,observed_at,source)
         SELECT account_id,chat_id,message_id,emoji,3,2,(SELECT MAX(observed_at) FROM reaction_history),'backup' FROM reactions",
    )
    .execute(&p)
    .await
    .unwrap();
    let mut rx = l.subscribe();
    l.apply(&mut Offline, &batch(vec![react(2, false)]))
        .await
        .unwrap();
    let mut frames = 0;
    while let Ok(frame) = rx.try_recv() {
        frames += usize::from(frame["type"] == "reaction");
    }
    assert_eq!(frames, 1);
    assert_eq!(
        scalar(
            &p,
            "SELECT count FROM reaction_history ORDER BY id DESC LIMIT 1"
        )
        .await,
        2
    );
}

#[tokio::test]
async fn edit_reaches_delivery_even_when_its_media_row_needs_a_retry() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", temp.path().to_str().unwrap())]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(&mut Offline, &batch(vec![new(msg(7, 2, "file"))]))
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,telegram_file_id,downloaded)
            VALUES(1,'7_2_document',7,2,'document','777',1);
        CREATE TRIGGER fail_capture BEFORE UPDATE ON media WHEN NEW.downloaded=1
            BEGIN SELECT RAISE(ABORT,'retry'); END;",
    )
    .execute(&p)
    .await
    .unwrap();
    let mut rx = l.subscribe();
    let update = batch(vec![edit(doc(12345), 55)]);
    assert!(l.apply(&mut Offline, &update).await.is_err());
    sqlx::query("DROP TRIGGER fail_capture")
        .execute(&p)
        .await
        .unwrap();
    l.apply(&mut Offline, &update).await.unwrap();
    assert_eq!(
        scalar(
            &p,
            "SELECT count(*) FROM media WHERE telegram_file_id='12345' AND downloaded=1"
        )
        .await,
        1
    );
    let mut edits = 0;
    while let Ok(frame) = rx.try_recv() {
        edits += usize::from(frame["type"] == "edit");
    }
    assert_eq!(edits, 1);
}

#[tokio::test]
async fn an_unfetched_replacement_reaches_the_edit_frame() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[
        ("BACKUP_PATH", temp.path().to_str().unwrap()),
        ("DOWNLOAD_MEDIA", "false"),
    ]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(&mut Offline, &batch(vec![new(msg(7, 2, "file"))]))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,telegram_file_id,downloaded)
            VALUES(1,'7_2_document',7,2,'document','777',1)",
    )
    .execute(&p)
    .await
    .unwrap();
    let mut rx = l.subscribe();
    l.apply(&mut Offline, &batch(vec![edit(doc(12345), 55)]))
        .await
        .unwrap();
    let mut media = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        if frame["type"] == "edit" {
            media.push(frame["data"]["media"].clone());
        }
    }
    assert_eq!(media.len(), 1);
    assert_eq!(media[0]["downloaded"], 0);
    assert_ne!(media[0]["id"], "7_2_document");
}

#[tokio::test]
async fn a_caption_edit_leaves_a_pending_backup_row_to_the_backup() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", temp.path().to_str().unwrap())]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(&mut Offline, &batch(vec![new(msg(7, 2, "file"))]))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,telegram_file_id,downloaded)
            VALUES(1,'7_2_document',7,2,'document','12345',0)",
    )
    .execute(&p)
    .await
    .unwrap();
    l.apply(&mut Offline, &batch(vec![edit(doc(12345), 55)]))
        .await
        .unwrap();
    assert_eq!(
        scalar(&p, "SELECT downloaded FROM media WHERE id='7_2_document'").await,
        0
    );
}

#[tokio::test]
async fn short_cached_file_is_downloaded_again_and_repaired() {
    for linked in [false, cfg!(unix)] {
        let root = tempfile::tempdir().unwrap();
        let cfg = config(&[("BACKUP_PATH", root.path().to_str().unwrap())]);
        let (mut l, p) = setup(&cfg).await;
        let chat = cfg.media_path.join("7");
        std::fs::create_dir_all(&chat).unwrap();
        let short = if linked {
            let shared = cfg.media_path.join("_shared/03");
            std::fs::create_dir_all(&shared).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink("../_shared/03/12345_test.bin", chat.join("12345_test.bin"))
                .unwrap();
            shared.join("12345_test.bin")
        } else {
            chat.join("12345_test.bin")
        };
        std::fs::write(&short, [1, 2]).unwrap();
        l.apply(&mut Offline, &batch(vec![new(doc(12345))]))
            .await
            .unwrap();
        let path: String = sqlx::query_scalar(
            "SELECT file_path FROM media WHERE telegram_file_id='12345' AND downloaded=1 AND file_size=3",
        )
        .fetch_one(&p)
        .await
        .unwrap();
        assert_eq!(std::fs::read(path).unwrap(), [1, 2, 3], "linked {linked}");
        assert_eq!(std::fs::read(&short).unwrap(), [1, 2, 3], "linked {linked}");
    }
}

// A client whose download outlasts a one-second DOWNLOAD_TIMEOUT_SECONDS.
struct SlowDownload;
impl Client for SlowDownload {
    async fn dialogs(&mut self, _: bool) -> Result<Vec<User>> {
        panic!()
    }
    async fn history(&mut self, _: i64, _: i64) -> Result<()> {
        panic!()
    }
    fn history_observed_at(&self) -> chrono::NaiveDateTime {
        unreachable!("a listener never returns history rows")
    }
    async fn next_message(&mut self) -> Result<Option<Message>> {
        panic!()
    }
    async fn pinned(&mut self, _: i64, _: usize) -> Result<Vec<i64>> {
        panic!()
    }
    async fn folders(&mut self) -> Result<Vec<Folder>> {
        panic!()
    }
    async fn download(&mut self, _: i64, _: i64, doc: &Document) -> Result<Vec<u8>> {
        assert_eq!(doc.id, 12345);
        // Move the clock past the configured limit while the transfer runs.
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        tokio::time::resume();
        Ok(vec![1, 2, 3])
    }
}

// DOWNLOAD_TIMEOUT_SECONDS limits the backup only. A live download has no
// time limit, as in 9.x.
#[tokio::test]
async fn a_live_download_has_no_time_limit() {
    let root = tempfile::tempdir().unwrap();
    let cfg = config(&[
        ("BACKUP_PATH", root.path().to_str().unwrap()),
        ("DOWNLOAD_TIMEOUT_SECONDS", "1"),
    ]);
    let (mut listener, pool) = setup(&cfg).await;
    let mut feed = Feed {
        queue: VecDeque::from([batch(vec![new(doc(12345))])]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    assert!(
        listener
            .drive(&mut feed, &mut SlowDownload, pending())
            .await
            .is_err()
    );
    let paths: Vec<String> = sqlx::query_scalar(
        "SELECT file_path FROM media WHERE chat_id=7 AND downloaded=1 AND file_size=3",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(paths.len(), 1);
    assert_eq!(std::fs::read(&paths[0]).unwrap(), [1, 2, 3]);
}

// The deletion limiter keeps its state in the archive. A restart, a replayed
// envelope and a second listener all meet the charges already made.
fn guarded(threshold: &'static str) -> Config {
    config(&[
        ("LISTEN_DELETIONS", "true"),
        ("DELETION_MODE", "hard"),
        ("MASS_OPERATION_THRESHOLD", threshold),
        ("MASS_OPERATION_WINDOW_SECONDS", "30"),
    ])
}
fn instant(seconds: i64) -> chrono::NaiveDateTime {
    chrono::DateTime::from_timestamp(1_735_689_600 + seconds, 0)
        .unwrap()
        .naive_utc()
}
async fn reopen<'c>(db: &Database, cfg: &'c Config) -> Listener<'c> {
    Listener::open(db.clone(), cfg.for_account(1).unwrap(), 100)
        .await
        .unwrap()
}
async fn count(db: &Database, q: &'static str) -> i64 {
    match db {
        Database::Sqlite(p) => sqlx::query_scalar(q).fetch_one(p).await.unwrap(),
        Database::Postgres(p) => sqlx::query_scalar(q).fetch_one(p).await.unwrap(),
    }
}
async fn limiter_row(db: &Database) -> Option<String> {
    const Q: &str = "SELECT value FROM metadata WHERE key='listener:deletion:1:7'";
    match db {
        Database::Sqlite(p) => sqlx::query_scalar(Q).fetch_optional(p).await.unwrap(),
        Database::Postgres(p) => sqlx::query_scalar(Q).fetch_optional(p).await.unwrap(),
    }
}
async fn rows(l: &mut Listener<'_>, ids: std::ops::RangeInclusive<i32>) {
    let rows = ids.map(|id| new(msg(7, id, "row"))).collect();
    l.apply(&mut Offline, &batch(rows)).await.unwrap();
}

async fn a_denial_survives_a_restart(db: Database) {
    let _clock = ta_clock::fix(instant(0).and_utc());
    let cfg = guarded("1");
    let mut l = reopen(&db, &cfg).await;
    rows(&mut l, 2..=3).await;
    let mut feed = Feed {
        queue: VecDeque::from([batch(vec![delete(&[2, 3])])]),
        acks: 0,
        fail_ack: true,
        held: None,
    };
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(
        count(&db, "SELECT count(*) FROM messages WHERE id=3").await,
        1
    );
    drop(l);
    // The transport redelivers the envelope to a restarted listener.
    let mut l = reopen(&db, &cfg).await;
    feed.fail_ack = false;
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(feed.acks, 1);
    assert_eq!(
        count(&db, "SELECT count(*) FROM messages WHERE id=2").await,
        0
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM messages WHERE id=3").await,
        1
    );
}

async fn charges_survive_a_restart(db: Database) {
    let _clock = ta_clock::fix(instant(0).and_utc());
    let cfg = guarded("1");
    let mut l = reopen(&db, &cfg).await;
    rows(&mut l, 2..=3).await;
    l.apply(&mut Offline, &batch(vec![delete(&[2])]))
        .await
        .unwrap();
    drop(l);
    let mut l = reopen(&db, &cfg).await;
    l.apply(&mut Offline, &batch(vec![delete(&[3])]))
        .await
        .unwrap();
    assert_eq!(
        count(&db, "SELECT count(*) FROM messages WHERE id=2").await,
        0
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM messages WHERE id=3").await,
        1
    );
    assert_eq!(l.stats().rate_limit_trips, 1);
}

#[tokio::test]
async fn a_denied_deletion_stays_denied_after_a_restart() {
    let (_, p) = setup(&config(&[])).await;
    a_denial_survives_a_restart(Database::Sqlite(p)).await;
}

#[tokio::test]
async fn deletion_charges_survive_a_restart() {
    let (_, p) = setup(&config(&[])).await;
    charges_survive_a_restart(Database::Sqlite(p)).await;
}

#[tokio::test]
async fn two_listeners_charge_one_window() {
    let _clock = ta_clock::fix(instant(0).and_utc());
    let cfg = guarded("2");
    let (mut a, p) = setup(&cfg).await;
    let db = Database::Sqlite(p);
    let mut b = reopen(&db, &cfg).await;
    rows(&mut a, 2..=4).await;
    // A listener follows a chat once it has seen a message there.
    rows(&mut b, 5..=5).await;
    // The first charge for the chat creates its row.
    assert_eq!(limiter_row(&db).await, None);
    let (mut one, mut two) = (Offline, Offline);
    let (left, right) = (batch(vec![delete(&[2])]), batch(vec![delete(&[3])]));
    let (first, second) = tokio::join!(a.apply(&mut one, &left), b.apply(&mut two, &right));
    first.unwrap();
    second.unwrap();
    let row: Value = serde_json::from_str(&limiter_row(&db).await.unwrap()).unwrap();
    assert_eq!(row["charges"].as_array().unwrap().len(), 2);
    // Both charges count against the third deletion.
    a.apply(&mut Offline, &batch(vec![delete(&[4])]))
        .await
        .unwrap();
    assert_eq!(
        count(&db, "SELECT count(*) FROM messages WHERE id IN (2,3)").await,
        0
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM messages WHERE id=4").await,
        1
    );
}

#[tokio::test]
async fn an_expired_denial_is_decided_again() {
    let cfg = guarded("1");
    let (mut l, p) = setup(&cfg).await;
    {
        let _clock = ta_clock::fix(instant(0).and_utc());
        rows(&mut l, 2..=5).await;
        sqlx::query("CREATE TRIGGER fail_edit BEFORE UPDATE OF text ON messages WHEN NEW.id=5 BEGIN SELECT RAISE(ABORT,'retry'); END")
            .execute(&p)
            .await
            .unwrap();
        let held = batch(vec![delete(&[2, 3]), edit(msg(7, 5, "edited"), 55)]);
        assert!(l.apply(&mut Offline, &held).await.is_err());
        sqlx::query("DROP TRIGGER fail_edit")
            .execute(&p)
            .await
            .unwrap();
    }
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM messages WHERE id=3").await,
        1
    );
    // Another envelope after the window decides afresh.
    let _clock = ta_clock::fix(instant(31).and_utc());
    l.apply(&mut Offline, &batch(vec![delete(&[3])]))
        .await
        .unwrap();
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM messages WHERE id=3").await,
        0
    );
}

#[tokio::test]
async fn an_unreadable_limiter_row_is_replaced() {
    let _clock = ta_clock::fix(instant(0).and_utc());
    let cfg = guarded("1");
    let (mut l, p) = setup(&cfg).await;
    rows(&mut l, 2..=2).await;
    sqlx::query("INSERT INTO metadata(key,value) VALUES('listener:deletion:1:7','not json')")
        .execute(&p)
        .await
        .unwrap();
    l.apply(&mut Offline, &batch(vec![delete(&[2])]))
        .await
        .unwrap();
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM messages WHERE id=2").await,
        0
    );
    assert_eq!(
        limiter_row(&Database::Sqlite(p)).await.unwrap(),
        r#"{"blocked_at":null,"charges":[[2,"2025-01-01T00:00:00.000000Z",false]]}"#
    );
}

#[tokio::test]
async fn a_failed_deletion_leaves_no_charge() {
    let _clock = ta_clock::fix(instant(0).and_utc());
    let cfg = guarded("1");
    let (mut l, p) = setup(&cfg).await;
    rows(&mut l, 2..=2).await;
    sqlx::query("CREATE TRIGGER fail_delete BEFORE DELETE ON messages WHEN OLD.id=2 BEGIN SELECT RAISE(ABORT,'retry'); END")
        .execute(&p)
        .await
        .unwrap();
    let envelope = batch(vec![delete(&[2])]);
    assert!(l.apply(&mut Offline, &envelope).await.is_err());
    // The charge was written in the deletion's transaction and rolled back.
    assert_eq!(limiter_row(&Database::Sqlite(p.clone())).await, None);
    sqlx::query("DROP TRIGGER fail_delete")
        .execute(&p)
        .await
        .unwrap();
    l.apply(&mut Offline, &envelope).await.unwrap();
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM messages WHERE id=2").await,
        0
    );
    assert_eq!(l.stats().rate_limit_trips, 0);
}

// A trip that rolls back is decided again on redelivery, so it must not
// count in the stats until its transaction commits.
#[tokio::test]
async fn a_rolled_back_trip_is_not_counted() {
    let _clock = ta_clock::fix(instant(0).and_utc());
    let cfg = guarded("1");
    let (mut l, p) = setup(&cfg).await;
    rows(&mut l, 2..=3).await;
    l.apply(&mut Offline, &batch(vec![delete(&[2])]))
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER fail_charge BEFORE UPDATE ON metadata WHEN NEW.key='listener:deletion:1:7' BEGIN SELECT RAISE(ABORT,'retry'); END")
        .execute(&p)
        .await
        .unwrap();
    assert!(
        l.apply(&mut Offline, &batch(vec![delete(&[3])]))
            .await
            .is_err()
    );
    let stats = l.stats();
    assert_eq!(
        (
            stats.rate_limit_trips,
            stats.operations_discarded,
            stats.last_rate_limit
        ),
        (0, 0, None)
    );
}

#[tokio::test]
async fn the_limiter_row_is_read_by_its_primary_key() {
    let (_, p) = setup(&config(&[])).await;
    let plan: Vec<(i64, i64, i64, String)> =
        sqlx::query_as("EXPLAIN QUERY PLAN SELECT value FROM metadata WHERE key=$1")
            .bind("listener:deletion:1:7")
            .fetch_all(&p)
            .await
            .unwrap();
    assert!(
        plan.iter().any(|row| row
            .3
            .contains("USING INDEX sqlite_autoindex_metadata_1 (key=?)")),
        "{plan:#?}"
    );
}

#[tokio::test]
async fn identical_updates_from_another_source_get_their_own_receipt() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(&mut Offline, &batch(vec![new(msg(7, 2, "one"))]))
        .await
        .unwrap();
    let mut first = Feed {
        queue: VecDeque::from([batch(vec![react(4, false)])]),
        acks: 0,
        fail_ack: true,
        held: None,
    };
    assert!(l.drive(&mut first, &mut Offline, pending()).await.is_err());
    l.apply(&mut Offline, &batch(vec![react(6, false)]))
        .await
        .unwrap();
    // The same updates from another source are a newer observation.
    let mut second = Feed {
        queue: VecDeque::from([batch(vec![react(4, false)])]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    assert!(l.drive(&mut second, &mut Offline, pending()).await.is_err());
    assert_eq!(second.acks, 1);
    assert_eq!(scalar(&p, "SELECT count FROM reactions").await, 4);
}

async fn replacement_fixture(cfg: &Config) -> (Listener<'_>, SqlitePool) {
    let (mut l, p) = setup(cfg).await;
    l.apply(&mut Offline, &batch(vec![new(msg(7, 2, "file"))]))
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,telegram_file_id,downloaded)
            VALUES(1,'7_2_document',7,2,'document','777',1);
        CREATE TRIGGER fail_capture BEFORE UPDATE ON media WHEN NEW.downloaded=1
            BEGIN SELECT RAISE(ABORT,'retry'); END;",
    )
    .execute(&p)
    .await
    .unwrap();
    (l, p)
}
const FETCHED: &str = "SELECT count(*) FROM media WHERE telegram_file_id='12345' AND downloaded=1";

#[tokio::test]
async fn a_failed_standalone_envelope_lends_its_replacement_to_no_other() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", temp.path().to_str().unwrap())]);
    let (mut l, p) = replacement_fixture(&cfg).await;
    assert!(
        l.apply(&mut Offline, &batch(vec![edit(doc(12345), 55)]))
            .await
            .is_err()
    );
    sqlx::query("DROP TRIGGER fail_capture")
        .execute(&p)
        .await
        .unwrap();
    // A later edit that keeps the file leaves the pending row to the backup.
    l.apply(&mut Offline, &batch(vec![edit(doc(12345), 56)]))
        .await
        .unwrap();
    assert_eq!(scalar(&p, FETCHED).await, 0);
}

#[tokio::test]
async fn a_standalone_envelope_keeps_the_held_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", temp.path().to_str().unwrap())]);
    let (mut l, p) = replacement_fixture(&cfg).await;
    let mut feed = Feed {
        queue: VecDeque::from([batch(vec![edit(doc(12345), 55)])]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(feed.acks, 0);
    sqlx::query("DROP TRIGGER fail_capture")
        .execute(&p)
        .await
        .unwrap();
    l.apply(&mut Offline, &batch(vec![new(msg(7, 9, "other"))]))
        .await
        .unwrap();
    // The held envelope still retries its own replacement.
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(feed.acks, 1);
    assert_eq!(scalar(&p, FETCHED).await, 1);
}

/// A transport that stops at its first file transfer: it sets the flag,
/// then waits forever.
struct Stalled(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl Client for Stalled {
    async fn dialogs(&mut self, _: bool) -> Result<Vec<User>> {
        panic!()
    }
    async fn history(&mut self, _: i64, _: i64) -> Result<()> {
        panic!()
    }
    fn history_observed_at(&self) -> chrono::NaiveDateTime {
        unreachable!("a listener never returns history rows")
    }
    async fn next_message(&mut self) -> Result<Option<Message>> {
        panic!()
    }
    async fn pinned(&mut self, _: i64, _: usize) -> Result<Vec<i64>> {
        panic!()
    }
    async fn folders(&mut self) -> Result<Vec<Folder>> {
        panic!()
    }
    async fn download(&mut self, _: i64, _: i64, _: &Document) -> Result<Vec<u8>> {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        pending().await
    }
}

// A standalone call that is dropped midway must not take the held
// envelope's replacements with it: the retry still fetches its file.
#[tokio::test]
async fn a_dropped_standalone_call_keeps_the_held_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let cfg = config(&[("BACKUP_PATH", temp.path().to_str().unwrap())]);
    let (mut l, p) = replacement_fixture(&cfg).await;
    let mut feed = Feed {
        queue: VecDeque::from([batch(vec![edit(doc(12345), 55)])]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(feed.acks, 0);
    sqlx::query("DROP TRIGGER fail_capture")
        .execute(&p)
        .await
        .unwrap();
    let reached = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut stalled = Stalled(reached.clone());
    let mut other = doc(999);
    other.id = 9;
    let envelope = batch(vec![new(other)]);
    {
        let mut apply = std::pin::pin!(l.apply(&mut stalled, &envelope));
        std::future::poll_fn(|cx| match apply.as_mut().poll(cx) {
            std::task::Poll::Ready(r) => panic!("the call ended: {r:?}"),
            std::task::Poll::Pending if reached.load(std::sync::atomic::Ordering::SeqCst) => {
                std::task::Poll::Ready(())
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        })
        .await;
    }
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(feed.acks, 1);
    assert_eq!(scalar(&p, FETCHED).await, 1);
}

#[tokio::test]
async fn a_retried_standalone_envelope_keeps_its_receipt_time() {
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    l.apply(&mut Offline, &batch(vec![new(msg(7, 2, "one"))]))
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER fail_history BEFORE INSERT ON reaction_history BEGIN SELECT RAISE(ABORT,'retry'); END")
        .execute(&p)
        .await
        .unwrap();
    let envelope = batch(vec![react(4, false)]);
    assert!(l.apply(&mut Offline, &envelope).await.is_err());
    sqlx::query("DROP TRIGGER fail_history")
        .execute(&p)
        .await
        .unwrap();
    // A newer observation commits through the driver before the retry.
    let mut feed = Feed {
        queue: VecDeque::from([batch(vec![react(6, false)])]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    assert!(l.drive(&mut feed, &mut Offline, pending()).await.is_err());
    assert_eq!(scalar(&p, "SELECT count FROM reactions").await, 6);
    l.apply(&mut Offline, &envelope).await.unwrap();
    assert_eq!(scalar(&p, "SELECT count FROM reactions").await, 6);
}

// PostgreSQL runs the restart cases on a socket-only cluster (ci/integration.sh).
// The limiter row is one exact primary-key lookup, never a key range, so the
// database collation cannot change which rows it reads.
async fn postgres(name: &str) -> Database {
    let socket = std::env::var("TA_LISTENER_TEST_SOCKET").unwrap();
    let options = sqlx::postgres::PgConnectOptions::new()
        .socket(socket)
        .username("fixture")
        .database(name);
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .unwrap();
    let db = Database::Postgres(pool);
    db.migrate().await.unwrap();
    db
}

// Another writer holds the chat's limiter row. The listener's charge waits
// for that transaction and then counts its charge as well, so both are open
// at once and neither charge is lost.
#[tokio::test]
#[ignore = "requires an empty disposable PostgreSQL database on a dedicated Unix socket"]
async fn postgres_a_charge_waits_for_another_writer_of_its_row() {
    let _clock = ta_clock::fix(instant(0).and_utc());
    let db = postgres("listener_concurrent").await;
    let cfg = guarded("2");
    let mut l = reopen(&db, &cfg).await;
    rows(&mut l, 2..=3).await;
    let Database::Postgres(pool) = &db else {
        unreachable!()
    };
    sqlx::query("INSERT INTO metadata(key,value) VALUES('listener:deletion:1:7','')")
        .execute(pool)
        .await
        .unwrap();
    let mut other = pool.begin().await.unwrap();
    sqlx::query("SELECT value FROM metadata WHERE key='listener:deletion:1:7' FOR UPDATE")
        .execute(&mut *other)
        .await
        .unwrap();
    let removal = batch(vec![delete(&[3])]);
    let mut source = Offline;
    let writer = async move {
        // Commit only once the listener waits for this row.
        let mut polls = 0;
        while sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname=current_database() AND wait_event_type='Lock'",
        )
        .fetch_one(pool)
        .await
        .unwrap()
            == 0
        {
            polls += 1;
            assert!(polls < 10_000, "the listener never waited for the row");
        }
        sqlx::query("UPDATE metadata SET value=$1 WHERE key='listener:deletion:1:7'")
            .bind(r#"{"blocked_at":null,"charges":[[2,"2025-01-01T00:00:00.000000Z",false]]}"#)
            .execute(&mut *other)
            .await
            .unwrap();
        other.commit().await.unwrap();
    };
    let (applied, ()) = tokio::join!(l.apply(&mut source, &removal), writer);
    applied.unwrap();
    let row: Value = serde_json::from_str(&limiter_row(&db).await.unwrap()).unwrap();
    assert_eq!(row["charges"].as_array().unwrap().len(), 2);
}

#[tokio::test]
#[ignore = "requires an empty disposable PostgreSQL database on a dedicated Unix socket"]
async fn postgres_denied_deletion_stays_denied_after_a_restart() {
    let db = postgres("listener_restart").await;
    a_denial_survives_a_restart(db.clone()).await;
    let Database::Postgres(p) = &db else {
        unreachable!()
    };
    let mut c = p.acquire().await.unwrap();
    sqlx::query("SET enable_seqscan=off")
        .execute(&mut *c)
        .await
        .unwrap();
    let plan: Vec<String> =
        sqlx::query_scalar("EXPLAIN SELECT value FROM metadata WHERE key=$1 FOR UPDATE")
            .bind("listener:deletion:1:7")
            .fetch_all(&mut *c)
            .await
            .unwrap();
    assert!(
        plan.iter()
            .any(|step| step.contains("Index Scan using metadata_pkey")),
        "{plan:#?}"
    );
}

#[tokio::test]
#[ignore = "requires an empty disposable PostgreSQL database on a dedicated Unix socket"]
async fn postgres_deletion_charges_survive_a_restart() {
    charges_survive_a_restart(postgres("listener_charges").await).await;
}

// 9.14.2's listener downloads through a media folder or a chat folder that is
// a link to another disk (listener.py:1415, os.makedirs follows links); only
// links into _shared are confined (message_utils.py:330-338).
#[cfg(unix)]
#[tokio::test]
async fn a_live_download_goes_through_a_linked_media_or_chat_folder() {
    for linked_root in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let disk = dir.path().join("disk");
        std::fs::create_dir(&disk).unwrap();
        let backup = dir.path().join("backup");
        std::fs::create_dir(&backup).unwrap();
        let cfg = config(&[("BACKUP_PATH", backup.to_str().unwrap())]);
        if linked_root {
            std::os::unix::fs::symlink(&disk, &cfg.media_path).unwrap();
        } else {
            std::fs::create_dir(&cfg.media_path).unwrap();
            std::os::unix::fs::symlink(&disk, cfg.media_path.join("7")).unwrap();
        }
        let (mut l, p) = setup(&cfg).await;
        l.apply(&mut Offline, &batch(vec![new(doc(12345))]))
            .await
            .unwrap();
        let path: Option<String> = sqlx::query_scalar(
            "SELECT file_path FROM media WHERE telegram_file_id='12345' AND downloaded=1",
        )
        .fetch_optional(&p)
        .await
        .unwrap();
        let case = format!("linked root {linked_root}");
        let path = path.unwrap_or_else(|| panic!("no download: {case}"));
        assert_eq!(std::fs::read(&path).unwrap(), [1, 2, 3], "{case}");
        assert_eq!(
            std::fs::read(cfg.media_path.join("7/12345_test.bin")).unwrap(),
            [1, 2, 3],
            "{case}"
        );
    }
}

// A chat folder linked to another mount. With DEDUPLICATE_MEDIA on, the file
// is published under _shared, on the media folder's mount, so the download
// is staged there: a rename from the chat folder's mount fails (EXDEV). The
// second filesystem is /dev/shm on Linux, /tmp or the target dir on another
// volume, or TA_TEST_OTHER_FS.
#[cfg(unix)]
#[tokio::test]
async fn a_live_download_into_a_chat_folder_on_another_filesystem() {
    use std::os::unix::fs::MetadataExt;
    let device = |p: &std::path::Path| std::fs::metadata(p).map(|m| m.dev()).ok();
    let base = std::env::temp_dir();
    let other = [
        std::env::var_os("TA_TEST_OTHER_FS").map(std::path::PathBuf::from),
        Some("/dev/shm".into()),
        Some("/tmp".into()),
        Some(env!("CARGO_TARGET_TMPDIR").into()),
    ]
    .into_iter()
    .flatten()
    .find(|p| device(p).is_some() && device(p) != device(&base));
    let Some(other) = other else {
        let msg = format!("skipped: no second filesystem beside {}", base.display());
        let ci = std::env::var("CI").is_ok_and(|v| !matches!(v.as_str(), "" | "false" | "0"));
        if ci {
            panic!("{msg}");
        }
        eprintln!("{msg}");
        return;
    };
    for deduplicate in ["true", "false"] {
        let dir = tempfile::tempdir_in(&base).unwrap();
        let disk = tempfile::tempdir_in(&other).unwrap();
        let backup = dir.path().join("backup");
        std::fs::create_dir(&backup).unwrap();
        let cfg = config(&[
            ("BACKUP_PATH", backup.to_str().unwrap()),
            ("DEDUPLICATE_MEDIA", deduplicate),
        ]);
        std::fs::create_dir(&cfg.media_path).unwrap();
        std::os::unix::fs::symlink(disk.path(), cfg.media_path.join("7")).unwrap();
        let (mut l, p) = setup(&cfg).await;
        l.apply(&mut Offline, &batch(vec![new(doc(12345))]))
            .await
            .unwrap();
        let path: Option<String> = sqlx::query_scalar(
            "SELECT file_path FROM media WHERE telegram_file_id='12345' AND downloaded=1",
        )
        .fetch_optional(&p)
        .await
        .unwrap();
        let case = format!("deduplicate {deduplicate}");
        let path = path.unwrap_or_else(|| panic!("no download: {case}"));
        assert_eq!(std::fs::read(&path).unwrap(), [1, 2, 3], "{case}");
        assert_eq!(
            std::fs::read(cfg.media_path.join("7/12345_test.bin")).unwrap(),
            [1, 2, 3],
            "{case}"
        );
    }
}

// #862, as the 9.15.1 listener: a group or channel message without from_id
// comes from the chat itself (an anonymous admin), outgoing or not. It keeps
// the admin's signature and takes the chat's title when the update names it.
#[tokio::test]
async fn an_anonymous_admin_is_stored_as_the_group_with_its_signature() {
    use ta_telegram::tl::{Deserializable, Serializable};
    let cfg = config(&[]);
    let (mut l, p) = setup(&cfg).await;
    // A synthetic basic group: flags, id, title, chatPhotoEmpty, participants, date, version.
    let mut bytes = Vec::new();
    bytes.extend(0i32.to_bytes());
    bytes.extend(9i64.to_bytes());
    bytes.extend("Test Group".to_owned().to_bytes());
    bytes.extend(0x37c1_011c_u32.to_bytes());
    for n in [3i32, 1, 1] {
        bytes.extend(n.to_bytes());
    }
    let group = t::Chat::from_bytes(&bytes).unwrap();
    // A synthetic megagroup: flags (megagroup), flags2, id, title, chatPhotoEmpty, date.
    let mut bytes = Vec::new();
    bytes.extend(256i32.to_bytes());
    bytes.extend(0i32.to_bytes());
    bytes.extend(12i64.to_bytes());
    bytes.extend("Test Megagroup".to_owned().to_bytes());
    bytes.extend(0x37c1_011c_u32.to_bytes());
    bytes.extend(1i32.to_bytes());
    let megagroup = t::Channel::from_bytes(&bytes).unwrap();
    let mut anonymous = msg(-9, 2, "hello");
    anonymous.post_author = Some("Admin Title".into());
    let mut own = msg(-9, 3, "mine");
    own.out = true;
    let mut post = msg(-1_000_000_000_012, 4, "post");
    post.out = true;
    let mut envelope = batch(vec![new(anonymous), new(own), new(post)]);
    envelope.2.push(group.into());
    envelope.2.push(megagroup.into());
    l.apply(&mut Offline, &envelope).await.unwrap();
    // chat_id, id, sender_id, sender_name, raw_data
    type Row = (i64, i64, Option<i64>, Option<String>, Option<String>);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT chat_id,id,sender_id,sender_name,raw_data FROM messages ORDER BY id",
    )
    .fetch_all(&p)
    .await
    .unwrap();
    let author = |raw: &Option<String>| {
        raw.as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v["post_author"].as_str().map(str::to_owned))
    };
    let got: Vec<_> = rows
        .iter()
        .map(|(chat, id, sender, name, raw)| (*chat, *id, *sender, name.clone(), author(raw)))
        .collect();
    assert_eq!(
        got,
        [
            (
                -9,
                2,
                Some(-9),
                Some("Test Group".into()),
                Some("Admin Title".into())
            ),
            (-9, 3, Some(-9), Some("Test Group".into()), None),
            (
                -1_000_000_000_012,
                4,
                Some(-1_000_000_000_012),
                Some("Test Megagroup".into()),
                None
            ),
        ]
    );
}

#[tokio::test]
async fn private_message_without_an_entity_uses_the_known_sender() {
    let cfg = config(&[]);
    let (mut listener, pool) = setup(&cfg).await;
    sqlx::query(
        "INSERT INTO chats(account_id,id,ref,type,first_name,last_synced_message_id)
                VALUES($1,123456789,'test','private','Testa',0)",
    )
    .bind(listener.account_id())
    .execute(&pool)
    .await
    .unwrap();
    let update = batch(vec![new(msg(123456789, 1, "synthetic probe word"))]);
    listener.apply(&mut Offline, &update).await.unwrap();
    let row: (i64, Option<String>) =
        sqlx::query_as("SELECT sender_id,sender_name FROM messages WHERE id=1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(row, (123456789, Some("Testa".into())));
}

#[tokio::test]
async fn listener_logs_one_private_info_line_per_save() {
    const CHILD: &str = "TA_TEST_LISTENER_LOG";
    if let Ok(level) = std::env::var(CHILD) {
        let root = tempfile::tempdir().unwrap();
        let cfg = config(&[
            ("BACKUP_PATH", root.path().to_str().unwrap()),
            ("CHAT_IDS", "7"),
            ("LOG_LEVEL", &level),
            ("LISTEN_NEW_MESSAGES", "true"),
            ("LISTEN_NEW_MESSAGES_MEDIA", "false"),
        ]);
        let (mut listener, _) = setup(&cfg).await;
        for message in [msg(7, 123456789, "private sample"), doc(12345)] {
            listener
                .apply(&mut Offline, &batch(vec![new(message)]))
                .await
                .unwrap();
        }
        let mut attachment = doc(12345);
        attachment.id = 123456791;
        for message in [
            msg(7, 123456790, "private backfill"),
            attachment,
            // A later edit of a known row must not log another save.
            msg(7, 123456790, "private revision"),
        ] {
            listener
                .apply(&mut Offline, &batch(vec![edit(message, 50)]))
                .await
                .unwrap();
        }
        assert_eq!(listener.stats().new_messages_saved, 2);
        assert_eq!(listener.stats().edits_stored_as_new, 2);
        return;
    }

    for level in ["INFO", "WARNING"] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "listener_logs_one_private_info_line_per_save",
                "--nocapture",
            ])
            .env(CHILD, level)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{err}");
        let lines: Vec<_> = err
            .lines()
            .filter(|line| {
                line.contains("New message saved") || line.contains("Message stored from an edit")
            })
            .collect();
        if level == "INFO" {
            assert_eq!(
                lines,
                [
                    "📩 New message saved",
                    "📩 New message saved [document]",
                    "📩 Message stored from an edit",
                    "📩 Message stored from an edit [document]",
                ],
                "expected one private INFO line per save, including edit backfills"
            );
        } else {
            assert!(lines.is_empty());
        }
    }
}

#[tokio::test]
async fn saved_counts_survive_retries_and_snapshot_errors() {
    let cfg = config(&[]);
    let (mut listener, pool) = setup(&cfg).await;
    let incoming = batch(vec![new(msg(7, 123456789, "Test User"))]);
    listener.apply(&mut Offline, &incoming).await.unwrap();
    listener.apply(&mut Offline, &incoming).await.unwrap();
    assert_eq!(
        listener.stats().new_messages_saved,
        1,
        "retry counted a second save"
    );
    sqlx::query("DROP TABLE message_snapshots")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        listener
            .apply(&mut Offline, &batch(vec![edit(poll_message(), 50)]))
            .await
            .is_err()
    );
    assert_eq!(
        scalar(&pool, "SELECT count(*) FROM messages WHERE id=2").await,
        1
    );
    assert_eq!(listener.stats().edits_stored_as_new, 1);
    let mut poll = poll_message();
    poll.id = 123456790;
    let retry = batch(vec![new(poll)]);
    assert!(listener.apply(&mut Offline, &retry).await.is_err());
    assert!(listener.apply(&mut Offline, &retry).await.is_err());
    assert_eq!(listener.stats().new_messages_saved, 2);
}

#[tokio::test]
async fn saved_lines_follow_commits_even_if_a_snapshot_fails() {
    const CHILD: &str = "TA_LISTENER_TEST_SNAPSHOT_ERROR";
    if std::env::var_os(CHILD).is_some() {
        let cfg = config(&[("LOG_LEVEL", "INFO")]);
        let (mut listener, pool) = setup(&cfg).await;
        let incoming = batch(vec![new(msg(7, 123456789, "Test User"))]);
        listener.apply(&mut Offline, &incoming).await.unwrap();
        listener.apply(&mut Offline, &incoming).await.unwrap();
        sqlx::query("DROP TABLE message_snapshots")
            .execute(&pool)
            .await
            .unwrap();
        assert!(
            listener
                .apply(&mut Offline, &batch(vec![edit(poll_message(), 50)]))
                .await
                .is_err()
        );
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "saved_lines_follow_commits_even_if_a_snapshot_fails",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{err}");
    let lines: Vec<_> = err.lines().filter(|s| s.contains("📩")).collect();
    assert_eq!(
        lines,
        [
            "📩 New message saved",
            "📩 Message stored from an edit [poll]"
        ]
    );
}

#[tokio::test]
async fn listener_stores_the_sender_name_the_receiving_account_saw() {
    let cfg = config(&[
        ("TG_ACCOUNT_1_API_ID", "1"),
        ("TG_ACCOUNT_1_API_HASH", "test-one"),
        ("TG_ACCOUNT_1_PHONE_NUMBER", "+10000000001"),
        ("TG_ACCOUNT_2_API_ID", "2"),
        ("TG_ACCOUNT_2_API_HASH", "test-two"),
        ("TG_ACCOUNT_2_PHONE_NUMBER", "+10000000002"),
    ]);
    let mut results = Vec::new();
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
        sqlx::query(
            "INSERT INTO chats(account_id,id,ref,type,first_name,last_synced_message_id)
            VALUES($1,123456789,'test','private','Testa',0)",
        )
        .bind(listeners[0].account_id())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO users(id,first_name,is_bot) VALUES(123456789,'Testa',0)")
            .execute(&pool)
            .await
            .unwrap();
        for i in order {
            let update = batch(vec![new(msg(123456789, 1, "synthetic probe word"))]);
            listeners[i].apply(&mut Offline, &update).await.unwrap();
        }
        for listener in &listeners {
            let name: Option<String> =
                sqlx::query_scalar("SELECT sender_name FROM messages WHERE account_id=$1 AND id=1")
                    .bind(listener.account_id())
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            results.push(name);
        }
    }
    assert_eq!(
        results,
        [Some("Testa".into()), None, Some("Testa".into()), None]
    );
}

// Two accounts store the same group. Only the second one's updates carry the
// person's name, and that fills the shared `users` row. What the first one
// stores before and after it names nobody.
async fn stored_texts_name_only_whom_the_update_names(db: Database) {
    use ta_telegram::tl::{Deserializable, Serializable};
    let cfg = config(&[("INCLUDE_CHAT_IDS", "-11")]);
    let scope = || cfg.for_account(1).unwrap();
    let mut plain = Listener::open(db.clone(), scope(), 100).await.unwrap();
    let mut named = Listener::open(db.clone(), scope(), 200).await.unwrap();
    let person = || {
        let mut bytes = Vec::new();
        bytes.extend((2i32 | 4).to_bytes());
        bytes.extend(0i32.to_bytes());
        bytes.extend(7i64.to_bytes());
        bytes.extend("Known".to_string().to_bytes());
        bytes.extend("Person".to_string().to_bytes());
        t::User::from_bytes(&bytes).unwrap()
    };
    let user = |id| e::Peer::User(t::PeerUser { user_id: id });
    let updates = |first: i32| {
        let service = |id, action| {
            t::UpdateNewMessage {
                message: t::MessageService {
                    out: false,
                    mentioned: false,
                    media_unread: false,
                    reactions_are_possible: false,
                    silent: false,
                    post: false,
                    legacy: false,
                    id,
                    from_id: Some(user(9)),
                    peer_id: e::Peer::Chat(t::PeerChat { chat_id: 11 }),
                    saved_peer_id: None,
                    reply_to: None,
                    date: 40,
                    action,
                    reactions: None,
                    ttl_period: None,
                }
                .into(),
                pts: 1,
                pts_count: 1,
            }
            .into()
        };
        let mut sent = msg(-11, first, "hello");
        sent.from_id = Some(user(7));
        let mut forward = msg(-11, first + 1, "passed on");
        forward.from_id = Some(user(9));
        let mut header = t::MessageFwdHeader::from_bytes(&[0; 8]).unwrap();
        header.from_id = Some(user(7));
        forward.fwd_from = Some(header.into());
        let mut edited = forward.clone();
        edited.message = "passed on again".into();
        vec![
            new(sent),
            new(forward),
            edit(edited, 50),
            service(
                first + 2,
                t::MessageActionChatAddUser { users: vec![7] }.into(),
            ),
            service(
                first + 3,
                t::MessageActionChatDeleteUser { user_id: 7 }.into(),
            ),
        ]
    };
    plain.apply(&mut Offline, &batch(updates(1))).await.unwrap();
    let mut known = batch(updates(1));
    known.1.push(person().into());
    named.apply(&mut Offline, &known).await.unwrap();
    plain
        .apply(&mut Offline, &batch(updates(11)))
        .await
        .unwrap();

    type Row = (i64, Option<String>, Option<String>, Option<String>);
    const ROWS: &str = "SELECT id,sender_name,text,raw_data FROM messages
        WHERE account_id=$1 ORDER BY id";
    let rows = async |account: i32| -> Vec<Row> {
        match &db {
            Database::Sqlite(p) => sqlx::query_as(ROWS).bind(account).fetch_all(p).await,
            Database::Postgres(p) => sqlx::query_as(ROWS).bind(account).fetch_all(p).await,
        }
        .unwrap()
    };
    const SHARED: &str = "SELECT first_name FROM users WHERE id=7";
    let shared: String = match &db {
        Database::Sqlite(p) => sqlx::query_scalar(SHARED).fetch_one(p).await,
        Database::Postgres(p) => sqlx::query_scalar(SHARED).fetch_one(p).await,
    }
    .unwrap();
    assert_eq!(shared, "Known");
    let texts = |rows: &[Row]| {
        rows.iter()
            .map(|row| (row.0, row.1.clone(), row.2.clone().unwrap_or_default()))
            .collect::<Vec<_>>()
    };
    let stored = rows(named.account_id()).await;
    let name = Some("Known Person".to_owned());
    assert_eq!(
        texts(&stored),
        [
            (1, name, "hello".into()),
            (2, None, "passed on again".into()),
            (3, None, "Known Person was added to the group".into()),
            (4, None, "Known Person was removed from the group".into()),
        ]
    );
    let stored = rows(plain.account_id()).await;
    let expected = [1, 11].map(|first| {
        [
            (first, None, "hello".into()),
            (first + 1, None, "passed on again".into()),
            (first + 2, None, "Someone was added to the group".into()),
            (first + 3, None, "Someone was removed from the group".into()),
        ]
    });
    assert_eq!(texts(&stored), expected.concat());
    for (id, _, _, raw) in stored {
        let raw = raw.unwrap_or_default();
        assert!(
            !raw.contains("Known") && !raw.contains("forward_from_name"),
            "{id} {raw}"
        );
    }
}

#[tokio::test]
async fn sqlite_stored_texts_name_only_whom_the_update_names() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    stored_texts_name_only_whom_the_update_names(db).await;
}
