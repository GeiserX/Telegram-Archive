// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::{path::Path, sync::Mutex};
use ta_config::{ChatKind, Config};
use ta_telegram::{
    Download, Error as RpcError, FileOutcome, Page, PeerId, Result as Rpc, TopicCursor,
    tl::{Deserializable, Serializable, types as t},
};
use transport::{HistoryPage, RefreshPolicy, Topics};

mod failure;
mod forwards;
mod log_lines;
mod migration;
mod receipt;
#[cfg(unix)]
mod refused;
mod staging;

const CHAT: i64 = -1_000_000_000_007;
const OWNER: i64 = 71;

#[test]
fn a_batch_size_of_zero_or_less_is_one_message() {
    let sizes = [-3, 0, 1, 100].map(|setting| batch_size(setting).unwrap().get());
    assert_eq!(sizes, [1, 1, 1, 100]);
}

fn peer() -> PeerRef {
    PeerId::channel(7).unwrap().to_ambient_ref()
}

fn raw(id: i32) -> t::Message {
    // Minimal TL message with both flag words clear.
    let mut bytes = vec![0; 8];
    bytes.extend(id.to_bytes());
    bytes.extend(e::Peer::from(peer().id).to_bytes());
    bytes.extend(51_i32.to_bytes());
    bytes.extend(format!("item {id}").to_bytes());
    let mut m = t::Message::from_bytes(&bytes).unwrap();
    m.from_id = Some(PeerId::user(8).unwrap().into());
    m
}

fn media(id: i64) -> e::MessageMedia {
    t::MessageMediaDocument {
        nopremium: false,
        spoiler: false,
        video: false,
        round: false,
        voice: false,
        document: Some(
            t::Document {
                id,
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
                        file_name: "test.pdf".into(),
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
    .into()
}

fn message(id: i32) -> e::Message {
    let mut m = raw(id);
    if id == 4 {
        m.media = Some(media(12));
        let mut reply = t::MessageReplyHeader::from_bytes(&[0; 4]).unwrap();
        reply.forum_topic = true;
        reply.reply_to_msg_id = Some(3);
        reply.reply_to_top_id = Some(2);
        m.reply_to = Some(reply.into());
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
                        count: 2,
                    }
                    .into(),
                ],
            }
            .into(),
        );
    }
    m.into()
}

fn topic(id: i32) -> e::ForumTopic {
    t::ForumTopic {
        my: false,
        closed: true,
        pinned: false,
        short: false,
        hidden: false,
        title_missing: false,
        id,
        date: 33,
        peer: peer().id.into(),
        title: format!("Topic {id}"),
        icon_color: 77,
        icon_emoji_id: Some(55),
        top_message: 4,
        read_inbox_max_id: 0,
        read_outbox_max_id: 0,
        unread_count: 0,
        unread_mentions_count: 0,
        unread_reactions_count: 0,
        unread_poll_votes_count: 0,
        from_id: PeerId::user(8).unwrap().into(),
        notify_settings: t::PeerNotifySettings::from_bytes(&[0; 4]).unwrap().into(),
        draft: None,
    }
    .into()
}

type Failure = fn() -> RpcError;

#[derive(Default)]
struct Fake {
    starts: Mutex<Vec<i32>>,
    lookups: Mutex<Vec<(PeerId, Option<PeerRef>)>>,
    migration_row: Option<e::Message>,
    pins_seen: Mutex<bool>,
    /// This step (topics, topics after the history, lookup, icons, pins, rich
    /// or description) fails with this error.
    rejected: Option<(&'static str, Failure)>,
    /// The pinned-message request is refused as for a private channel.
    pins_denied: bool,
    script: Option<Vec<e::Message>>,
    /// The people a scripted page names, instead of its fixed author.
    people: Option<Vec<e::User>>,
    /// What the account's own session knows people as.
    session: Names,
    /// As from Telegram: only an empty page ends the script.
    empty_end: bool,
    whole: Vec<e::Message>,
    check_options: bool,
    /// One message for the target and for an earlier chat.
    sweep_target: Option<PeerId>,
    /// That earlier chat always fails with this error.
    refused: Option<Failure>,
    /// The people that page carries.
    users: Vec<e::User>,
    /// This SQL runs when the supergroup is read. An empty one closes the archive.
    breaks: Option<(Database, &'static str)>,
    flood: bool,
    refresh: Option<i64>,
    /// The refreshed file is the video of a preview with this cover photo.
    cover: Option<i64>,
    /// This many first saves fail with an expired reference.
    expired: usize,
    /// The refresh never answers.
    stall: bool,
    /// Errors the next refreshes return, in order.
    refresh_errors: Mutex<Vec<RpcError>>,
    refreshes: Mutex<usize>,
    /// This many first saves stop short of the declared size.
    short: usize,
    /// This many first saves never finish.
    slow: usize,
    /// Every save reports the declared size but leaves one byte less on
    /// disk.
    truncated: bool,
    /// The first save publishes these bytes and then never finishes, as a
    /// timeout during its directory sync. Later saves find the file there.
    late: Option<&'static [u8]>,
    /// The refresh fails with this error.
    refresh_error: Option<fn() -> RpcError>,
    /// The refresh answers with an empty message.
    refresh_empty: bool,
    /// The first save fails with this error.
    save_error: Option<fn() -> RpcError>,
    /// This many first saves fail with this media location error.
    location: Option<(&'static str, usize)>,
    policy: Option<RefreshPolicy>,
    /// The followed lookup of this peer fails: with `refresh_error` when it is
    /// set, with a flood when `flood` is set, otherwise with a lost connection.
    down: Option<PeerId>,
    saves: Mutex<usize>,
    probe: Option<staging::Probe>,
    gate: Option<std::sync::Arc<receipt::Gate>>,
    /// These requests fail with these errors.
    refuses: Vec<(&'static str, Failure)>,
}

impl Fake {
    fn refusal(&self, request: &str) -> Rpc<()> {
        match self.refuses.iter().find(|(name, _)| *name == request) {
            Some((_, error)) => Err(error()),
            None => Ok(()),
        }
    }
}

impl Fake {
    fn step(&self, name: &str) -> Rpc<()> {
        match self.rejected {
            Some((step, error)) if step == name => Err(error()),
            _ => Ok(()),
        }
    }
}

impl Source for Fake {
    async fn followed_dialog(&self, id: PeerId, hint: Option<PeerRef>) -> Rpc<Option<Dialog>> {
        self.lookups.lock().unwrap().push((id, hint));
        if self.down == Some(id) {
            if let Some(error) = self.refresh_error {
                return Err(error());
            }
            return Err(if self.flood {
                RpcError::Flood {
                    seconds: 4000,
                    premium: true,
                }
            } else {
                RpcError::Disconnected
            });
        }
        if id != peer().id {
            return Err(RpcError::Rpc {
                code: 400,
                name: "CHANNEL_PRIVATE".into(),
                value: None,
            });
        }
        let mut d = forum_dialog();
        d.archived = true;
        Ok(Some(d))
    }

    async fn page(&self, p: PeerRef, after: i32) -> Rpc<HistoryPage> {
        self.refusal("page")?;
        if let Some(target) = self.sweep_target {
            if p.id == PeerId::chat(8).unwrap()
                && let Some(error) = self.refused
            {
                return Err(error());
            }
            let mut row = raw(1);
            row.peer_id = p.id.into();
            return Ok(HistoryPage {
                received: chrono::DateTime::from_timestamp(1735689600, 0)
                    .unwrap()
                    .naive_utc(),
                messages: (p.id == target && after == 0)
                    .then(|| row.into())
                    .into_iter()
                    .collect(),
                names: Names::new(),
                profiles: mapping::profiles(&self.users),
                next: None,
            });
        }
        if let e::Peer::Chat(_) = e::Peer::from(p.id) {
            return Ok(HistoryPage {
                received: chrono::DateTime::from_timestamp(1735689600, 0)
                    .unwrap()
                    .naive_utc(),
                messages: self
                    .migration_row
                    .iter()
                    .filter(|m| m.id() > after)
                    .cloned()
                    .collect(),
                names: Names::new(),
                profiles: Default::default(),
                next: None,
            });
        }
        assert_eq!(p, peer());
        self.starts.lock().unwrap().push(after);
        match &self.breaks {
            Some((db, "")) => db.close().await,
            Some((Database::Sqlite(pool), sql)) => {
                sqlx::raw_sql(*sql).execute(pool).await.unwrap();
            }
            _ => {}
        }
        if let (Some(rows), Some(people)) = (&self.script, &self.people) {
            return Ok(HistoryPage {
                received: chrono::DateTime::from_timestamp(1735689600, 0)
                    .unwrap()
                    .naive_utc(),
                messages: rows.iter().filter(|m| m.id() > after).cloned().collect(),
                names: mapping::names(people, &[]),
                profiles: mapping::profiles(people),
                next: None,
            });
        }
        if let Some(rows) = &self.script {
            return Ok(HistoryPage {
                received: chrono::DateTime::from_timestamp(1735689600, 0)
                    .unwrap()
                    .naive_utc(),
                messages: rows.iter().filter(|m| m.id() > after).cloned().collect(),
                names: [(8, "Test Author".into()), (CHAT, "Forum".into())].into(),
                profiles: [(
                    8,
                    ta_backup::SenderProfile {
                        first: Some("Test".into()),
                        last: Some("Author".into()),
                        username: Some("synthetic".into()),
                        ..Default::default()
                    },
                )]
                .into(),
                next: rows
                    .last()
                    .map(|m| m.id())
                    .filter(|&id| self.empty_end && id > after),
            });
        }
        let (messages, next) = match after {
            0 => (vec![], Some(1)),
            1 => (vec![message(4), message(6)], Some(6)),
            6 if self.flood => {
                return Err(RpcError::Flood {
                    seconds: 4000,
                    premium: true,
                });
            }
            6 => (vec![message(9)], Some(9)),
            9 => (vec![], None),
            _ => panic!("unexpected cursor"),
        };
        Ok(HistoryPage {
            received: chrono::DateTime::from_timestamp(1735689600, 0)
                .unwrap()
                .naive_utc(),
            messages,
            next,
            names: [(8, "Author".into())].into(),
            profiles: Default::default(),
        })
    }

    async fn lookup_message(&self, _: PeerRef, _: i32) -> Rpc<Option<e::Message>> {
        self.step("lookup")?;
        Ok(None)
    }
    async fn session_names(&self, ids: &[i64]) -> Names {
        let known = |id| Some((id, self.session.get(&id)?.clone()));
        ids.iter().filter_map(|&id| known(id)).collect()
    }

    async fn topics(&self, _: TopicCursor) -> Rpc<Topics> {
        self.refusal("topics")?;
        self.step("topics")?;
        if *self.pins_seen.lock().unwrap() {
            self.step("topics after the history")?;
        }
        // The single topics are asked for only when the list fails.
        self.step("lookup").map_err(|_| RpcError::Disconnected)?;
        let mut current = topic(2);
        if let e::ForumTopic::Topic(t) = &mut current {
            t.pinned = *self.pins_seen.lock().unwrap();
        }
        Ok(Page {
            raw: vec![current, topic(3), t::ForumTopicDeleted { id: 5 }.into()],
            next: None,
        })
    }
    async fn pins(&self, _: PeerRef) -> Rpc<Vec<i64>> {
        *self.pins_seen.lock().unwrap() = true;
        self.step("pins")?;
        if self.pins_denied {
            return Err(RpcError::Rpc {
                code: 400,
                name: "CHANNEL_PRIVATE".into(),
                value: None,
            });
        }
        Ok(vec![4])
    }
    async fn rich(&self, _: PeerRef, _: i32) -> Rpc<Vec<e::Message>> {
        self.refusal("rich")?;
        self.step("rich")?;
        Ok(self.whole.clone())
    }
    async fn description(&self, _: PeerRef) -> Rpc<(Option<String>, Option<i32>)> {
        self.refusal("description")?;
        self.step("description")?;
        Ok((Some("Example forum".into()), Some(13)))
    }
    async fn icons(&self, ids: &[i64]) -> Rpc<Vec<e::Document>> {
        self.step("icons")?;
        assert!(ids.contains(&55));
        self.refusal("icons")?;
        let e::MessageMedia::Document(d) = media(55) else {
            unreachable!()
        };
        let Some(e::Document::Document(mut d)) = d.document else {
            unreachable!()
        };
        d.attributes.push(
            t::DocumentAttributeCustomEmoji {
                free: false,
                text_color: false,
                alt: "🌱".into(),
                stickerset: e::InputStickerSet::Empty,
            }
            .into(),
        );
        Ok(vec![d.into()])
    }
    async fn save(
        &self,
        file: &Download,
        path: &Path,
        options: &ta_telegram::DownloadOptions<'_>,
        _short_wait: i64,
    ) -> Rpc<FileOutcome> {
        if self.check_options {
            let p = options.parallel.unwrap();
            assert_eq!(
                (p.requests, p.min_bytes, p.part_bytes),
                (3, 2 << 20, 128 << 10)
            );
            assert_eq!(options.cdn.unwrap().api_id, 42);
        }
        let attempt = {
            let mut saves = self.saves.lock().unwrap();
            *saves += 1;
            *saves
        };
        if let Some(gate) = &self.gate {
            gate.hold().await;
        }
        if let Some(probe) = &self.probe {
            return probe
                .save(path, file.expected_bytes.unwrap(), attempt)
                .await;
        }
        assert_eq!(file.expected_bytes, Some(3));
        if let Some(error) = self.save_error
            && attempt == 1
        {
            return Err(error());
        }
        if let Some(bytes) = self.late {
            if attempt > 1 {
                return Ok(FileOutcome::Exists);
            }
            tokio::fs::write(path, bytes).await?;
            std::future::pending::<()>().await;
        }
        if attempt <= self.slow {
            std::future::pending::<()>().await;
        }
        if let Some((name, failures)) = self.location
            && attempt <= failures
        {
            return Err(RpcError::Rpc {
                code: 400,
                name: name.into(),
                value: None,
            });
        }
        if (self.refresh.is_some() && attempt == 1) || attempt <= self.expired {
            return Err(RpcError::RefreshFile);
        }
        if attempt <= self.short {
            return Err(RpcError::Short);
        }
        if self.truncated {
            tokio::fs::write(path, b"ab").await?;
            return Ok(FileOutcome::Saved { bytes: 3 });
        }
        tokio::fs::write(path, b"abc").await?;
        Ok(FileOutcome::Saved { bytes: 3 })
    }
    async fn refresh(&self, _: PeerRef, id: i32) -> Rpc<e::Message> {
        *self.refreshes.lock().unwrap() += 1;
        if let Some(error) = self.refresh_error {
            return Err(error());
        }
        if self.stall {
            std::future::pending::<()>().await;
        }
        if let Some(error) = self.refresh_errors.lock().unwrap().pop() {
            return Err(error);
        }
        if self.refresh_empty {
            return Ok(t::MessageEmpty { id, peer_id: None }.into());
        }
        if self.cover.is_some() {
            return Ok(preview(
                id,
                self.cover,
                self.refresh,
                "https://example.invalid/clip",
            ));
        }
        let mut m = raw(id);
        m.media = Some(media(self.refresh.unwrap()));
        Ok(m.into())
    }
    fn refresh_policy(&self) -> &RefreshPolicy {
        // The documented defaults, whatever the developer's environment says.
        static DEFAULT: std::sync::OnceLock<RefreshPolicy> = std::sync::OnceLock::new();
        match &self.policy {
            Some(policy) => policy,
            None => DEFAULT.get_or_init(|| RefreshPolicy::from_lookup(|_| None)),
        }
    }
}

fn forum_dialog() -> Dialog {
    Dialog {
        peer: peer(),
        migrated_to: None,
        kind: ChatKind {
            is_group: true,
            ..Default::default()
        },
        name: "Forum".into(),
        last: None,
        phone: None,
        deleted: false,
        partial: false,
        username: None,
        participants: Some(9),
        avatar: None,
        forum: true,
        archived: false,
        date: 1,
    }
}

fn client<'a>(
    source: Fake,
    db: &Database,
    account: i32,
    config: &'a Config,
) -> TelegramClient<'a, Fake> {
    let mut catalog = Catalog::default();
    catalog.insert(CHAT, forum_dialog());
    TelegramClient::new(
        source,
        Store {
            db: db.clone(),
            account,
        },
        config.for_account(1).unwrap(),
        OWNER,
        catalog,
        NonZeroUsize::new(2).unwrap(),
    )
}

pub(super) async fn run_filter_sweep(
    archive: &Archive,
    store: Store,
    scope: AccountScopedConfig<'_>,
    catalog: Catalog,
    target: i64,
    refused: Option<fn() -> RpcError>,
) -> std::result::Result<Report, CaptureError> {
    let source = Fake {
        sweep_target: PeerId::from_bot_api_dialog_id(target),
        refused,
        ..Default::default()
    };
    let mut client = TelegramClient::new(
        source,
        store,
        scope,
        OWNER,
        catalog,
        NonZeroUsize::new(2).unwrap(),
    );
    client.run(archive).await
}

/// The size of everything in BACKUP_PATH, as 9.x counts it.
#[tokio::test]
async fn a_backup_counts_the_whole_backup_path() {
    let temp = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    std::fs::create_dir(temp.path().join("media")).unwrap();
    for name in ["telegram_backup.db", "media/a.bin"] {
        std::fs::write(temp.path().join(name), vec![0; 1024 * 1024]).unwrap();
    }
    let config = Config::from_map([("BACKUP_PATH", temp.path().to_str().unwrap())]).unwrap();
    let scope = config.for_account(1).unwrap();
    let archive = open(db.clone(), &scope, OWNER).await.unwrap();
    let mut dialog = forum_dialog();
    dialog.forum = false;
    dialog.peer.id = PeerId::from_bot_api_dialog_id(-7).unwrap();
    let mut catalog = Catalog::default();
    catalog.insert(-7, dialog);
    let store = Store {
        db: db.clone(),
        account: archive.account_id(),
    };
    let mut report = run_filter_sweep(&archive, store, scope, catalog, -7, None)
        .await
        .unwrap();
    let now = || Utc::now().naive_utc();
    let running = report.running.as_ref().unwrap();
    running.statistics(now).await.unwrap();
    report.end().await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let stats: String = sqlx::query_scalar("SELECT value FROM metadata WHERE key='cached_stats'")
        .fetch_one(pool)
        .await
        .unwrap();
    let stats: serde_json::Value = serde_json::from_str(&stats).unwrap();
    assert_eq!(stats["total_size_mb"], 2.0);
}

// 9.x tries the next chat after any FloodWait in a chat's history. A chat that
// gets a long wait on every run must not keep the chats after it out.
#[tokio::test]
async fn a_long_wait_on_every_run_costs_only_its_chat() {
    let temp = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), temp.path().join("media"), OWNER, 1, "A")
        .await
        .unwrap();
    let config = Config::from_map([("PRIORITY_CHAT_IDS", "-8")]).unwrap();
    for new in [1, 0] {
        let mut catalog = Catalog::default();
        for id in [-8, -7] {
            let mut dialog = forum_dialog();
            dialog.peer = PeerRef {
                id: PeerId::from_bot_api_dialog_id(id).unwrap(),
                ..dialog.peer
            };
            dialog.forum = false;
            catalog.insert(id, dialog);
        }
        let store = Store {
            db: db.clone(),
            account: archive.account_id(),
        };
        let scope = config.for_account(1).unwrap();
        let report = run_filter_sweep(
            &archive,
            store,
            scope,
            catalog,
            -7,
            Some(|| RpcError::Flood {
                seconds: 4000,
                premium: true,
            }),
        )
        .await
        .unwrap();
        assert_eq!(
            (report.completed, report.unfinished, report.messages),
            (vec![-7], vec![-8], new)
        );
    }
}

