// SPDX-License-Identifier: GPL-3.0-or-later
use grammers_session::updates::State;
use serde_json::Value;
use sqlx::SqlitePool;
use std::{collections::VecDeque, future::pending};
use ta_backup::{Client, Document, Folder, Message, Result, User};
use ta_config::Config;
use ta_db::Database;
use ta_listener::{Listener, Source};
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
}
impl Source for Feed {
    async fn batch(&mut self) -> ta_telegram::Result<&UpdateAndPeers> {
        self.queue.front().ok_or(ta_telegram::Error::Stopped)
    }
    async fn ack(&mut self) -> ta_telegram::Result<()> {
        if self.fail_ack {
            return Err(ta_telegram::Error::Store);
        }
        self.acks += 1;
        self.queue.pop_front();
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
    let mut m = msg(7, 2, "file");
    let d = t::Document {
        id,
        access_hash: 0,
        file_reference: vec![],
        date: 40,
        mime_type: "application/octet-stream".into(),
        size: 3,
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

#[tokio::test]
async fn service_and_pin_use_the_real_group_and_message_id() {
    let cfg = config(&[("INCLUDE_CHAT_IDS", "-11")]);
    let (mut l, p) = setup(&cfg).await;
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
    let mut rx = l.subscribe();
    l.apply(&mut Offline, &batch(vec![service, pins]))
        .await
        .unwrap();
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
        assert_ne!(meta(&p, "listener_active_since_account_2").await, "");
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
    // A first name alone takes the plain private path.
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
    // A first name alone takes the plain private path.
    let mut b = batch(vec![new(msg(7, 5, "text"))]);
    b.1.push(user(2, &["Example"]).into());
    l.apply(&mut Offline, &b).await.unwrap();
    let plain = "SELECT count(*) FROM chats WHERE id=7 AND first_name='Example' \
        AND last_name IS NULL AND username IS NULL";
    assert_eq!(scalar(&p, plain).await, 1);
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
#[path = "offline/reactions.rs"]
mod reactions;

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
    let _clock = ta_backup::fix_clock(at);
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