#[tokio::test]
async fn checkpoint_survives_flood_resumes_and_keeps_accounts_separate() {
    let temp = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let archive = Archive::open(db.clone(), temp.path().join("media"), OWNER, 1, "A")
        .await
        .unwrap();
    let other = Archive::open(db.clone(), temp.path().join("other"), OWNER + 1, 2, "B")
        .await
        .unwrap();
    let config = Config::from_map([("SKIP_TOPIC_IDS", format!("{CHAT}:3"))]).unwrap();
    let mut first = client(
        Fake {
            flood: true,
            refresh: Some(12),
            ..Default::default()
        },
        &db,
        archive.account_id(),
        &config,
    );
    failure::unfinished(first.run(&archive).await);
    assert_eq!(*first.source.starts.lock().unwrap(), [0, 1, 6]);
    assert_eq!(failure::record(&db, 1).await, None);
    let before: i32 = sqlx::query_scalar("SELECT is_pinned FROM forum_topics WHERE id=2")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(before, 0);
    assert_eq!(*first.source.saves.lock().unwrap(), 2);
    ta_backup::resets().await;
    let flag: String =
        sqlx::query_scalar("SELECT value FROM metadata WHERE key='backup_in_progress'")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(flag, "0");
    let mut second = client(Fake::default(), &db, archive.account_id(), &config);
    let report = second.run(&archive).await.unwrap();
    assert_eq!(
        report.completed,
        sqlx::query_scalar::<_, i64>("SELECT id FROM chats")
            .fetch_all(pool)
            .await
            .unwrap()
    );
    assert_eq!(*second.source.starts.lock().unwrap(), [6, 9]);
    assert_eq!(
        (report.messages, report.downloads, report.topics),
        (1, 0, 1)
    );
    let chat: (String, String, i32) = sqlx::query_as("SELECT type,title,is_forum FROM chats")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(chat, ("group".into(), "Forum".into(), 1));
    let message: (i64, i64, i32) =
        sqlx::query_as("SELECT reply_to_msg_id,reply_to_top_id,is_pinned FROM messages WHERE id=4")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(message, (3, 2, 1));
    let topics: Vec<i64> = sqlx::query_scalar("SELECT id FROM forum_topics")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(topics, [2]);
    let after: i32 = sqlx::query_scalar("SELECT is_pinned FROM forum_topics WHERE id=2")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(after, 1);
    assert!(temp.path().join("media/avatars/chats").is_dir());
    assert!(!temp.path().join("media/avatars/users").exists());
    let media: String = sqlx::query_scalar("SELECT file_path FROM media")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(std::fs::read(media).unwrap(), b"abc");
    let reactions: (String, i32) = sqlx::query_as("SELECT emoji,count FROM reactions")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(reactions, ("paid".into(), 2));
    let config = Config::from_map([("SKIP_TOPIC_IDS", format!("{CHAT}:2"))]).unwrap();
    let mut third = client(Fake::default(), &db, other.account_id(), &config);
    assert_eq!(third.run(&other).await.unwrap().messages, 2);
    assert_eq!(*third.source.starts.lock().unwrap(), [0, 1, 6, 9]);
    let rows: Vec<(i32, i64)> = sqlx::query_as("SELECT account_id,id FROM messages WHERE id=4")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(rows, [(archive.account_id(), 4)]);
}

#[tokio::test]
async fn changed_reference_and_filtered_files_are_not_published() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    let source = Fake {
        refresh: Some(13),
        ..Default::default()
    };
    assert!(matches!(
        transport::transfer(&source, peer(), 4, &file, &path, &config.media, None).await,
        Err(RpcError::RefreshFile)
    ));
    // One save, then a refresh that names another file: no second save.
    assert_eq!(*source.saves.lock().unwrap(), 1);
    assert!(!path.exists());
    for (key, value) in [
        ("DOWNLOAD_MEDIA", "false"),
        ("DOWNLOAD_MEDIA_TYPES", "photo"),
        ("DOWNLOAD_DOCUMENT_MIME_TYPES", "text/plain"),
    ] {
        let config = Config::from_map([(key, value)]).unwrap();
        assert!(mapping::attachment(Some(&media(12)), &config.media).is_none());
    }
}

// The video of a preview has the id of its cover photo. A refresh must still
// find the same video, not only the same cover.
#[tokio::test]
async fn a_refreshed_preview_must_hold_the_same_video() {
    let config = Config::from_map([] as [(&str, &str); 0]).unwrap();
    let e::Message::Message(m) = preview(4, Some(30), Some(40), "https://example.invalid/clip")
    else {
        unreachable!()
    };
    let (_, file) = mapping::attachment(m.media.as_ref(), &config.media).unwrap();
    for (video, saves) in [(40, 2), (41, 1)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let source = Fake {
            refresh: Some(video),
            cover: Some(30),
            ..Default::default()
        };
        let done = transport::transfer(&source, peer(), 4, &file, &path, &config.media, None).await;
        assert_eq!(done.is_ok(), saves == 2, "{video}: {done:?}");
        assert_eq!(*source.saves.lock().unwrap(), saves, "{video}");
        assert_eq!(path.exists(), saves == 2, "{video}");
    }
}

fn policy(key: &'static str, value: Option<&'static str>) -> RefreshPolicy {
    RefreshPolicy::from_lookup(|name| (name == key).then_some(value).flatten().map(Into::into))
}

// /dev/full fails every write with ENOSPC. Rust's stderr ignores only EBADF,
// so this is the failing stderr that made eprintln! panic.
#[cfg(target_os = "linux")]
#[test]
fn an_invalid_refresh_setting_warns_without_panicking_on_a_failing_stderr() {
    const CHILD: &str = "TA_TEST_REFRESH_WARNING";
    if std::env::var_os(CHILD).is_none() {
        let full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "tests::an_invalid_refresh_setting_warns_without_panicking_on_a_failing_stderr",
                "--exact",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .stderr(full)
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "{output:?}"
        );
        return;
    }
    assert_eq!(
        policy("MEDIA_REFRESH_MAX_ATTEMPTS", Some("many")).max_attempts,
        3
    );
}

#[tokio::test]
async fn the_attempt_count_comes_from_media_refresh_max_attempts() {
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    let defaults = RefreshPolicy::from_lookup(|_| None);
    assert_eq!(
        (defaults.max_attempts, defaults.timeout),
        (3, Duration::from_secs(120))
    );
    // The count includes the first download. A bad value warns and keeps
    // the default; a negative one means no attempt (telegram_backup.py:131-139, :5010).
    for (value, saves) in [
        (None, 3),
        (Some("5"), 5),
        (Some(" 1 "), 1),
        (Some("-2"), 0),
        (Some("many"), 3),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let source = Fake {
            refresh: Some(12),
            expired: usize::MAX,
            policy: Some(policy("MEDIA_REFRESH_MAX_ATTEMPTS", value)),
            ..Default::default()
        };
        assert!(matches!(
            transport::transfer(&source, peer(), 4, &file, &path, &config.media, None).await,
            Err(RpcError::RefreshFile)
        ));
        assert_eq!(*source.saves.lock().unwrap(), saves, "{value:?}");
        assert!(!path.exists());
    }
}

// 9.x tries a file in one loop of MEDIA_REFRESH_MAX_ATTEMPTS. Each attempt
// removes the old temporary file, checks the new one with
// check_complete_download, and retries a short file within the same budget,
// raising it on the last attempt (telegram_backup.py:4964-4985). This sweep
// runs the production client, whose writer adds no attempts of its own, so a
// file short on disk is asked for exactly N times in total, never N times 3.
#[tokio::test]
async fn a_file_short_on_disk_uses_the_media_refresh_attempts() {
    for (value, saves) in [(Some("2"), 2), (Some("5"), 5), (None, 3)] {
        let temp = tempfile::tempdir().unwrap();
        let config = Config::from_map([("BACKUP_PATH", temp.path().to_str().unwrap())]).unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let archive = Archive::open(db.clone(), config.media_path.clone(), OWNER, 1, "A")
            .await
            .unwrap();
        let mut row = raw(4);
        row.media = Some(media(12));
        let source = Fake {
            truncated: true,
            policy: Some(policy("MEDIA_REFRESH_MAX_ATTEMPTS", value)),
            ..scripted(vec![row.into()])
        };
        let mut c = client(source, &db, archive.account_id(), &config);
        c.run(&archive).await.unwrap();
        assert_eq!(*c.source.saves.lock().unwrap(), saves, "{value:?}");
        let downloaded: i32 = sqlx::query_scalar("SELECT downloaded FROM media")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(downloaded, 0, "{value:?}");
    }
}

// A file short on disk is never kept, and the next attempt starts clean.
#[tokio::test]
async fn a_file_short_on_disk_on_every_attempt_is_not_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    let source = Fake {
        truncated: true,
        policy: Some(policy("MEDIA_REFRESH_MAX_ATTEMPTS", Some("2"))),
        ..Default::default()
    };
    assert!(matches!(
        transport::transfer(&source, peer(), 4, &file, &path, &config.media, None).await,
        Err(RpcError::Short)
    ));
    assert_eq!(*source.saves.lock().unwrap(), 2);
    assert!(!path.exists());
}

// When the refresh finds no message, 9.x keeps the message it has and tries
// the file again within MEDIA_REFRESH_MAX_ATTEMPTS: `_refresh_message_for_media`
// returns None (telegram_backup.py:4916-4917), and the loop logs "retrying
// anyway" (:5004-5018).
#[tokio::test]
async fn a_refresh_that_finds_no_message_tries_the_file_again() {
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    for empty in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let source = Fake {
            expired: 1,
            refresh_empty: empty,
            // No message found: the lookup has nothing present.
            refresh_errors: Mutex::new(if empty {
                vec![]
            } else {
                vec![RpcError::RefreshFile]
            }),
            ..Default::default()
        };
        assert!(
            matches!(
                transport::transfer(&source, peer(), 4, &file, &path, &config.media, None).await,
                Ok(())
            ),
            "{empty}"
        );
        assert_eq!(
            (
                *source.saves.lock().unwrap(),
                *source.refreshes.lock().unwrap()
            ),
            (2, 1),
            "{empty}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"abc");
    }
}

// 9.x refreshes the message after LOCATION_NOT_AVAILABLE or
// LOCATION_INVALID, waits, and tries the file again (media_errors.py:27-41,
// telegram_backup.py:5039-5065). Here the refresh finds no message, so the
// current reference is tried again, as 9.x does.
#[tokio::test]
async fn a_media_location_error_refreshes_waits_and_tries_again() {
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    for name in ["LOCATION_NOT_AVAILABLE", "LOCATION_INVALID"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let source = Fake {
            location: Some((name, 1)),
            refresh_empty: true,
            policy: Some(policy("BACKOFF_MIN_SECONDS", Some("0"))),
            ..Default::default()
        };
        let started = std::time::Instant::now();
        let result =
            transport::transfer(&source, peer(), 4, &file, &path, &config.media, None).await;
        assert!(matches!(result, Ok(())), "{name}: {result:?}");
        // The jitter alone waits at least half a second.
        assert!(started.elapsed() >= Duration::from_millis(500), "{name}");
        let seen = (
            *source.saves.lock().unwrap(),
            *source.refreshes.lock().unwrap(),
        );
        assert_eq!(seen, (2, 1), "{name}");
        assert_eq!(std::fs::read(&path).unwrap(), b"abc", "{name}");
    }
}

// A FloodWait from the refresh after a location error ends the transfer
// with that FloodWait. It does not wait for the location and try the file
// again, which could report the download as done after the account hit a
// FloodWait.
#[tokio::test]
async fn a_flood_wait_in_a_location_refresh_ends_the_transfer() {
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    for name in ["LOCATION_NOT_AVAILABLE", "LOCATION_INVALID"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let source = Fake {
            location: Some((name, 1)),
            refresh_errors: Mutex::new(vec![RpcError::Flood {
                seconds: 120,
                premium: false,
            }]),
            policy: Some(policy("BACKOFF_MIN_SECONDS", Some("0"))),
            ..Default::default()
        };
        let result =
            transport::transfer(&source, peer(), 4, &file, &path, &config.media, None).await;
        assert!(
            matches!(result, Err(RpcError::Flood { seconds: 120, .. })),
            "{name}: {result:?}"
        );
        let seen = (
            *source.saves.lock().unwrap(),
            *source.refreshes.lock().unwrap(),
        );
        assert_eq!(seen, (1, 1), "{name}");
        assert!(!path.exists(), "{name}");
    }
}

// A location error on every attempt uses MEDIA_REFRESH_MAX_ATTEMPTS and
// ends with that error, which leaves the row not downloaded, as 9.x
// raises it on the last attempt (telegram_backup.py:5043-5049).
#[tokio::test]
async fn a_media_location_error_on_every_attempt_stops_after_the_attempts() {
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let source = Fake {
        location: Some(("LOCATION_NOT_AVAILABLE", usize::MAX)),
        refresh_empty: true,
        policy: Some(policy("BACKOFF_MIN_SECONDS", Some("0"))),
        ..Default::default()
    };
    let result = transport::transfer(&source, peer(), 4, &file, &path, &config.media, None).await;
    assert!(
        matches!(&result, Err(e) if e.is_media_location()),
        "{result:?}"
    );
    let seen = (
        *source.saves.lock().unwrap(),
        *source.refreshes.lock().unwrap(),
    );
    assert_eq!(seen, (3, 2));
    assert!(!path.exists());
}

// The pause is 9.x's: BACKOFF_MIN_SECONDS doubled per attempt, capped at
// BACKOFF_MAX_SECONDS, plus 0.5 to 1.5 s (telegram_backup.py:197-204).
#[test]
fn a_media_location_wait_doubles_up_to_its_cap_plus_jitter() {
    let policy = RefreshPolicy::from_lookup(|key| match key {
        "BACKOFF_MIN_SECONDS" => Some(" 2 ".into()),
        "BACKOFF_MAX_SECONDS" => Some("5".into()),
        _ => None,
    });
    for (attempt, base) in [(0, 2.0), (1, 4.0), (2, 5.0), (60, 5.0)] {
        let wait = policy.location_wait(attempt).as_secs_f64();
        assert!(
            (base + 0.5..=base + 1.5).contains(&wait),
            "{attempt}: {wait}"
        );
    }
    let defaults = RefreshPolicy::from_lookup(|_| None);
    assert_eq!((defaults.backoff_min, defaults.backoff_max), (2.0, 300.0));
}

// A message that never comes back uses the attempts and no more.
#[tokio::test]
async fn a_refresh_that_never_finds_the_message_stops_after_the_attempts() {
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let source = Fake {
        expired: usize::MAX,
        refresh_empty: true,
        ..Default::default()
    };
    assert!(matches!(
        transport::transfer(&source, peer(), 4, &file, &path, &config.media, None).await,
        Err(RpcError::RefreshFile)
    ));
    assert_eq!(
        (
            *source.saves.lock().unwrap(),
            *source.refreshes.lock().unwrap()
        ),
        (3, 2)
    );
    assert!(!path.exists());
}

#[tokio::test(start_paused = true)]
async fn a_stalled_refresh_stops_at_its_deadline_and_the_file_is_tried_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    let source = Fake {
        expired: 1,
        stall: true,
        policy: Some(policy("MEDIA_REFRESH_TIMEOUT_SECONDS", Some("30"))),
        ..Default::default()
    };
    let start = tokio::time::Instant::now();
    // The outer bound only turns a hang into a failure.
    let done = tokio::time::timeout(
        Duration::from_secs(3600),
        transport::transfer(&source, peer(), 4, &file, &path, &config.media, None),
    )
    .await;
    assert!(matches!(done, Ok(Ok(()))));
    let waited = start.elapsed();
    assert!(waited >= Duration::from_secs(30) && waited < Duration::from_secs(31));
    assert_eq!(*source.saves.lock().unwrap(), 2);
    assert_eq!(std::fs::read(&path).unwrap(), b"abc");
}

#[tokio::test]
async fn a_failed_refresh_counts_and_tries_the_file_again_only_when_transient() {
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    let rpc = || RpcError::Rpc {
        code: 400,
        name: "MSG_ID_INVALID".into(),
        value: None,
    };
    // RPC, connection and I/O errors keep the old reference and use one
    // more attempt (telegram_backup.py:4913-4915, :5004-5018).
    let caught: [fn() -> RpcError; 3] = [
        rpc,
        || RpcError::Disconnected,
        || RpcError::File(std::io::ErrorKind::Other.into()),
    ];
    for error in caught {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let shown = error().to_string();
        let source = Fake {
            expired: 1,
            refresh_errors: Mutex::new(vec![error()]),
            ..Default::default()
        };
        let result =
            transport::transfer(&source, peer(), 4, &file, &path, &config.media, None).await;
        assert!(result.is_ok(), "{shown}: {result:?}");
        assert_eq!(*source.saves.lock().unwrap(), 2, "{shown}");
        assert_eq!(*source.refreshes.lock().unwrap(), 1, "{shown}");
        assert_eq!(std::fs::read(&path).unwrap(), b"abc");
    }
    // Any other refresh error ends the transfer. A protocol failure is not
    // in 9.x's list either: Telethon raises it as TypeNotFoundError,
    // InvalidBufferError or SecurityError, which the refresh lets through.
    // A refresh that finds no message (RefreshFile) is not here: it tries the
    // file again, see a_refresh_that_finds_no_message_tries_the_file_again.
    // A FloodWait ends the transfer too.
    let passed: [fn() -> RpcError; 7] = [
        || RpcError::Flood {
            seconds: 4000,
            premium: false,
        },
        || RpcError::Protocol,
        || RpcError::Unauthorized,
        || RpcError::CodeExpired,
        || RpcError::Stopped,
        || RpcError::Store,
        || RpcError::Reply("message"),
    ];
    for error in passed {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let shown = error().to_string();
        let source = Fake {
            expired: 1,
            refresh_errors: Mutex::new(vec![error()]),
            ..Default::default()
        };
        let result =
            transport::transfer(&source, peer(), 4, &file, &path, &config.media, None).await;
        assert_eq!(
            result.map_err(|e| e.to_string()),
            Err(shown.clone()),
            "{shown}"
        );
        assert_eq!(*source.saves.lock().unwrap(), 1, "{shown}");
        assert!(!path.exists());
    }
}

#[tokio::test(start_paused = true)]
async fn short_and_timed_out_downloads_use_the_same_attempts() {
    let config = Config::from_map([
        ("DOWNLOAD_MEDIA_TYPES", "document"),
        ("DOWNLOAD_TIMEOUT_SECONDS", "10"),
    ])
    .unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    let short = || Err(RpcError::Short.to_string());
    // (source, MEDIA_REFRESH_MAX_ATTEMPTS, result, saves, refreshes, seconds)
    let cases = [
        // A short download is tried again at once, with no refresh and no
        // wait (telegram_backup.py:5027-5038).
        (
            Fake {
                short: 2,
                ..Default::default()
            },
            "3",
            Ok(()),
            3,
            0,
            0,
        ),
        (
            Fake {
                short: usize::MAX,
                ..Default::default()
            },
            "3",
            short(),
            3,
            0,
            0,
        ),
        // So is a download that hit DOWNLOAD_TIMEOUT_SECONDS (:5066-5082).
        (
            Fake {
                slow: 1,
                ..Default::default()
            },
            "3",
            Ok(()),
            2,
            0,
            10,
        ),
        (
            Fake {
                slow: usize::MAX,
                ..Default::default()
            },
            "2",
            Err(RpcError::Disconnected.to_string()),
            2,
            0,
            20,
        ),
        // A timeout after the file was published leaves a whole file: the
        // next attempt finds it and the transfer is complete.
        (
            Fake {
                late: Some(b"abc"),
                ..Default::default()
            },
            "3",
            Ok(()),
            2,
            0,
            10,
        ),
        // A file there that is not whole is refused.
        (
            Fake {
                late: Some(b"ab"),
                ..Default::default()
            },
            "3",
            Err(RpcError::Size.to_string()),
            2,
            0,
            10,
        ),
        // An expired reference and a short download draw on one budget.
        (
            Fake {
                refresh: Some(12),
                short: 2,
                ..Default::default()
            },
            "3",
            Ok(()),
            3,
            1,
            0,
        ),
        (
            Fake {
                refresh: Some(12),
                short: 2,
                ..Default::default()
            },
            "2",
            short(),
            2,
            1,
            0,
        ),
    ];
    for (case, (mut source, attempts, result, saves, refreshes, seconds)) in
        cases.into_iter().enumerate()
    {
        source.policy = Some(policy("MEDIA_REFRESH_MAX_ATTEMPTS", Some(attempts)));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let start = tokio::time::Instant::now();
        let got = transport::transfer(&source, peer(), 4, &file, &path, &config.media, None)
            .await
            .map_err(|e| e.to_string());
        assert_eq!(got, result, "case {case}");
        assert_eq!(*source.saves.lock().unwrap(), saves, "case {case}");
        assert_eq!(*source.refreshes.lock().unwrap(), refreshes, "case {case}");
        assert_eq!(start.elapsed().as_secs(), seconds, "case {case}");
        assert_eq!(
            path.exists(),
            result.is_ok() || source.late.is_some(),
            "case {case}"
        );
    }
}

// Both auth errors print 9.14.2's own sentence (telegram_backup.py:1272),
// then the login page it points to (__init__.py:25). The one-shot backup
// prints this text as its message.
#[test]
fn an_auth_failure_reads_as_9x_sign_in_message() {
    for shown in [
        CaptureError::Unauthorized.to_string(),
        Error::Unauthorized.to_string(),
    ] {
        assert!(
            shown.starts_with("Session not authorized. Please run authentication setup."),
            "{shown}"
        );
        assert!(
            shown.ends_with(
                "https://geiserx.github.io/Telegram-Archive/getting-started/telegram-login/"
            ),
            "{shown}"
        );
    }
}

// The gap fill stops on an auth failure in a refresh, as the sweep does:
// it reports a sign-in problem and requests nothing more.
#[tokio::test]
async fn a_gap_transfer_reports_an_auth_failure_in_a_refresh() {
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    let auth: [fn() -> RpcError; 2] = [|| RpcError::Unauthorized, || RpcError::CodeExpired];
    for error in auth {
        let shown = error().to_string();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let source = Fake {
            expired: 1,
            refresh_error: Some(error),
            ..Default::default()
        };
        let result = gap_transfer(&source, peer(), 4, &file, &config.media, &path).await;
        assert!(
            matches!(result, Err(Error::Unauthorized)),
            "{shown}: {result:?}"
        );
        assert_eq!(*source.saves.lock().unwrap(), 1, "{shown}");
        assert_eq!(*source.refreshes.lock().unwrap(), 1, "{shown}");
        assert!(!path.exists(), "{shown}");
    }
}

// Gap fill gets a FloodWait from the refresh as Error::Interrupted, which
// ends the range in ta-cli fill_range, as a FloodWait on a history page does
// there (9x-port-ledger row 16). The control is a FloodWait from the
// download itself: it costs only the file, so it comes back as Error::Client.
#[tokio::test]
async fn a_flood_wait_in_a_gap_refresh_ends_the_range() {
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    let flood: fn() -> RpcError = || RpcError::Flood {
        seconds: 120,
        premium: false,
    };
    for in_refresh in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let source = if in_refresh {
            Fake {
                location: Some(("LOCATION_INVALID", 1)),
                refresh_errors: Mutex::new(vec![flood()]),
                policy: Some(policy("BACKOFF_MIN_SECONDS", Some("0"))),
                ..Default::default()
            }
        } else {
            Fake {
                save_error: Some(flood),
                ..Default::default()
            }
        };
        let result = gap_transfer(&source, peer(), 4, &file, &config.media, &path).await;
        let seen = (
            *source.saves.lock().unwrap(),
            *source.refreshes.lock().unwrap(),
        );
        if in_refresh {
            assert!(matches!(result, Err(Error::Interrupted)), "{result:?}");
            assert_eq!(seen, (1, 1));
        } else {
            assert!(matches!(result, Err(Error::Client)), "{result:?}");
            assert_eq!(seen, (1, 0));
        }
        assert!(!path.exists());
    }
}

// 9.x swallows an RPC, connection or I/O error from the refresh and tries the
// file again with the current reference (telegram_backup.py:4913-4915,
// :5004-5018). Any other error leaves the refresh and ends the transfer.
#[tokio::test]
async fn a_transient_refresh_failure_tries_the_file_again() {
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    let transient: [fn() -> RpcError; 2] = [
        || RpcError::Disconnected,
        || RpcError::Rpc {
            code: 500,
            name: "INTERNAL".into(),
            value: None,
        },
    ];
    for error in transient {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let source = Fake {
            expired: 1,
            refresh_error: Some(error),
            ..Default::default()
        };
        assert!(matches!(
            transport::transfer(&source, peer(), 4, &file, &path, &config.media, None).await,
            Ok(())
        ));
        assert_eq!(*source.saves.lock().unwrap(), 2);
        assert_eq!(std::fs::read(&path).unwrap(), b"abc");
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let source = Fake {
        expired: 1,
        refresh_error: Some(|| RpcError::Invalid("peer")),
        ..Default::default()
    };
    assert!(matches!(
        transport::transfer(&source, peer(), 4, &file, &path, &config.media, None).await,
        Err(RpcError::Invalid("peer"))
    ));
    assert_eq!(*source.saves.lock().unwrap(), 1);
    assert!(!path.exists());
}

// A message deleted on Telegram tries the old reference again until the
// attempts run out, as 9.x does (telegram_backup.py:4916-4917, :5004-5018),
// and leaves the file not downloaded.
#[tokio::test]
async fn a_deleted_message_uses_the_attempts_before_the_transfer_ends() {
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let source = Fake {
        expired: usize::MAX,
        refresh_error: Some(|| RpcError::RefreshFile),
        ..Default::default()
    };
    assert!(matches!(
        transport::transfer(&source, peer(), 4, &file, &path, &config.media, None).await,
        Err(RpcError::RefreshFile)
    ));
    assert_eq!(
        (
            *source.saves.lock().unwrap(),
            *source.refreshes.lock().unwrap()
        ),
        (3, 2)
    );
    assert!(!path.exists());
}

#[test]
fn selects_largest_photo_and_respects_chat_and_size_filters() {
    let mut m = raw(8);
    m.media = Some(
        t::MessageMediaPhoto {
            spoiler: false,
            live_photo: false,
            ttl_seconds: None,
            video: None,
            photo: Some(
                t::Photo {
                    id: 5,
                    has_stickers: false,
                    access_hash: 0,
                    file_reference: vec![],
                    date: 0,
                    dc_id: 1,
                    video_sizes: None,
                    sizes: vec![
                        t::PhotoSize {
                            r#type: "s".into(),
                            w: 20,
                            h: 20,
                            size: 300,
                        }
                        .into(),
                        t::PhotoSizeProgressive {
                            r#type: "x".into(),
                            w: 200,
                            h: 200,
                            sizes: vec![1024, 1_048_577],
                        }
                        .into(),
                    ],
                }
                .into(),
            ),
        }
        .into(),
    );
    for (setting, value, admitted) in [
        ("MAX_MEDIA_SIZE_MB", "2".to_string(), true),
        ("MAX_MEDIA_SIZE_MB", "1".to_string(), false),
        ("SKIP_MEDIA_CHAT_IDS", CHAT.to_string(), false),
    ] {
        let config = Config::from_map([(setting, value)]).unwrap();
        let scoped = config.for_account(1).unwrap();
        let (output, _) =
            mapping::convert(m.clone().into(), &Default::default(), &scoped, OWNER, CHAT)
                .unwrap()
                .unwrap();
        assert_eq!(output.file.is_some(), admitted);
        if admitted {
            assert_eq!(output.message.document.unwrap().size, 1_048_577);
            assert_eq!(output.extra.unwrap().media, Some(("photo", 5)));
        }
    }
}

#[test]
fn wrong_peer_is_rejected_and_topic_creation_uses_its_own_id() {
    let config = Config::from_map([("SKIP_TOPIC_IDS", format!("{CHAT}:8"))]).unwrap();
    let scoped = config.for_account(1).unwrap();
    assert!(mapping::convert(message(4), &Default::default(), &scoped, OWNER, -7).is_err());
    let mut m = t::MessageService {
        out: false,
        mentioned: false,
        media_unread: false,
        reactions_are_possible: false,
        silent: false,
        post: false,
        legacy: false,
        id: 8,
        from_id: None,
        peer_id: peer().id.into(),
        saved_peer_id: None,
        reply_to: None,
        date: 1,
        reactions: None,
        ttl_period: None,
        action: t::MessageActionTopicCreate {
            title_missing: false,
            title: "Thread".into(),
            icon_color: 1,
            icon_emoji_id: None,
        }
        .into(),
    };
    assert!(
        mapping::convert(m.clone().into(), &Default::default(), &scoped, OWNER, CHAT)
            .unwrap()
            .is_none()
    );
    m.id = 9;
    let (_, fields) = mapping::map_history(m.clone().into(), &Names::new(), &scoped, OWNER, CHAT)
        .unwrap()
        .unwrap();
    assert_eq!(fields.raw["action_type"], "topic_create");
    assert_eq!(fields.raw["new_title"], "Thread");
    let (output, _) = mapping::convert(m.into(), &Default::default(), &scoped, OWNER, CHAT)
        .unwrap()
        .unwrap();
    assert_eq!(output.extra.unwrap().top, Some(9));
    assert_eq!(output.message.sender.id, CHAT);
}

fn rich(text: &str, part: bool) -> e::RichMessage {
    t::RichMessage {
        rtl: false,
        part,
        photos: vec![],
        documents: vec![],
        blocks: vec![
            t::PageBlockParagraph {
                text: t::TextBold {
                    text: t::TextPlain { text: text.into() }.into(),
                }
                .into(),
            }
            .into(),
        ],
    }
    .into()
}

fn scripted(rows: Vec<e::Message>) -> Fake {
    Fake {
        script: Some(rows),
        ..Default::default()
    }
}

fn voice(id: i64) -> e::MessageMedia {
    let mut file = media(id);
    let e::MessageMedia::Document(m) = &mut file else {
        unreachable!()
    };
    let Some(e::Document::Document(d)) = &mut m.document else {
        unreachable!()
    };
    d.mime_type = "audio/ogg".into();
    d.attributes = vec![
        t::DocumentAttributeAudio {
            voice: true,
            duration: 11,
            title: None,
            performer: None,
            waveform: None,
        }
        .into(),
    ];
    file
}

fn initial() -> Fake {
    let e::Message::Message(mut m) = message(4) else {
        unreachable!()
    };
    m.message.clear();
    m.rich_message = Some(rich("🚲", true));
    m.grouped_id = Some(9007199254740993);
    m.media = Some(voice(77));
    m.post_author = Some("Signature".into());
    m.edit_date = Some(60);
    m.edit_hide = true;
    let mut fwd = t::MessageFwdHeader::from_bytes(&[0; 8]).unwrap();
    fwd.from_id = Some(peer().id.into());
    fwd.channel_post = Some(123);
    m.fwd_from = Some(fwd.into());
    let Some(e::MessageReplyHeader::Header(r)) = &mut m.reply_to else {
        unreachable!()
    };
    r.quote_text = Some("λ".repeat(120));
    let mut wrong = m.clone();
    wrong.rich_message = Some(rich("🚲 wrong", false));
    wrong.edit_date = Some(61);
    let mut mismatch = m.clone();
    mismatch.rich_message = Some(rich("wrong prefix", false));
    let mut whole = m.clone();
    whole.rich_message = Some(rich("🚲 ride", false));
    let mut other = raw(6);
    other.from_id = Some(peer().id.into());
    other.entities = Some(vec![
        t::MessageEntityTextUrl {
            offset: 0,
            length: 4,
            url: "https://example.invalid".into(),
        }
        .into(),
    ]);
    other.media = Some(
        t::MessageMediaDice {
            game_outcome: None,
            emoticon: "🎲".into(),
            value: 3,
        }
        .into(),
    );
    Fake {
        whole: vec![wrong.into(), mismatch.into(), whole.into()],
        check_options: true,
        ..scripted(vec![m.into(), other.into()])
    }
}

async fn history_scenario(db: Database, root: &Path) {
    macro_rules! query {
        ($sql:literal) => {
            match &db {
                Database::Sqlite(p) => sqlx::query_as($sql).fetch_one(p).await.unwrap(),
                Database::Postgres(p) => sqlx::query_as($sql).fetch_one(p).await.unwrap(),
            }
        };
    }
    macro_rules! execute {
        ($sql:literal) => {
            match &db {
                Database::Sqlite(p) => {
                    sqlx::query($sql).execute(p).await.unwrap();
                }
                Database::Postgres(p) => {
                    sqlx::query($sql).execute(p).await.unwrap();
                }
            }
        };
    }
    let cfg = Config::from_map([
        ("TELEGRAM_API_ID", "42"),
        ("DOWNLOAD_CHAT_DESCRIPTION", "true"),
        ("PARALLEL_DOWNLOAD_ENABLED", "true"),
        ("PARALLEL_DOWNLOAD_CONNECTIONS", "3"),
        ("PARALLEL_DOWNLOAD_MIN_SIZE_MB", "2"),
        ("PARALLEL_DOWNLOAD_PART_SIZE_KB", "128"),
        ("DOWNLOAD_DOCUMENT_MIME_TYPES", "text/plain"),
    ])
    .unwrap();
    let a = Archive::open(db.clone(), root.join("media"), OWNER, 1, "Synthetic")
        .await
        .unwrap();
    let account = a.account_id();
    // The second media write fails after the first row, its sender and its
    // reaction have all been written. No part of the batch can survive.
    execute!("CREATE UNIQUE INDEX reject_second_media ON media(account_id)");
    let mut interrupted = client(initial(), &db, account, &cfg);
    failure::unfinished(interrupted.run(&a).await);
    assert_eq!(*interrupted.source.saves.lock().unwrap(), 1);
    let state: (i64, i64, i64, i64, i64) = query!(
        "SELECT (SELECT COUNT(*) FROM messages),(SELECT COUNT(*) FROM users),(SELECT COUNT(*) FROM reactions),(SELECT COUNT(*) FROM media),(SELECT COUNT(*) FROM sync_status)"
    );
    assert_eq!(state, (0, 0, 0, 0, 0));
    assert_eq!(failure::record(&db, account).await, None);
    execute!("DROP INDEX reject_second_media");
    let mut resumed = client(initial(), &db, account, &cfg);
    let report = resumed.run(&a).await.unwrap();
    assert_eq!(*resumed.source.starts.lock().unwrap(), [0]);
    assert_eq!((report.messages, report.downloads), (2, 0));
    let receipt: (chrono::NaiveDateTime,) =
        query!("SELECT observed_at FROM reaction_history ORDER BY id LIMIT 1");
    assert_eq!(receipt.0.and_utc().timestamp(), 1735689600);
    let cursor: (i64, i32) = query!("SELECT last_message_id,message_count FROM sync_status");
    assert_eq!(cursor, (6, 2));
    let row: (String, String, i64, String, i32, i64, String) = query!(
        "SELECT text,sender_name,reply_to_top_id,reply_to_text,edit_hide,forward_from_id,raw_data FROM messages WHERE id=4"
    );
    assert_eq!(
        (&*row.0, &*row.1, row.2, row.3, row.4, row.5),
        ("🚲 ride", "Test Author", 2, "λ".repeat(100), 1, CHAT)
    );
    let raw_data: serde_json::Value = serde_json::from_str(&row.6).unwrap();
    assert_eq!(
        raw_data["entities"][0],
        serde_json::json!({"type":"bold","offset":0,"length":7})
    );
    assert_eq!(raw_data["grouped_id"], "9007199254740993");
    assert_eq!(raw_data["forward_origin"]["message_id"], 123);
    assert_eq!(raw_data["forward_from_name"], "Forum");
    assert_eq!(raw_data["post_author"], "Signature");
    let (second,): (String,) = query!("SELECT raw_data FROM messages WHERE id=6");
    let second: serde_json::Value = serde_json::from_str(&second).unwrap();
    assert_eq!(second["dice"]["value"], 3);
    assert_eq!(second["entities"][0]["type"], "text_url");
    let sender: (String, String, i64) =
        query!("SELECT first_name,last_name,(SELECT COUNT(*) FROM users) FROM users WHERE id=8");
    assert_eq!(sender, ("Test".into(), "Author".into(), 1));
    let description: (String, i32) = query!("SELECT description,participants_count FROM chats");
    assert_eq!(description, ("Example forum".into(), 13));
    let icon: (String,) = query!("SELECT icon_emoji FROM forum_topics WHERE id=2");
    assert_eq!(icon.0, "🌱");
    let media_row: (String, String, i32, String) =
        query!("SELECT id,type,duration,file_name FROM media WHERE message_id=4");
    assert_eq!(
        media_row,
        (
            format!("{CHAT}_4_voice"),
            "voice".into(),
            11,
            "77.ogg".into()
        )
    );
    // Simulate a listener row ahead of the durable history cursor. A
    // partial same-second hidden edit may not displace either full item.
    execute!("DELETE FROM sync_status");
    let mut stale = raw(4);
    stale.message.clear();
    stale.rich_message = Some(rich("🚲", true));
    stale.edit_date = Some(60);
    stale.edit_hide = true;
    stale.media = Some(media(88));
    let e::Message::Message(first) = message(4) else {
        unreachable!()
    };
    let Some(e::MessageReactions::Reactions(mut partial)) = first.reactions else {
        unreachable!()
    };
    partial.min = true;
    partial.results.clear();
    stale.reactions = Some(partial.into());
    client(scripted(vec![stale.into()]), &db, account, &cfg)
        .run(&a)
        .await
        .unwrap();
    let kept: (String, String) = query!(
        "SELECT text,telegram_file_id FROM messages JOIN media ON media.message_id=messages.id WHERE messages.id=4"
    );
    assert_eq!(kept, ("🚲 ride".into(), "77".into()));
    let active: (i64,) = query!("SELECT COUNT(*) FROM reactions WHERE removed_at IS NULL");
    assert_eq!(active.0, 1);
    execute!("DELETE FROM sync_status");
    let mut edit = raw(4);
    edit.edit_date = Some(62);
    edit.media = Some(media(99));
    let report = client(scripted(vec![edit.into()]), &db, account, &cfg)
        .run(&a)
        .await
        .unwrap();
    assert_eq!(report.downloads, 0);
    let retired: (i64,) = query!("SELECT COUNT(*) FROM reactions WHERE removed_at IS NOT NULL");
    assert_eq!(retired.0, 1);
    let current: (String, String, String, i32, Option<String>) = query!(
        "SELECT id,telegram_file_id,skip_reason,downloaded,file_path FROM media WHERE message_id=4"
    );
    assert_eq!(
        current,
        (
            format!("{CHAT}_4_document_v1"),
            "99".into(),
            "filtered".into(),
            0,
            None
        )
    );
    let prior: (String, String, String, i32) =
        query!("SELECT media_id,telegram_file_id,file_path,duration FROM media_versions");
    assert_eq!(prior.0, format!("{CHAT}_4_voice"));
    assert_eq!((prior.1, prior.3), ("77".into(), 11));
    assert_eq!(std::fs::read(prior.2).unwrap(), b"abc");
    let version: (String, chrono::NaiveDateTime, String, String, String) =
        query!("SELECT text,date,entities,rich_message,source FROM message_versions");
    assert_eq!(version.0, "🚲 ride");
    assert_eq!(version.1, mapping::time(51).unwrap());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&version.2).unwrap(),
        raw_data["entities"]
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&version.3).unwrap(),
        raw_data["rich_message"]
    );
    assert_eq!(version.4, "backup");
    // Newer visible formatting alone is a version. A hidden reaction edit
    // with a different span must not replace the accepted formatting.
    for (stamp, hidden) in [(63, false), (64, true)] {
        execute!("DELETE FROM sync_status");
        let mut m = raw(4);
        m.edit_date = Some(stamp);
        m.edit_hide = hidden;
        if !hidden {
            m.entities = Some(vec![
                t::MessageEntityCustomEmoji {
                    offset: 0,
                    length: 1,
                    document_id: 987,
                }
                .into(),
            ]);
        }
        client(scripted(vec![m.into()]), &db, account, &cfg)
            .run(&a)
            .await
            .unwrap();
    }
    let last: (chrono::NaiveDateTime, i64, i64) = query!(
        "SELECT edit_date,(SELECT COUNT(*) FROM message_versions),(SELECT document_id FROM custom_emoji) FROM messages WHERE id=4"
    );
    assert_eq!(last, (mapping::time(63).unwrap(), 2, 987));
    // Preview changes are independent of text edits. Keep the original
    // capture and append each subsequent distinct state only once.
    for title in ["Initial", "Changed", "Changed"] {
        execute!("DELETE FROM sync_status");
        let mut m = raw(8);
        m.media = Some(webpage("https://example.invalid", title, None));
        client(scripted(vec![m.into()]), &db, account, &cfg)
            .run(&a)
            .await
            .unwrap();
    }
    let previews: (String, String, i64) = query!(
        "SELECT raw_data,(SELECT payload FROM message_snapshots LIMIT 1),(SELECT COUNT(*) FROM message_snapshots) FROM messages WHERE id=8"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&previews.0).unwrap()["webpage"]["title"],
        "Initial"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&previews.1).unwrap()["title"],
        "Changed"
    );
    assert_eq!(previews.2, 1);
    failure::multiple_failures(&db, &a, &cfg).await;
}

#[tokio::test]
async fn sqlite_atomic_history() {
    let root = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    history_scenario(db, root.path()).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires local initdb and pg_ctl"]
async fn postgres_atomic_history() {
    use std::process::Command;
    struct Cluster(tempfile::TempDir);
    impl Drop for Cluster {
        fn drop(&mut self) {
            let _ = Command::new("pg_ctl")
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
    let db = Database::connect(&format!(
        "postgresql://synthetic@localhost/postgres?host={}&sslmode=disable",
        socket.display()
    ))
    .await
    .unwrap();
    let Database::Postgres(pool) = &db else {
        unreachable!()
    };
    // Use production tables and indexes without requiring the optional
    // search extension in a minimal local PostgreSQL distribution.
    for ddl in [
        include_str!("../../ta-db/sql/postgresql_core.sql"),
        include_str!("../../ta-db/sql/postgresql_history.sql"),
        include_str!("../../ta-db/sql/indexes.sql"),
    ] {
        sqlx::raw_sql(ddl).execute(pool).await.unwrap();
    }
    history_scenario(db.clone(), &socket).await;
    stored_texts_name_only_whom_the_page_names(db.clone(), &socket).await;
    forwards::scenario(&db, &socket).await;
}

fn webpage(url: &str, title: &str, document: Option<e::Document>) -> e::MessageMedia {
    let mut bytes = vec![0; 12];
    bytes.extend(url.to_string().to_bytes());
    bytes.extend(url.to_string().to_bytes());
    bytes.extend(0_i32.to_bytes());
    let mut page = t::WebPage::from_bytes(&bytes).unwrap();
    page.title = Some(title.into());
    page.document = document;
    t::MessageMediaWebPage {
        force_large_media: false,
        force_small_media: false,
        manual: false,
        safe: false,
        webpage: page.into(),
    }
    .into()
}

#[test]
fn previews_survive_download_policy_and_filter_precedes_size() {
    let e::MessageMedia::Document(d) = media(101) else {
        unreachable!()
    };
    let Some(e::Document::Document(mut doc)) = d.document else {
        unreachable!()
    };
    doc.size = 2 << 20;
    for (url, key, value, expected) in [
        (
            "https://www.youtube.com/watch",
            "DOWNLOAD_YOUTUBE_VIDEOS",
            "false",
            None,
        ),
        (
            "https://www.youtube.com/watch",
            "DOWNLOAD_YOUTUBE_VIDEOS",
            "true",
            Some("oversize"),
        ),
        (
            "https://example.invalid",
            "DOWNLOAD_MEDIA_TYPES",
            "voice",
            Some("filtered"),
        ),
        ("https://example.invalid", "DOWNLOAD_MEDIA", "false", None),
        (
            "https://example.invalid",
            "DOWNLOAD_DOCUMENT_MIME_TYPES",
            "text/plain",
            Some("oversize"),
        ),
    ] {
        let base = Config::from_map([("MAX_MEDIA_SIZE_MB", "1"), (key, value)]).unwrap();
        let mut m = raw(8);
        m.media = Some(webpage(url, "Preview", Some(doc.clone().into())));
        let (mapped, fields) = mapping::map_history(
            m.into(),
            &Names::new(),
            &base.for_account(1).unwrap(),
            OWNER,
            CHAT,
        )
        .unwrap()
        .unwrap();
        assert!(mapped.file.is_none());
        assert_eq!(fields.raw["webpage"]["title"], "Preview");
        assert_eq!(
            fields
                .media
                .as_ref()
                .map(|f| (f.kind, f.file_id, f.skip_reason)),
            expected.map(|reason| ("webpage", Some(101), Some(reason)))
        );
    }
}

#[tokio::test]
async fn fully_filtered_topic_advances_without_counting_or_downloading() {
    let root = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), root.path().join("media"), OWNER, 1, "A")
        .await
        .unwrap();
    let config = Config::from_map([("SKIP_TOPIC_IDS", format!("{CHAT}:2"))]).unwrap();
    for expected in [0, 4] {
        let mut sweep = client(
            scripted(vec![message(4)]),
            &db,
            archive.account_id(),
            &config,
        );
        let report = sweep.run(&archive).await.unwrap();
        assert_eq!((report.messages, report.downloads), (0, 0));
        assert_eq!(*sweep.source.starts.lock().unwrap(), [expected]);
    }
    let Database::Sqlite(pool) = db else {
        unreachable!()
    };
    let row: (i64, i32) = sqlx::query_as("SELECT last_message_id,message_count FROM sync_status")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(row, (4, 0));
}

impl ta_assets::map::Source for Fake {
    async fn dc(&self) -> Rpc<i32> {
        Ok(3)
    }
    async fn chunk(
        &self,
        dc: i32,
        request: &t::InputWebFileGeoPointLocation,
        offset: i32,
    ) -> Rpc<(i32, Vec<u8>)> {
        assert_eq!(
            (
                dc,
                offset,
                request.w,
                request.h,
                request.scale,
                request.zoom
            ),
            (3, 0, 320, 240, 2, 15)
        );
        *self.saves.lock().unwrap() += 1;
        match request.access_hash {
            11 => Ok((4, vec![0xff, 0xd8, 0xff, 1])),
            12 => Err(RpcError::Rpc {
                code: 400,
                name: "LOCATION_INVALID".into(),
                value: None,
            }),
            13 => Err(RpcError::Flood {
                seconds: 120,
                premium: true,
            }),
            _ => panic!("unexpected map request"),
        }
    }
}

fn location(id: i32, lat: f64, hash: i64, live: bool) -> e::Message {
    let mut m = raw(id);
    let geo = t::GeoPoint {
        lat,
        long: 2.5,
        access_hash: hash,
        accuracy_radius: Some(5),
    }
    .into();
    m.media = Some(if live {
        t::MessageMediaGeoLive {
            geo,
            heading: Some(90),
            period: 900,
            proximity_notification_radius: None,
        }
        .into()
    } else {
        t::MessageMediaGeo { geo }.into()
    });
    m.into()
}

// The last batch is stored before its map previews are, so this failure cannot
// fail the chat. It still gets the line of a failed chat, not a debug line
// about pins, and the backup goes on.
#[tokio::test]
async fn a_failed_map_preview_of_the_last_batch_is_reported() {
    const CHILD: &str = "TA_TEST_LAST_MAP";
    if std::env::var_os(CHILD).is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::a_failed_map_preview_of_the_last_batch_is_reported",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{err}");
        assert_eq!(err.matches("Error backing up chat").count(), 6, "{err}");
        return;
    }
    // A full batch has two messages. A third one is after the failure, so the
    // chat waits for the next run.
    for (count, stored) in [(1, 1), (2, 2), (3, 2)] {
        for empty_end in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let config =
                Config::from_map([("BACKUP_PATH", temp.path().to_str().unwrap())]).unwrap();
            let db = Database::connect("sqlite::memory:").await.unwrap();
            db.migrate().await.unwrap();
            let Database::Sqlite(pool) = &db else {
                unreachable!()
            };
            let archive = Archive::open(db.clone(), config.media_path.clone(), OWNER, 1, "A")
                .await
                .unwrap();
            sqlx::raw_sql(
                "CREATE TRIGGER no_map BEFORE UPDATE ON media BEGIN SELECT RAISE(ABORT,'synthetic'); END",
            )
            .execute(pool)
            .await
            .unwrap();
            let source = Fake {
                empty_end,
                ..scripted((1..=count).map(|id| location(id, 1.5, 11, false)).collect())
            };
            let mut c = client(source, &db, archive.account_id(), &config);
            let report = c.run(&archive).await.unwrap();
            assert_eq!((report.messages, report.downloads), (stored, 0));
            // With every message stored, the later checks include the chat.
            let (whole, rest) = if count == 3 {
                (vec![], vec![CHAT])
            } else {
                (vec![CHAT], vec![])
            };
            assert_eq!(
                (report.completed, report.unfinished),
                (whole, rest),
                "{count} {empty_end}"
            );
        }
    }
}

#[tokio::test]
async fn maps_follow_committed_batches_and_pause_without_stopping_history() {
    let temp = tempfile::tempdir().unwrap();
    let config = Config::from_map([("BACKUP_PATH", temp.path().to_str().unwrap())]).unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let archive = Archive::open(db.clone(), config.media_path.clone(), OWNER, 1, "A")
        .await
        .unwrap();
    let rows = vec![
        location(1, 1.5, 11, true),
        location(2, 1.5, 11, false),
        location(3, 3.0, 0, false),
        location(4, 4.0, 12, false),
        location(5, 5.0, 13, false),
        location(6, 6.0, 14, false),
        location(7, 7.0, 14, false),
    ];
    let mut c = client(scripted(rows), &db, archive.account_id(), &config);
    let report = c.run(&archive).await.unwrap();
    assert_eq!((report.messages, report.downloads), (7, 2));
    assert_eq!(*c.source.saves.lock().unwrap(), 3);
    type Stored = (i64, i32, Option<String>, Option<String>);
    let stored: Vec<Stored> = sqlx::query_as(
        "SELECT message_id,downloaded,file_name,skip_reason FROM media ORDER BY message_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(stored.len(), 7);
    assert_eq!(stored[0].2.as_deref(), Some("map_1bffa8fb3d467ca2.jpg"));
    assert_eq!(stored[0].2, stored[1].2);
    assert_eq!(stored[2].3.as_deref(), Some("map_not_served"));
    assert_eq!(stored[3].3, stored[2].3);
    assert!(stored[4..].iter().all(|r| r.1 == 0 && r.3.is_none()));
    let raw: String = sqlx::query_scalar("SELECT raw_data FROM messages WHERE id=1")
        .fetch_one(pool)
        .await
        .unwrap();
    assert!(!raw.contains("access_hash"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&raw).unwrap()["geo_live"]["heading"],
        90
    );

    // A different account can hold the same chat/message ids with another point.
    let other = Archive::open(db.clone(), config.media_path.clone(), OWNER + 1, 2, "B")
        .await
        .unwrap();
    let mut second = client(
        scripted(vec![location(1, 1.0, 11, true)]),
        &db,
        other.account_id(),
        &config,
    );
    assert_eq!(second.run(&other).await.unwrap().downloads, 1);
    let filenames = || {
        sqlx::query_scalar::<_, String>(
            "SELECT file_name FROM media WHERE message_id=1 ORDER BY account_id",
        )
        .fetch_all(pool)
    };
    assert_eq!(
        filenames().await.unwrap(),
        ["map_1bffa8fb3d467ca2.jpg", "map_f8a82800be29dad1.jpg"]
    );

    sqlx::query("UPDATE sync_status SET last_message_id=0 WHERE account_id=$1")
        .bind(archive.account_id())
        .execute(pool)
        .await
        .unwrap();
    let mut replay = client(
        scripted(vec![
            location(1, 2.5, 11, true),
            location(2, 2.5, 14, false),
        ]),
        &db,
        archive.account_id(),
        &config,
    );
    assert_eq!(replay.run(&archive).await.unwrap().downloads, 1);
    assert_eq!(
        filenames().await.unwrap(),
        ["map_db622e64c4b3574d.jpg", "map_f8a82800be29dad1.jpg"]
    );
    assert!(
        config
            .media_path
            .join(CHAT.to_string())
            .join("map_1bffa8fb3d467ca2.jpg")
            .is_file()
    );
}

#[tokio::test]
async fn skipped_chat_media_keeps_the_location_card_without_requesting_a_map() {
    let temp = tempfile::tempdir().unwrap();
    let config = Config::from_map([
        ("BACKUP_PATH", temp.path().to_str().unwrap().to_owned()),
        ("SKIP_MEDIA_CHAT_IDS", CHAT.to_string()),
    ])
    .unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), config.media_path.clone(), OWNER, 1, "A")
        .await
        .unwrap();
    let mut history = client(
        scripted(vec![location(1, 1.5, 14, false)]),
        &db,
        archive.account_id(),
        &config,
    );
    assert_eq!(history.run(&archive).await.unwrap().downloads, 0);
    let Database::Sqlite(pool) = db else {
        unreachable!()
    };
    let (raw, count): (String, i64) =
        sqlx::query_as("SELECT raw_data,(SELECT count(*) FROM media) FROM messages")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 0);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&raw).unwrap()["geo"]["lat"],
        1.5
    );
}

#[tokio::test]
async fn guessed_legacy_id_does_not_discard_a_completed_history_download() {
    let root = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), root.path().join("media"), OWNER, 1, "A")
        .await
        .unwrap();
    let cfg = Config::from_map([("DOWNLOAD_MEDIA", "true")]).unwrap();
    let account = archive.account_id();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    // A pre-migration sender filename resembles a Telegram file ID. There
    // is no recorded ID and the message has never been edited.
    sqlx::raw_sql(
        "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
             VALUES(1,-1000000000007,'legacy','group',0);
         INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
             VALUES(1,-1000000000007,4,'1970-01-01 00:00:51.000000','item 4',0,0);
         INSERT INTO media(account_id,chat_id,message_id,id,type,file_name,downloaded)
             VALUES(1,-1000000000007,4,'pending','document','10153940000000000_scan.pdf',0);",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut sweep = client(scripted(vec![message(4)]), &db, account, &cfg);
    let report = sweep.run(&archive).await.unwrap();
    assert_eq!(
        (report.messages, report.messages_read, report.downloads),
        (0, 1, 1)
    );
    let (cursor, downloaded, file, path): (i64, i32, Option<String>, Option<String>) =
        sqlx::query_as(
            "SELECT last_message_id,downloaded,telegram_file_id,file_path
             FROM sync_status JOIN media USING(account_id,chat_id) WHERE media.id='pending'",
        )
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(cursor, 4);
    assert_eq!((downloaded, file.as_deref()), (1, Some("12")));
    assert_eq!(std::fs::read(path.unwrap()).unwrap(), b"abc");
}

#[tokio::test]
async fn a_clean_pass_keeps_no_failure_from_the_pass_before() {
    let temp = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), temp.path().join("media"), OWNER, 1, "A")
        .await
        .unwrap();
    let config = Config::from_map(std::iter::empty::<(&str, &str)>()).unwrap();
    let mut capture = client(
        Fake {
            script: Some(vec![]),
            ..Default::default()
        },
        &db,
        archive.account_id(),
        &config,
    );
    // An earlier pass recorded a failure that the archive then swallowed.
    capture.failure = Some(CaptureError::Telegram("synthetic".into()));
    capture.capture(&archive).await.unwrap();
    assert!(capture.failure.is_none());
}

// A stop during a download ends the sweep before its batch commits. 9.x
// cancels the task, so the message and its checkpoint are not stored.
#[tokio::test]
async fn a_stop_during_a_download_commits_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let archive = Archive::open(db.clone(), temp.path().join("media"), OWNER, 1, "A")
        .await
        .unwrap();
    let config = Config::from_map(std::iter::empty::<(&str, &str)>()).unwrap();
    let mut capture = client(
        Fake {
            expired: 1,
            refresh_error: Some(|| RpcError::Stopped),
            ..Default::default()
        },
        &db,
        archive.account_id(),
        &config,
    );
    assert!(matches!(
        capture.run(&archive).await,
        Err(CaptureError::Archive(Error::Interrupted))
    ));
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(stored, 0);
}

// A FloodWait from the refresh after a location error costs only the file, as
// in 9.x (9x-port-ledger row 16). It stays pending without a second attempt.
// The control has the same two files and a refresh that only loses its
// connection, so it uses all three attempts.
#[tokio::test]
async fn a_flood_wait_in_a_location_refresh_costs_only_the_file() {
    for flood in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let archive = Archive::open(db.clone(), temp.path().join("media"), OWNER, 1, "A")
            .await
            .unwrap();
        let config = Config::from_map(std::iter::empty::<(&str, &str)>()).unwrap();
        let rows = [(4, 12), (5, 13)].map(|(id, file)| {
            let mut m = raw(id);
            m.media = Some(media(file));
            e::Message::from(m)
        });
        let (failures, refresh_errors) = if flood {
            let flood = RpcError::Flood {
                seconds: 120,
                premium: false,
            };
            (1, vec![flood])
        } else {
            (3, vec![RpcError::Disconnected, RpcError::Disconnected])
        };
        let mut capture = client(
            Fake {
                script: Some(rows.to_vec()),
                location: Some(("LOCATION_INVALID", failures)),
                refresh_errors: Mutex::new(refresh_errors),
                policy: Some(policy("BACKOFF_MIN_SECONDS", Some("0"))),
                ..Default::default()
            },
            &db,
            archive.account_id(),
            &config,
        );
        let result = capture.run(&archive).await;
        let calls = (
            *capture.source.saves.lock().unwrap(),
            *capture.source.refreshes.lock().unwrap(),
        );
        let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
            .fetch_one(pool)
            .await
            .unwrap();
        let media: Vec<(i64, i64)> =
            sqlx::query_as("SELECT message_id, downloaded FROM media ORDER BY message_id")
                .fetch_all(pool)
                .await
                .unwrap();
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(calls, if flood { (2, 1) } else { (4, 2) });
        assert_eq!(stored, 2);
        assert_eq!(media, [(4, 0), (5, 1)]);
    }
}

// 9.x skips the pin sync when the request fails and writes nothing
// (telegram_backup.py:4254-4271). Writing back the local pins instead could
// undo an unpin the listener stored in the meantime.
#[tokio::test]
async fn a_denied_pin_request_keeps_the_previous_pins_without_a_write() {
    let temp = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let archive = Archive::open(db.clone(), temp.path().join("media"), OWNER, 1, "A")
        .await
        .unwrap();
    sqlx::query("INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES(1,$1,'forum','group',0)")
        .bind(CHAT)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
          VALUES(1,$1,4,'2025-01-01 00:00:00.000000',0,1)",
    )
    .bind(CHAT)
    .execute(pool)
    .await
    .unwrap();
    sqlx::raw_sql(
        "CREATE TRIGGER no_pin_write BEFORE UPDATE OF is_pinned ON messages
          BEGIN SELECT RAISE(ABORT,'pin write'); END;",
    )
    .execute(pool)
    .await
    .unwrap();
    let config = Config::from_map(std::iter::empty::<(&str, &str)>()).unwrap();
    let mut capture = client(
        Fake {
            script: Some(vec![]),
            pins_denied: true,
            ..Default::default()
        },
        &db,
        archive.account_id(),
        &config,
    );
    capture.capture(&archive).await.unwrap();
    assert!(*capture.source.pins_seen.lock().unwrap());
    assert!(capture.failure.is_none());
    let pinned: i32 = sqlx::query_scalar("SELECT is_pinned FROM messages WHERE id=4")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(pinned, 1);
}

// 9.x writes SQLite times with exactly six fractional digits, and SQLite
// compares them as text, so a sub-microsecond clock must not leak through.
#[tokio::test]
async fn deleted_account_time_keeps_six_fractional_digits() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let store = Store {
        db: db.clone(),
        account: 1,
    };
    let mut dialog = forum_dialog();
    (dialog.kind, dialog.forum, dialog.deleted) = (ChatKind::default(), false, true);
    let at = chrono::DateTime::from_timestamp(1_735_689_600, 123_456_789)
        .unwrap()
        .naive_utc();
    let Database::Sqlite(pool) = &db else {
        panic!()
    };
    sqlx::query(
        "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES(1,42,'deleted','private',0)",
    )
    .execute(pool)
    .await
    .unwrap();
    let _clock = ta_clock::fix(at.and_utc());
    store.describe(42, &dialog, None).await.unwrap();
    let text: String = sqlx::query_scalar("SELECT account_deleted_at FROM chats WHERE id=42")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(text, "2025-01-01 00:00:00.123456");
}

// As in 9.x, the dialog sweep records a private chat in chats only. User
// profiles come from message senders, so a dialog can never overwrite one.
#[tokio::test]
async fn the_dialog_sweep_writes_no_user_profile() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let store = Store {
        db: db.clone(),
        account: 1,
    };
    let Database::Sqlite(pool) = &db else {
        panic!()
    };
    sqlx::query(
        "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES(1,42,'private','private',0)",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut dialog = forum_dialog();
    (dialog.kind, dialog.forum) = (ChatKind::default(), false);
    (dialog.last, dialog.username) = (Some("Example".into()), Some("example".into()));
    store.describe(42, &dialog, None).await.unwrap();
    let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(users, 0);
    let chat: (String, String) = sqlx::query_as("SELECT last_name,username FROM chats WHERE id=42")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(chat, ("Example".into(), "example".into()));
}

// A deleted account sends no more messages, so 9.x records the deletion on
// its users row from the dialog. The archived names stay, and the phone stays
// unless the dialog carries one.
#[tokio::test]
async fn a_deleted_account_dialog_records_the_deletion_on_its_user_row() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let store = Store {
        db: db.clone(),
        account: 1,
    };
    let Database::Sqlite(pool) = &db else {
        panic!()
    };
    sqlx::query(
        "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES(1,42,'a','private',0);
         INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES(1,43,'b','private',0);
         INSERT INTO users(id,first_name,last_name,username,phone,is_bot) VALUES(42,'Ann','Lee','ann','100',0);
         INSERT INTO users(id,first_name,phone,is_bot) VALUES(43,'Bo','100',0)",
    )
    .execute(pool)
    .await
    .unwrap();
    let mut dialog = forum_dialog();
    (dialog.kind, dialog.forum, dialog.deleted) = (ChatKind::default(), false, true);
    dialog.name = String::new();
    let at = chrono::DateTime::from_timestamp(1_735_689_600, 0).unwrap();
    let _clock = ta_clock::fix(at);
    store.describe(42, &dialog, None).await.unwrap();
    dialog.phone = Some("200".into());
    store.describe(43, &dialog, None).await.unwrap();
    type Row = (
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id,first_name,last_name,username,phone,account_deleted_at FROM users ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let stamp = Some("2025-01-01 00:00:00.000000".to_string());
    assert_eq!(
        rows,
        vec![
            (
                42,
                Some("Ann".into()),
                Some("Lee".into()),
                Some("ann".into()),
                Some("100".into()),
                stamp.clone()
            ),
            (43, Some("Bo".into()), None, None, Some("200".into()), stamp),
        ]
    );
}

// As in 9.x (telegram_backup.py:3227), that user row never costs the chat its
// messages.
async fn a_failed_row_of_a_deleted_account(db: Database, refuse: &'static str) {
    let temp = tempfile::tempdir().unwrap();
    let archive = Archive::open(db.clone(), temp.path().join("media"), OWNER, 1, "A")
        .await
        .unwrap();
    match &db {
        Database::Sqlite(p) => sqlx::raw_sql(refuse).execute(p).await.map(drop),
        Database::Postgres(p) => sqlx::raw_sql(refuse).execute(p).await.map(drop),
    }
    .unwrap();
    let mut dialog = forum_dialog();
    (dialog.forum, dialog.deleted) = (false, true);
    // Without a kind the chat filter leaves the dialog out of the backup.
    dialog.kind = ChatKind::archived("private", false);
    dialog.peer.id = PeerId::user(8).unwrap();
    let mut catalog = Catalog::default();
    catalog.insert(8, dialog);
    let store = Store {
        db: db.clone(),
        account: archive.account_id(),
    };
    let config = Config::from_map(std::iter::empty::<(&str, &str)>()).unwrap();
    let scope = config.for_account(1).unwrap();
    let report = run_filter_sweep(&archive, store, scope, catalog, 8, None)
        .await
        .unwrap();
    assert_eq!((report.completed, report.messages), (vec![8], 1));
    let count = async |sql| people::count(&db, sql).await;
    // The chat row of the same transaction keeps the deletion.
    let chats = count("SELECT count(*) FROM chats WHERE account_deleted_at IS NOT NULL").await;
    let users = count("SELECT count(*) FROM users WHERE account_deleted_at IS NOT NULL").await;
    assert_eq!((chats, users), (1, 0));
}

#[tokio::test]
async fn a_failed_row_of_a_deleted_account_costs_no_message() {
    let refuse =
        "CREATE TRIGGER no_user BEFORE INSERT ON users WHEN NEW.account_deleted_at IS NOT NULL
        BEGIN SELECT RAISE(ABORT,'synthetic'); END";
    a_failed_row_of_a_deleted_account(people::sqlite().await, refuse).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_failed_row_of_a_deleted_account_costs_no_message_on_postgres() {
    let (_cluster, db) = people::postgres().await;
    let refuse = "CREATE FUNCTION no_user() RETURNS trigger LANGUAGE plpgsql
        AS 'BEGIN RAISE EXCEPTION ''synthetic''; END';
        CREATE TRIGGER no_user BEFORE INSERT ON users FOR EACH ROW
        WHEN (NEW.account_deleted_at IS NOT NULL) EXECUTE FUNCTION no_user()";
    a_failed_row_of_a_deleted_account(db, refuse).await;
}

// A link preview's photo carries no MIME type, as in 9.x. The YouTube
// cleanup deletes only preview rows with one, the video files.
#[tokio::test]
async fn a_youtube_preview_photo_survives_the_video_cleanup() {
    let root = tempfile::tempdir().unwrap();
    let media_root = root.path().join("media");
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), media_root.clone(), OWNER, 1, "A")
        .await
        .unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    // Message 9 replays a 9.x row, which kept the MIME type empty.
    sqlx::raw_sql(
        "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
             VALUES(1,-1000000000007,'legacy','group',0);
         INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
             VALUES(1,-1000000000007,9,'1970-01-01 00:00:51.000000','item 9',0,0);
         INSERT INTO media(account_id,chat_id,message_id,id,type,telegram_file_id,downloaded)
             VALUES(1,-1000000000007,9,'-1000000000007_9_webpage','webpage','31',0);",
    )
    .execute(pool)
    .await
    .unwrap();
    let preview = |id: i32, photo: i64| {
        let mut m = raw(id);
        let mut media = webpage("https://www.youtube.com/watch?v=x", "Clip", None);
        let e::MessageMedia::WebPage(w) = &mut media else {
            unreachable!()
        };
        let e::WebPage::Page(page) = &mut w.webpage else {
            unreachable!()
        };
        page.photo = Some(
            t::Photo {
                id: photo,
                has_stickers: false,
                access_hash: 0,
                file_reference: vec![],
                date: 0,
                dc_id: 1,
                video_sizes: None,
                sizes: vec![
                    t::PhotoSize {
                        r#type: "x".into(),
                        w: 4,
                        h: 3,
                        size: 3,
                    }
                    .into(),
                ],
            }
            .into(),
        );
        m.media = Some(media);
        e::Message::from(m)
    };
    let cfg = Config::from_map([("DOWNLOAD_YOUTUBE_VIDEOS", "false")]).unwrap();
    let mut sweep = client(
        scripted(vec![preview(8, 30), preview(9, 31)]),
        &db,
        archive.account_id(),
        &cfg,
    );
    assert_eq!(sweep.run(&archive).await.unwrap().downloads, 2);
    let policy = ta_media_db::CleanupPolicy {
        youtube_videos_delete_existing: true,
        ..Default::default()
    };
    let report = ta_media_db::cleanup_youtube_videos(
        &db,
        &media_root,
        i64::from(archive.account_id()),
        &policy,
    )
    .await
    .unwrap();
    assert_eq!(report.deleted_records, 0);
    let rows: Vec<(i64, Option<String>, String)> = sqlx::query_as(
        "SELECT message_id,mime_type,file_path FROM media WHERE type='webpage' ORDER BY message_id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| (r.0, r.1.as_deref()))
            .collect::<Vec<_>>(),
        [(8, None), (9, None)]
    );
    for (_, _, path) in rows {
        // The name keeps the .jpg the type gives a preview photo.
        assert!(path.ends_with(".jpg"), "{path}");
        assert_eq!(std::fs::read(path).unwrap(), b"abc");
    }
}

// A photo has no MIME type, as in 9.x: it reads one only from a document.
#[tokio::test]
async fn a_photo_is_archived_without_a_mime_type() {
    let root = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), root.path().join("media"), OWNER, 1, "A")
        .await
        .unwrap();
    let mut m = raw(8);
    m.media = Some(
        t::MessageMediaPhoto {
            spoiler: false,
            live_photo: false,
            ttl_seconds: None,
            video: None,
            photo: Some(
                t::Photo {
                    id: 30,
                    has_stickers: false,
                    access_hash: 0,
                    file_reference: vec![],
                    date: 0,
                    dc_id: 1,
                    video_sizes: None,
                    sizes: vec![
                        t::PhotoSize {
                            r#type: "x".into(),
                            w: 4,
                            h: 3,
                            size: 3,
                        }
                        .into(),
                    ],
                }
                .into(),
            ),
        }
        .into(),
    );
    let cfg = Config::from_map(std::iter::empty::<(&str, &str)>()).unwrap();
    let mut sweep = client(scripted(vec![m.into()]), &db, archive.account_id(), &cfg);
    assert_eq!(sweep.run(&archive).await.unwrap().downloads, 1);
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let row: (String, Option<String>, String) =
        sqlx::query_as("SELECT type,mime_type,file_path FROM media WHERE message_id=8")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!((row.0.as_str(), row.1.as_deref()), ("photo", None));
    assert!(row.2.ends_with("30.jpg"), "{}", row.2);
}

// 9.x asks Telegram for its own thumbnail only for a video, an animation or
// a round video (telegram_backup.py:293), never for a document or a link
// preview's video.
#[test]
fn only_videos_carry_telegrams_thumbnail() {
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "")]).unwrap();
    let with = |attrs: Vec<e::DocumentAttribute>| {
        let e::MessageMedia::Document(mut m) = media(12) else {
            unreachable!()
        };
        let Some(e::Document::Document(d)) = &mut m.document else {
            unreachable!()
        };
        d.mime_type = "video/mp4".into();
        d.thumbs = Some(vec![
            t::PhotoSize {
                r#type: "m".into(),
                w: 320,
                h: 180,
                size: 900,
            }
            .into(),
        ]);
        d.attributes = attrs;
        e::MessageMedia::Document(m)
    };
    let video = |round_message| -> e::DocumentAttribute {
        t::DocumentAttributeVideo {
            round_message,
            supports_streaming: false,
            nosound: false,
            duration: 1.0,
            w: 640,
            h: 360,
            preload_prefix_size: None,
            video_start_ts: None,
            video_codec: None,
        }
        .into()
    };
    for (attrs, kind) in [
        (vec![video(false)], "video"),
        (vec![video(true)], "video_note"),
        (
            vec![e::DocumentAttribute::Animated, video(false)],
            "animation",
        ),
    ] {
        let (_, file) = mapping::attachment(Some(&with(attrs)), &config.media).unwrap();
        assert_eq!(file.kind, kind);
        assert_eq!(file.thumb.unwrap().expected_bytes, Some(900), "{kind}");
    }
    let (_, file) = mapping::attachment(Some(&with(vec![])), &config.media).unwrap();
    assert_eq!(file.kind, "document");
    assert!(file.thumb.is_none());
}

// #862, as 9.15.1 `archived_sender`: a group or channel message without
// from_id comes from the chat itself, an anonymous admin or a channel post,
// outgoing or not, and takes the chat's title. A private chat keeps the peer
// for an incoming message and the owner for an outgoing one.
#[test]
fn a_shared_chat_message_without_from_id_is_sent_by_the_chat() {
    let config = Config::from_map(std::iter::empty::<(&str, &str)>()).unwrap();
    let scoped = config.for_account(1).unwrap();
    let basic = PeerId::chat(9).unwrap();
    let user = PeerId::user(5).unwrap();
    let cases = [
        (e::Peer::from(peer().id), CHAT, false, CHAT),
        (e::Peer::from(peer().id), CHAT, true, CHAT),
        (e::Peer::from(basic), -9, false, -9),
        (e::Peer::from(basic), -9, true, -9),
        (e::Peer::from(user), 5, false, 5),
        (e::Peer::from(user), 5, true, OWNER),
    ];
    let names = Names::from([
        (CHAT, "Test Group".to_owned()),
        (-9, "Basic Group".to_owned()),
        (5, "Sample".to_owned()),
        (OWNER, "Owner".to_owned()),
    ]);
    for (wire, chat, out, sender) in cases {
        let mut m = raw(3);
        m.peer_id = wire;
        m.from_id = None;
        m.out = out;
        m.post_author = Some("Admin Title".into());
        let (mapped, meta) = mapping::map_history(m.into(), &names, &scoped, OWNER, chat)
            .unwrap()
            .unwrap();
        assert_eq!(mapped.message.sender.id, sender, "{chat} out={out}");
        assert_eq!(mapped.message.sender.first_name, names[&sender]);
        assert_eq!(meta.raw["post_author"], "Admin Title");
    }
}

#[test]
fn capture_reports_only_filter_counts_on_each_run() {
    const CHILD: &str = "TA_TEST_CAPTURE_NORMALIZATION";
    if std::env::var_os(CHILD).is_some() {
        let cfg = Config::from_map([("INCLUDE_CHAT_IDS", "123456789,987654321")]).unwrap();
        for _ in 0..2 {
            normalize_capture(
                &mut cfg.for_account(1).unwrap(),
                &[(-123456789, "group".into())],
            );
        }
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tests::capture_reports_only_filter_counts_on_each_run",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && !err.contains("123456789") && !err.contains("987654321"),
        "{err}"
    );
    assert_eq!(
        err.matches("auto-corrected 1").count(),
        2,
        "missing correction count: {err}"
    );
    assert_eq!(
        err.matches("not in the archive yet").count(),
        2,
        "missing unresolved count: {err}"
    );
}

fn check_third_form_warning(
    test: &str,
    settings: &[(&str, &str)],
    archived: (i64, &str),
    expected: &str,
) {
    const CHILD: &str = "TA_TEST_THIRD_FORM_WARNING";
    if std::env::var_os(CHILD).is_some() {
        // As the program does before it runs a command.
        ta_say::log_archive("INFO");
        let mut cfg = Config::from_map(settings.iter().copied()).unwrap();
        cfg.media.download_media = true;
        let (id, kind) = archived;
        for _ in 0..2 {
            let mut scope = cfg.for_account(1).unwrap();
            normalize_capture(&mut scope, &[(id, kind.to_owned())]);
            let peer = ta_config::ChatKind {
                is_channel: kind == "channel",
                is_group: kind == "group",
                ..Default::default()
            };
            assert!(scope.should_backup_chat(id, peer));
            assert!(scope.should_download_media_for_chat(id));
            assert!(!scope.priority_chat_ids.contains(&id));
        }
        return;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("tests::{test}"), "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert_eq!(
        err.matches(expected).count(),
        2,
        "missing third-form warning for {test}: {err}"
    );
    let warning = format!(" - WARNING - {expected}");
    assert_eq!(err.matches(&warning).count(), 2, "{err}");
    assert!(!err.contains("not in the archive yet"), "{err}");
    for line in err.lines() {
        // The text after time, name and level. The time may hold any digit.
        // The level stands once in a line, never again in the text.
        let text = line.splitn(4, " - ").nth(3);
        assert!(
            text.is_some_and(|text| !text.contains('7') && !text.contains("WARNING")),
            "{line}"
        );
    }
}

#[test]
fn third_form_download_warning() {
    check_third_form_warning(
        "third_form_download_warning",
        &[("CHAT_IDS", "7"), ("SKIP_MEDIA_CHAT_IDS", "-7")],
        (-1_000_000_000_007, "channel"),
        "1 entry in SKIP_MEDIA_CHAT_IDS",
    );
}

#[test]
fn third_form_priority_warning() {
    check_third_form_warning(
        "third_form_priority_warning",
        &[
            ("GLOBAL_INCLUDE_CHAT_IDS", "7"),
            ("PRIORITY_CHAT_IDS", "-7"),
        ],
        (-1_000_000_000_007, "channel"),
        "1 entry in PRIORITY_CHAT_IDS",
    );
}

#[test]
fn third_form_exclusion_warning() {
    check_third_form_warning(
        "third_form_exclusion_warning",
        &[("GROUPS_EXCLUDE_CHAT_IDS", "7,-1000000000007")],
        (-7, "group"),
        "2 entries in the exclude lists",
    );
}

fn check_two_archived_forms(test: &str, key: &str) {
    const CHILD: &str = "TA_TEST_TWO_ARCHIVED_FORMS";
    if let Ok(key) = std::env::var(CHILD) {
        let include = if key == "SKIP_MEDIA_CHAT_IDS" {
            "CHAT_IDS"
        } else {
            "GLOBAL_INCLUDE_CHAT_IDS"
        };
        let cfg = Config::from_map([
            (include, "-7"),
            (key.as_str(), "7"),
            ("DOWNLOAD_MEDIA", "true"),
        ])
        .unwrap();
        for _ in 0..2 {
            let mut scope = cfg.for_account(1).unwrap();
            normalize_capture(
                &mut scope,
                &[(-7, "group".into()), (-1_000_000_000_007, "channel".into())],
            );
            assert!(scope.should_backup_chat(
                -7,
                ta_config::ChatKind {
                    is_group: true,
                    ..Default::default()
                }
            ));
            assert!(scope.should_download_media_for_chat(-7));
        }
        return;
    }

    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("tests::{test}"), "--nocapture"])
        .env(CHILD, key)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert_eq!(
        err.lines().collect::<Vec<_>>(),
        ["Capture filters: 1 configured ID(s) not in the archive yet."; 2],
        "{key} was silent for two archived forms"
    );
}
#[test]
fn two_archived_forms_report_an_unresolved_media_skip() {
    check_two_archived_forms(
        "two_archived_forms_report_an_unresolved_media_skip",
        "SKIP_MEDIA_CHAT_IDS",
    );
}

#[test]
fn two_archived_forms_report_an_unresolved_exclusion() {
    check_two_archived_forms(
        "two_archived_forms_report_an_unresolved_exclusion",
        "GLOBAL_EXCLUDE_CHAT_IDS",
    );
}

#[path = "../../ta-db/tests/people/mod.rs"]
mod people;

/// As the gap-fill, listener and import tests do, for a sweep of the person's
/// private chat: the sender row and the chat row follow one table.
async fn people_of_a_backup(db: Database) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::from_map([("BATCH_SIZE", "50")]).unwrap();
    let archive = Archive::open(db.clone(), dir.path().into(), OWNER, 1, "A")
        .await
        .unwrap();
    let mut wrong = Vec::new();
    // A deleted dialog can also have no new message, so only the dialog tells.
    let silent = people::CASES
        .iter()
        .filter(|c| c.deleted && c.stored.is_some());
    let all = people::CASES.iter().map(|c| (c, true));
    for (case, talks) in all.chain(silent.map(|c| (c, false))) {
        people::seed(&db, 8, case.stored, case.gone).await;
        if !talks {
            let read = "INSERT INTO sync_status(account_id,chat_id,last_message_id,message_count)
                 VALUES(1,8,1,1)";
            people::run(&db, read.into()).await;
        }
        let mut bytes = vec![0; 8];
        bytes.extend(8_i64.to_bytes());
        let mut user = t::User::from_bytes(&bytes).unwrap();
        [user.first_name, user.last_name, user.username, user.phone] =
            case.sent.map(|f| f.map(str::to_owned));
        (user.min, user.deleted) = (case.min, case.deleted);
        let users = vec![e::User::User(user)];
        let id = PeerId::user(8).unwrap();
        let mut catalog = Catalog::default();
        catalog.insert(8, Dialog::entity(&id.into(), &users, &[]).unwrap());
        TelegramClient::new(
            Fake {
                sweep_target: Some(id),
                users,
                ..Default::default()
            },
            Store {
                db: db.clone(),
                account: 1,
            },
            config.for_account(1).unwrap(),
            OWNER,
            catalog,
            NonZeroUsize::new(2).unwrap(),
        )
        .run(&archive)
        .await
        .unwrap();
        let messages = people::count(&db, "SELECT count(*) FROM messages").await;
        assert_eq!(messages, i64::from(talks), "{}", case.name);
        people::check(&db, 8, case, &["users", "chats"], &mut wrong).await;
    }
    assert_eq!(wrong, Vec::<String>::new());
}

#[tokio::test]
async fn a_backup_empties_no_field_that_a_partial_user_lacks() {
    people_of_a_backup(people::sqlite().await).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_backup_empties_no_field_that_a_partial_user_lacks_on_postgres() {
    let (_cluster, db) = people::postgres().await;
    people_of_a_backup(db).await;
}

fn preview(id: i32, photo: Option<i64>, document: Option<i64>, url: &str) -> e::Message {
    let document = document.map(|id| {
        let e::MessageMedia::Document(d) = media(id) else {
            unreachable!()
        };
        let Some(e::Document::Document(mut d)) = d.document else {
            unreachable!()
        };
        d.mime_type = "video/mp4".into();
        let mut video = t::DocumentAttributeVideo::from_bytes(&[0; 20]).unwrap();
        (video.w, video.h, video.duration) = (640, 360, 9.0);
        d.attributes = vec![video.into()];
        d.into()
    });
    let mut media = webpage(url, "Clip", document);
    let e::MessageMedia::WebPage(w) = &mut media else {
        unreachable!()
    };
    let e::WebPage::Page(page) = &mut w.webpage else {
        unreachable!()
    };
    page.photo = photo.map(|id| {
        t::Photo {
            id,
            has_stickers: false,
            access_hash: 0,
            file_reference: vec![],
            date: 0,
            dc_id: 1,
            video_sizes: None,
            sizes: vec![
                t::PhotoSize {
                    r#type: "x".into(),
                    w: 4,
                    h: 2,
                    // Another size than the video, which has 3 bytes.
                    size: if page.document.is_some() { 2 } else { 3 },
                }
                .into(),
            ],
        }
        .into()
    });
    let mut m = raw(id);
    m.media = Some(media);
    m.into()
}

type Preview = (
    i64,
    String,
    Option<String>,
    i64,
    Option<i32>,
    Option<i32>,
    i32,
    String,
);
const PREVIEWS: &str =
    "SELECT message_id,telegram_file_id,mime_type,file_size,width,duration,downloaded,file_name
     FROM media WHERE type='webpage' ORDER BY message_id";

// 9.x takes the video of a link preview that also has a cover photo, and
// stores it under the photo's id (telegram_backup.py:5464-5477 through
// Telethon's `document or photo`, message_utils.py:1081-1094 and :2611-2614).
#[tokio::test]
async fn a_preview_with_a_cover_photo_and_a_video_stores_the_video() {
    let root = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), root.path().join("media"), OWNER, 1, "A")
        .await
        .unwrap();
    let cfg = Config::from_map([("DOWNLOAD_YOUTUBE_VIDEOS", "false")]).unwrap();
    let url = "https://example.invalid/clip";
    let rows = vec![
        preview(8, Some(30), Some(40), url),
        preview(9, Some(31), None, url),
        preview(10, None, Some(42), url),
        // Declined: a YouTube video, with or without a cover photo.
        preview(11, Some(33), Some(43), "https://youtu.be/sample"),
    ];
    let mut sweep = client(scripted(rows), &db, archive.account_id(), &cfg);
    assert_eq!(sweep.run(&archive).await.unwrap().downloads, 3);
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let found: Vec<Preview> = sqlx::query_as(PREVIEWS).fetch_all(pool).await.unwrap();
    let video = |message, id: &str| {
        let name = format!("{id}.mp4");
        let mime = Some("video/mp4".to_owned());
        (message, id.to_owned(), mime, 3, Some(640), Some(9), 1, name)
    };
    let photo = (9, "31".into(), None, 3, Some(4), None, 1, "31.jpg".into());
    assert_eq!(found, [video(8, "30"), photo, video(10, "42")]);
}

// A file stored under the photo's id stays as it is when the message is read
// again: the video, as 9.x stores it, and the cover photo, as a preview had it
// before its video came. As in 9.x (telegram_backup.py:5343-5371), there is no
// second download and no second row. A photo that is gone becomes the video,
// from its shared copy if there is one.
#[tokio::test]
async fn a_stored_file_of_a_covered_preview_is_not_downloaded_again() {
    for shared in [true, false] {
        covered_preview(shared).await;
    }
}

async fn covered_preview(shared: bool) {
    let root = tempfile::tempdir().unwrap();
    let media = root.path().join("media");
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), media.clone(), OWNER, 1, "A")
        .await
        .unwrap()
        .deduplicate_media(shared);
    let cfg = Config::from_map([] as [(&str, &str); 0]).unwrap();
    let url = "https://example.invalid/clip";
    let sweep = async || {
        let rows = vec![
            preview(8, Some(30), Some(40), url),
            preview(9, Some(31), Some(41), url),
        ];
        let mut client = client(scripted(rows), &db, archive.account_id(), &cfg);
        client.run(&archive).await.unwrap().downloads
    };
    assert_eq!(sweep().await, 2);
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let cover = media.join(CHAT.to_string()).join("30.jpg");
    std::fs::write(&cover, b"ab").unwrap();
    sqlx::query(
        "UPDATE media SET file_name='30.jpg',file_path=$1,file_size=2,content_hash=NULL,mime_type=NULL,
            width=4,height=2,duration=NULL WHERE message_id=8",
    )
    .bind(cover.to_str())
    .execute(pool)
    .await
    .unwrap();
    let state = async || {
        sqlx::query("DELETE FROM sync_status")
            .execute(pool)
            .await
            .unwrap();
        let rows: Vec<Preview> = sqlx::query_as(PREVIEWS).fetch_all(pool).await.unwrap();
        rows
    };
    let before = state().await;
    assert_eq!(sweep().await, 0);
    assert_eq!(state().await, before);
    assert_eq!(std::fs::read(&cover).unwrap(), b"ab");
    std::fs::remove_file(&cover).unwrap();
    // The first run stored the video. An older archive does not have it.
    std::fs::remove_file(cover.with_file_name("30.mp4")).unwrap();
    assert_eq!(sweep().await, usize::from(!shared));
    let after = state().await;
    assert_eq!(after.len(), 2);
    assert_eq!((after[0].3, &*after[0].7), (3, "30.mp4"));
    let video = std::fs::read(cover.with_file_name("30.mp4")).unwrap();
    assert_eq!(video.len(), 3);
}

// 9.x keeps a row for a photo that Telegram no longer gives
// (telegram_backup.py:5483-5491), so the viewer shows that there was one.
#[tokio::test]
async fn a_photo_that_is_gone_keeps_its_marker() {
    for (setting, value, expected) in [
        ("DOWNLOAD_MEDIA", "true", Some(None)),
        ("DOWNLOAD_MEDIA_TYPES", "video", Some(Some("filtered"))),
        ("DOWNLOAD_MEDIA", "false", None),
    ] {
        let root = tempfile::tempdir().unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let archive = Archive::open(db.clone(), root.path().join("media"), OWNER, 1, "A")
            .await
            .unwrap();
        let cfg = Config::from_map([(setting, value)]).unwrap();
        let mut m = raw(8);
        m.media = Some(
            t::MessageMediaPhoto {
                spoiler: false,
                live_photo: false,
                photo: None,
                ttl_seconds: Some(60),
                video: None,
            }
            .into(),
        );
        let mut sweep = client(scripted(vec![m.into()]), &db, archive.account_id(), &cfg);
        assert_eq!(sweep.run(&archive).await.unwrap().downloads, 0);
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        type Row = (String, i32, Option<String>, Option<String>);
        let found: Vec<Row> = sqlx::query_as(
            "SELECT type,downloaded,file_path,skip_reason FROM media WHERE message_id=8",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        let row = |skip: Option<&str>| ("photo".to_owned(), 0, None, skip.map(str::to_owned));
        assert_eq!(
            found,
            Vec::from_iter(expected.map(row)),
            "{setting}={value}"
        );
    }
}

fn not_downloaded(cause: &str) -> String {
    format!("ERROR - telegram_archive.telegram_backup - Error downloading media: {cause}")
}

/// A disk error has one line with its kind, in the sweep and in the gap fill.
/// A FloodWait has its own line, and the end of the run is reported there.
#[tokio::test]
async fn a_file_that_fails_for_another_cause_is_one_line() {
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    let full = || RpcError::File(std::io::ErrorKind::StorageFull.into());
    let cases: [(Failure, Option<&str>); 6] = [
        (full, Some("I/O error (StorageFull)")),
        (
            || RpcError::Flood {
                seconds: 900,
                premium: false,
            },
            None,
        ),
        (|| RpcError::Unauthorized, None),
        (|| RpcError::CodeExpired, None),
        (|| RpcError::Stopped, None),
        (|| RpcError::Store, None),
    ];
    for (error, cause) in cases {
        for gap in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("file");
            let source = Fake {
                save_error: Some(error),
                ..Default::default()
            };
            let log = ta_say::capture();
            if gap {
                gap_transfer(&source, peer(), 4, &file, &config.media, &path)
                    .await
                    .unwrap_err();
            } else {
                transport::transfer(&source, peer(), 4, &file, &path, &config.media, None)
                    .await
                    .unwrap_err();
            }
            let expected: Vec<_> = cause.map(not_downloaded).into_iter().collect();
            assert_eq!(log.take(), expected);
        }
    }
}

/// Each failed attempt has its line, and the last one says that it was the last.
#[tokio::test(start_paused = true)]
async fn a_download_that_is_tried_again_logs_each_failed_attempt() {
    let config = Config::from_map([
        ("DOWNLOAD_MEDIA_TYPES", "document"),
        ("DOWNLOAD_TIMEOUT_SECONDS", "10"),
    ])
    .unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    let short = "WARNING - telegram_archive.telegram_backup - Media download stopped early on all 3 attempt(s); leaving it for a future backup run";
    let late = "ERROR - telegram_archive.telegram_backup - Media download timed out after 10s on attempt 3/3; giving up for this run (absorbed FloodWait sleeps count toward DOWNLOAD_TIMEOUT_SECONDS \u{2014} consider raising it on flood-heavy accounts)";
    for (source, expected, last) in [
        (
            Fake {
                short: usize::MAX,
                ..Default::default()
            },
            "Media download stopped early",
            short,
        ),
        (
            Fake {
                truncated: true,
                ..Default::default()
            },
            "Media download stopped early",
            short,
        ),
        (
            Fake {
                slow: usize::MAX,
                ..Default::default()
            },
            "Media download timed out after 10s",
            late,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let source = Fake {
            policy: Some(policy("MEDIA_REFRESH_MAX_ATTEMPTS", Some("3"))),
            ..source
        };
        let log = ta_say::capture();
        transport::transfer(&source, peer(), 4, &file, &path, &config.media, None)
            .await
            .unwrap_err();
        let line = |n| {
            format!(
                "WARNING - telegram_archive.telegram_backup - {expected} (attempt {n}/3); retrying"
            )
        };
        let cause = if last == late {
            "I/O error (TimedOut)".into()
        } else {
            reason(&RpcError::Short)
        };
        assert_eq!(
            log.take(),
            [line(1), line(2), last.into(), not_downloaded(&cause)]
        );
    }
}

/// A new reference, or the old one again, and the end with its cause.
#[tokio::test(start_paused = true)]
async fn a_download_with_an_expired_reference_logs_each_refresh() {
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    let (_, file) = mapping::attachment(Some(&media(12)), &config.media).unwrap();
    for (refresh_empty, outcome) in [
        (
            false,
            "Refreshed media reference after a transient error (attempt 1/2); retrying",
        ),
        (
            true,
            "Could not refresh media reference (attempt 1/2); retrying anyway",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = Fake {
            expired: usize::MAX,
            refresh: Some(12),
            refresh_empty,
            policy: Some(policy("MEDIA_REFRESH_MAX_ATTEMPTS", Some("2"))),
            ..Default::default()
        };
        let path = dir.path().join("file");
        let log = ta_say::capture();
        transport::transfer(&source, peer(), 4, &file, &path, &config.media, None)
            .await
            .unwrap_err();
        assert_eq!(
            log.take(),
            [
                format!("INFO - telegram_archive.telegram_backup - {outcome}"),
                format!(
                    "WARNING - telegram_archive.telegram_backup - Media still unavailable after 2 attempt(s) ({}); leaving it for a future backup run",
                    reason(&RpcError::RefreshFile)
                ),
                not_downloaded(&reason(&RpcError::RefreshFile)),
            ]
        );
    }
}

// Two accounts back up the same group. Only the second one's pages carry the
// person's name, and that fills the shared `users` row. What the first one
// stores before and after it names nobody.
async fn stored_texts_name_only_whom_the_page_names(db: Database, root: &Path) {
    let plain = Archive::open(db.clone(), root.join("plain"), 611, 11, "plain")
        .await
        .unwrap();
    let named = Archive::open(db.clone(), root.join("named"), 612, 12, "named")
        .await
        .unwrap();
    let person = {
        let mut bytes = Vec::new();
        bytes.extend((2i32 | 4).to_bytes());
        bytes.extend(0i32.to_bytes());
        bytes.extend(8i64.to_bytes());
        bytes.extend("Known".to_string().to_bytes());
        bytes.extend("Person".to_string().to_bytes());
        e::User::User(t::User::from_bytes(&bytes).unwrap())
    };
    let rows = |first: i32| {
        let service = |id, action| {
            e::Message::Service(t::MessageService {
                out: false,
                mentioned: false,
                media_unread: false,
                reactions_are_possible: false,
                silent: false,
                post: false,
                legacy: false,
                id,
                from_id: Some(PeerId::user(9).unwrap().into()),
                peer_id: peer().id.into(),
                saved_peer_id: None,
                reply_to: None,
                date: 51,
                action,
                reactions: None,
                ttl_period: None,
            })
        };
        let mut forward = raw(first + 1);
        forward.from_id = Some(PeerId::user(9).unwrap().into());
        let mut header = t::MessageFwdHeader::from_bytes(&[0; 8]).unwrap();
        header.from_id = Some(PeerId::user(8).unwrap().into());
        forward.fwd_from = Some(header.into());
        vec![
            raw(first).into(),
            forward.into(),
            service(
                first + 2,
                t::MessageActionChatAddUser { users: vec![8] }.into(),
            ),
            service(
                first + 3,
                t::MessageActionChatDeleteUser { user_id: 8 }.into(),
            ),
        ]
    };
    let config = Config::from_map([("BATCH_SIZE", "2")]).unwrap();
    for (archive, first, people) in [
        (&plain, 101, vec![]),
        (&named, 101, vec![person]),
        (&plain, 111, vec![]),
    ] {
        let source = Fake {
            people: Some(people),
            ..scripted(rows(first))
        };
        let mut client = client(source, &db, archive.account_id(), &config);
        assert_eq!(client.run(archive).await.unwrap().messages, 4);
    }

    type Row = (i64, Option<String>, Option<String>, Option<String>);
    const ROWS: &str = "SELECT id,sender_name,text,raw_data FROM messages
        WHERE account_id=$1 ORDER BY id";
    const SHARED: &str = "SELECT first_name FROM users WHERE id=8";
    let stored = async |archive: &Archive| {
        let account = archive.account_id();
        macro_rules! read {
            ($p:expr) => {
                (
                    sqlx::query_as(ROWS)
                        .bind(account)
                        .fetch_all($p)
                        .await
                        .unwrap(),
                    sqlx::query_scalar(SHARED).fetch_one($p).await.unwrap(),
                )
            };
        }
        let (rows, shared): (Vec<Row>, String) = match &db {
            Database::Sqlite(p) => read!(p),
            Database::Postgres(p) => read!(p),
        };
        assert_eq!(shared, "Known");
        rows.into_iter()
            .map(|(id, sender, text, raw)| {
                let raw: serde_json::Value =
                    serde_json::from_str(raw.as_deref().unwrap_or("{}")).unwrap();
                let forward = raw["forward_from_name"].as_str().map(str::to_owned);
                let sender = sender.filter(|s| !s.is_empty());
                assert_eq!(raw.to_string().contains("Known"), forward.is_some());
                (id, sender, text.unwrap_or_default(), forward)
            })
            .collect::<Vec<_>>()
    };
    let name = || Some("Known Person".to_owned());
    assert_eq!(
        stored(&named).await,
        [
            (101, name(), "item 101".into(), None),
            (102, None, "item 102".into(), name()),
            (
                103,
                None,
                "Known Person was added to the group".into(),
                None
            ),
            (
                104,
                None,
                "Known Person was removed from the group".into(),
                None
            ),
        ]
    );
    let expected = [101, 111].map(|first| {
        [
            (first, None, format!("item {first}"), None),
            (first + 1, None, format!("item {}", first + 1), None),
            (
                first + 2,
                None,
                "Someone was added to the group".into(),
                None,
            ),
            (
                first + 3,
                None,
                "Someone was removed from the group".into(),
                None,
            ),
        ]
    });
    assert_eq!(stored(&plain).await, expected.concat());
}

#[tokio::test]
async fn sqlite_stored_texts_name_only_whom_the_page_names() {
    let root = tempfile::tempdir().unwrap();
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    stored_texts_name_only_whom_the_page_names(db, root.path()).await;
}
