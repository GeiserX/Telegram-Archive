// SPDX-License-Identifier: GPL-3.0-or-later
//! Offline version 1 transport. No account credentials or network client.
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
    process::ExitCode,
};
use ta_backup::{
    Archive, Client, Document, Error, Folder, Formatting, ForumTopic, HistoryMetadata, Message,
    Result, SenderProfile, SharedDialog, SharedKind, Update, User,
};
use ta_db::Database;

#[derive(Deserialize)]
struct Fixture {
    version: u32,
    owner: i64,
    peer: i64,
    dialog: Option<Dialog>,
    #[serde(default)]
    senders: Vec<Sender>,
    history: Vec<Record>,
    steps: Vec<Step>,
}
#[derive(Deserialize)]
struct Dialog {
    kind: DialogKind,
    title: String,
    username: Option<String>,
    participants_count: Option<i32>,
    topic: Option<Topic>,
}
#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum DialogKind {
    Group,
    Supergroup,
    Channel,
}

#[derive(Deserialize)]
struct Topic {
    id: i64,
    title: String,
    date: DateTime<Utc>,
    icon_color: i32,
    #[serde(default)]
    pinned: bool,
}

#[derive(Deserialize)]
struct Sender {
    id: i64,
    first_name: String,
    last_name: Option<String>,
    username: Option<String>,
    #[serde(default)]
    bot: bool,
}

#[derive(Deserialize)]
struct Step {
    owner: Option<i64>,
    account: Option<u32>,
    now: DateTime<Utc>,
    through: Option<i64>,
    interrupt_after: Option<i64>,
    updates: Option<Vec<Event>>,
}
#[derive(Deserialize)]
struct Record {
    id: i64,
    date: DateTime<Utc>,
    text: String,
    #[serde(default)]
    out: bool,
    /// An anonymous group admin: no from_id, so the group is the sender (#862).
    #[serde(default)]
    anonymous: bool,
    post_author: Option<String>,
    sender: Option<i64>,
    edit_date: Option<DateTime<Utc>>,
    reply_to: Option<i64>,
    reply_to_top_id: Option<i64>,
    #[serde(default)]
    forum_topic: bool,
    document: Option<Attachment>,
    grouped_id: Option<i64>,
    entities: Option<Value>,
    blocks: Option<Value>,
}
#[derive(Deserialize)]
struct Attachment {
    id: i64,
    name: String,
    hex: String,
    #[serde(default)]
    short_once: bool,
}
#[derive(Deserialize)]
struct EditRecord {
    id: i64,
    text: String,
    edit_date: DateTime<Utc>,
    document: Option<Attachment>,
    entities: Option<Value>,
    blocks: Option<Value>,
}
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Event {
    New { id: i64 },
    Edit(Box<EditRecord>),
    Delete { id: i64 },
    Reaction { id: i64, emoji: String, count: i32 },
}

struct Replay {
    observed_at: chrono::NaiveDateTime,
    peer: User,
    owner: User,
    default_sender: Option<User>,
    dialog: Option<Dialog>,
    senders: HashMap<i64, Sender>,
    metadata: Option<HistoryMetadata>,
    history: Vec<Record>,
    with_reactions: HashSet<i64>,
    formatting: Formatting,
    files: HashMap<(i64, i64), (Vec<u8>, bool)>,
    attempted: HashSet<i64>,
    through: Option<i64>,
    offset: usize,
    interrupt_after: Option<i64>,
    interrupted: bool,
    trace: Vec<Value>,
}

impl Replay {
    fn new(fixture: Fixture, step: &Step) -> Result<Self> {
        if !fixture
            .history
            .windows(2)
            .all(|pair| pair[0].id < pair[1].id)
        {
            return Err(Error::Invalid);
        }
        let owner = User {
            id: fixture.owner,
            first_name: "Owner".into(),
        };
        // Match the capture transport: dialog IDs are marked, user IDs
        // remain positive, and a broadcast without from_id sends as itself.
        let bare = fixture.peer;
        if bare <= 0 {
            return Err(Error::Invalid);
        }
        let wire = match fixture.dialog.as_ref().map(|d| d.kind) {
            None => json!({"_": "PeerUser", "user_id": bare}),
            Some(DialogKind::Group) => json!({"_": "PeerChat", "chat_id": bare}),
            Some(DialogKind::Supergroup | DialogKind::Channel) => {
                json!({"_": "PeerChannel", "channel_id": bare})
            }
        };
        let peer = User {
            id: ta_messages::marked_peer_id(&wire).ok_or(Error::Invalid)?,
            first_name: if fixture.dialog.is_none() {
                "Peer".into()
            } else {
                String::new()
            },
        };
        let default_sender = match &fixture.dialog {
            None => Some(peer.clone()),
            Some(Dialog {
                kind: DialogKind::Channel,
                title,
                ..
            }) => Some(User {
                id: peer.id,
                first_name: title.clone(),
            }),
            Some(_) => None,
        };
        let senders = fixture
            .senders
            .into_iter()
            .map(|sender| (sender.id, sender))
            .collect();
        Ok(Self {
            owner,
            peer,
            default_sender,
            senders,
            dialog: fixture.dialog,
            metadata: None,
            history: fixture.history,
            with_reactions: HashSet::new(),
            formatting: Formatting::default(),
            files: HashMap::new(),
            attempted: HashSet::new(),
            observed_at: step.now.naive_utc(),
            through: step.through,
            offset: 0,
            interrupt_after: step.interrupt_after,
            interrupted: false,
            trace: Vec::new(),
        })
    }

    fn message(&mut self, id: i64, edit: Option<&EditRecord>) -> Result<Message> {
        let item = self
            .history
            .binary_search_by_key(&id, |item| item.id)
            .ok()
            .map(|i| &self.history[i])
            .ok_or(Error::Invalid)?;
        let (text, edited, document, entities, blocks) = match edit {
            Some(EditRecord {
                text,
                edit_date,
                document,
                entities,
                blocks,
                ..
            }) => (
                text,
                Some(*edit_date),
                document.as_ref().or(item.document.as_ref()),
                entities.as_ref().or(item.entities.as_ref()),
                blocks.as_ref().or(item.blocks.as_ref()),
            ),
            None => (
                &item.text,
                item.edit_date,
                item.document.as_ref(),
                item.entities.as_ref(),
                item.blocks.as_ref(),
            ),
        };
        let wire = json!({
            "message": text, "entities": entities,
            "rich_message": blocks.filter(|b| b.as_array().is_some_and(|items| !items.is_empty()))
                .map(|items| json!({"_":"RichMessage", "blocks":items})),
            "reply_to": item.reply_to.map(|id| json!({
                "reply_to_msg_id": id, "reply_to_top_id": item.reply_to_top_id,
                "forum_topic": item.forum_topic
            })),
        });
        self.formatting = Formatting {
            grouped_id: item.grouped_id,
            entities: ta_messages::message_entities(&wire).unwrap_or_default(),
            rich_message: ta_messages::message_rich_payload(&wire),
        };
        let document = if let Some(doc) = document {
            let bytes = hex::decode(doc.hex.split_ascii_whitespace().collect::<String>())
                .map_err(|_| Error::Invalid)?;
            let size = bytes.len() as u64;
            self.files.insert((id, doc.id), (bytes, doc.short_once));
            Some(Document {
                id: doc.id,
                name: doc.name.clone(),
                size,
                mime_type: "application/octet-stream".into(),
            })
        } else {
            None
        };
        let (sender, profile) = if item.anonymous {
            // Match the capture transport: a group message without from_id
            // comes from the group, under its title, also when outgoing.
            let title = self.dialog.as_ref().ok_or(Error::Invalid)?.title.clone();
            (
                User {
                    id: self.peer.id,
                    first_name: title,
                },
                None,
            )
        } else if item.out {
            (
                self.owner.clone(),
                Some(SenderProfile {
                    first: Some(self.owner.first_name.clone()),
                    ..Default::default()
                }),
            )
        } else if let Some(sender) = &self.default_sender {
            (sender.clone(), None)
        } else {
            let s = self
                .senders
                .get(&item.sender.ok_or(Error::Invalid)?)
                .ok_or(Error::Invalid)?;
            let display = ta_messages::sender_display_name(&json!({
                "first_name": s.first_name, "last_name": s.last_name, "username": s.username
            }))
            .unwrap_or_default();
            (
                User {
                    id: s.id,
                    first_name: display,
                },
                Some(SenderProfile {
                    first: Some(s.first_name.clone()),
                    last: s.last_name.clone(),
                    username: s.username.clone(),
                    bot: s.bot,
                    ..Default::default()
                }),
            )
        };
        // The owner can also be the private peer. Sender identity alone
        // cannot distinguish incoming from outgoing in that case.
        self.metadata =
            (self.dialog.is_some() || sender.id == self.owner.id && !item.out).then(|| {
                let mut raw = self.formatting.raw();
                // The capture transport keeps the signature after the formatting keys.
                if let Some(author) = item.post_author.as_deref().filter(|a| !a.is_empty()) {
                    raw["post_author"] = author.into();
                }
                HistoryMetadata {
                    raw,
                    sender: profile.or_else(|| {
                        self.dialog.is_none().then(|| SenderProfile {
                            first: Some(sender.first_name.clone()),
                            ..Default::default()
                        })
                    }),
                    outgoing: item.out,
                    top: ta_messages::extract_topic_id(&wire),
                    ..Default::default()
                }
            });
        Ok(Message {
            id,
            date: item.date.naive_utc(),
            sender,
            text: ta_messages::message_plain_text(&wire),
            edit_date: edited.map(|t| t.naive_utc()),
            reply_to: item.reply_to,
            document,
            reactions: self.with_reactions.contains(&id).then(Vec::new),
        })
    }

    fn update(&mut self, event: Event) -> Result<Update> {
        Ok(match event {
            Event::New { id } => Update::New(self.message(id, None)?),
            Event::Edit(edit) => Update::Edit(self.message(edit.id, Some(&edit))?),
            Event::Delete { id } => Update::Delete(id),
            Event::Reaction { id, emoji, count } => Update::Reactions(id, vec![(emoji, count)]),
        })
    }
}

impl Client for Replay {
    fn history_observed_at(&self) -> chrono::NaiveDateTime {
        self.observed_at
    }
    fn shared_dialog(&self, peer: i64) -> Option<SharedDialog<'_>> {
        let d = self.dialog.as_ref().filter(|_| peer == self.peer.id)?;
        Some(SharedDialog {
            kind: match d.kind {
                DialogKind::Group | DialogKind::Supergroup => SharedKind::Group,
                DialogKind::Channel => SharedKind::Channel,
            },
            title: &d.title,
            username: d.username.as_deref(),
            participants: d.participants_count,
            forum: d.topic.is_some(),
        })
    }
    async fn topics(&mut self, peer: i64) -> Result<Vec<ForumTopic>> {
        let t = self
            .dialog
            .as_ref()
            .filter(|_| peer == self.peer.id)
            .and_then(|d| d.topic.as_ref())
            .ok_or(Error::Invalid)?;
        // The fixture returns one complete page from the initial cursor.
        self.trace.push(json!(["topics", peer, 0, 0, 100]));
        Ok(vec![ForumTopic {
            id: t.id,
            title: t.title.clone(),
            date: t.date.naive_utc(),
            icon_color: t.icon_color,
            icon_emoji_id: None,
            icon_emoji: None,
            closed: false,
            pinned: t.pinned,
            hidden: false,
        }])
    }
    fn take_metadata(&mut self) -> Option<HistoryMetadata> {
        self.metadata.take()
    }
    fn formatting(&self, _: &Message) -> Formatting {
        self.formatting.clone()
    }
    async fn dialogs(&mut self, archived: bool) -> Result<Vec<User>> {
        self.trace.push(json!(["dialogs", u8::from(archived)]));
        Ok(if archived {
            vec![]
        } else {
            vec![self.peer.clone()]
        })
    }
    async fn history(&mut self, peer: i64, after: i64) -> Result<()> {
        self.trace.push(json!(["history", peer, after, true]));
        self.offset = self.history.partition_point(|m| m.id <= after);
        Ok(())
    }
    async fn next_message(&mut self) -> Result<Option<Message>> {
        if self.interrupted {
            return Err(Error::Interrupted);
        }
        let Some(message) = self.history.get(self.offset) else {
            return Ok(None);
        };
        if message.id > self.through.ok_or(Error::Invalid)? {
            return Ok(None);
        }
        self.offset += 1;
        self.interrupted = Some(message.id) == self.interrupt_after;
        self.message(message.id, None).map(Some)
    }
    async fn download(&mut self, _: i64, id: i64, doc: &Document) -> Result<Vec<u8>> {
        let (bytes, short) = self.files.get(&(id, doc.id)).ok_or(Error::Invalid)?;
        let mut data = bytes.clone();
        if self.attempted.insert(doc.id) && *short {
            data.pop();
        }
        self.trace.push(json!(["download", id, doc.id, data.len()]));
        Ok(data)
    }
    async fn pinned(&mut self, peer: i64, limit: usize) -> Result<Vec<i64>> {
        self.trace.push(json!(["pinned", peer, limit]));
        Ok(vec![])
    }
    async fn folders(&mut self) -> Result<Vec<Folder>> {
        self.trace.push(json!(["folders"]));
        Ok(vec![])
    }
}

// Match create_all on an empty SQLite file. The production migration API
// additionally creates an Alembic stamp, which ORM-only archives do not have.
async fn provision(db: &Database) -> Result<()> {
    let Database::Sqlite(pool) = db else {
        return db.migrate().await.map_err(|_| Error::Database);
    };
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let tables: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_schema WHERE type='table'")
        .fetch_one(&mut *tx)
        .await?;
    if tables == 0 {
        for sql in [
            include_str!("../../../ta-db/sql/sqlite_core.sql"),
            include_str!("../../../ta-db/sql/sqlite_history.sql"),
            include_str!("../../../ta-db/sql/indexes.sql"),
            include_str!("../../../ta-db/sql/sqlite_messages_fts.sql"),
            include_str!("../../../ta-db/sql/sqlite_transcripts_fts.sql"),
        ] {
            sqlx::raw_sql(sql).execute(&mut *tx).await?;
        }
    }
    tx.commit().await?;
    Ok(())
}

async fn replay(
    db: &Database,
    root: &Path,
    mut fixture: Fixture,
    index: usize,
) -> Result<Vec<Value>> {
    provision(db).await?;
    let step = fixture.steps.swap_remove(index);
    let now = step.now.naive_utc();
    fixture.owner = step.owner.unwrap_or(fixture.owner);
    let archive = Archive::open(
        db.clone(),
        root.join("backup/media"),
        fixture.owner,
        step.account.unwrap_or(1),
        "Replay",
    )
    .await?;
    let mut client = Replay::new(fixture, &step)?;
    if let Some(updates) = step.updates {
        let peer = client.peer.clone();
        let mut listener = archive.listener();
        for event in updates {
            let update = client.update(event)?;
            listener.dispatch(&mut client, &peer, update, now).await?;
        }
        listener.flush(now).await?;
    } else {
        // V1 records omit the reactions object. As in Python's _commit_batch,
        // only submit an implicit clear for messages with stored reaction rows.
        // Replay has a single writer, so one probe covers the whole step.
        const STORED: &str =
            "SELECT DISTINCT message_id FROM reactions WHERE account_id=$1 AND chat_id=$2";
        let ids: Vec<i64> = match db {
            Database::Sqlite(pool) => {
                sqlx::query_scalar(STORED)
                    .bind(archive.account_id())
                    .bind(client.peer.id)
                    .fetch_all(pool)
                    .await?
            }
            Database::Postgres(pool) => {
                sqlx::query_scalar(STORED)
                    .bind(archive.account_id())
                    .bind(client.peer.id)
                    .fetch_all(pool)
                    .await?
            }
        };
        client.with_reactions.extend(ids);
        match archive
            .sweep_with_clock(&mut client, now, 2.try_into().unwrap(), || now)
            .await
        {
            Ok(()) if step.interrupt_after.is_some() => return Err(Error::Invalid),
            Err(Error::Interrupted) if client.interrupted => {}
            other => other?,
        }
    }
    Ok(client.trace)
}

async fn run() -> Result<Vec<Value>> {
    let (mut path, mut step, mut root) = (None, None, None);
    let mut socket = None;
    let mut args = env::args_os().skip(1);
    while let Some(key) = args.next() {
        let value = args.next().ok_or(Error::Invalid)?;
        match key.to_str() {
            Some("--fixture") => path = Some(PathBuf::from(value)),
            Some("--step") => step = value.to_str().and_then(|s| s.parse::<usize>().ok()),
            Some("--pg-socket") => socket = Some(PathBuf::from(value)),
            Some("--root") => root = Some(PathBuf::from(value)),
            _ => return Err(Error::Invalid),
        }
    }
    let index = step.ok_or(Error::Invalid)?;
    let fixture: Fixture = serde_json::from_slice(&fs::read(path.ok_or(Error::Invalid)?)?)
        .map_err(|_| Error::Invalid)?;
    if fixture.version != 1 || index >= fixture.steps.len() {
        return Err(Error::Invalid);
    }
    let root = root.ok_or(Error::Invalid)?;
    fs::create_dir_all(root.join("session"))?;
    fs::create_dir_all(root.join("backup/media"))?;
    let db = if let Some(socket) = socket {
        if !socket.is_absolute()
            || socket != root.parent().ok_or(Error::Invalid)?.join("socket")
            || root.file_name().is_none_or(|name| name != "candidate")
        {
            return Err(Error::Invalid);
        }
        let options = sqlx::postgres::PgConnectOptions::new()
            .socket(socket)
            .port(5432)
            .username("synthetic")
            .database("candidate")
            .ssl_mode(sqlx::postgres::PgSslMode::Disable);
        Database::Postgres(sqlx::PgPool::connect_with(options).await?)
    } else {
        let path = root.join("archive.sqlite");
        let url = path
            .to_str()
            .ok_or(Error::Invalid)?
            .replace('%', "%25")
            .replace('?', "%3F");
        Database::connect(&format!("sqlite:///{url}"))
            .await
            .map_err(|_| Error::Database)?
    };
    let result = replay(&db, &root, fixture, index).await;
    db.close().await;
    result
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(trace) => {
            println!("{}", Value::Array(trace));
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transport(dialog: Value, sender: Option<i64>) -> Replay {
        let mut fixture: Fixture = serde_json::from_value(json!({
            "version": 1, "owner": 10, "peer": 20, "dialog": dialog,
            "senders": [{"id": 20, "first_name": "Member"}],
            "history": [
                {"id": 1, "date": "2025-07-01T09:00:00Z", "text": "First", "sender": sender},
                {"id": 2, "date": "2025-07-01T09:01:00Z", "text": "Reply", "out": true, "reply_to": 1}
            ],
            "steps": [{"now": "2025-07-01T10:00:00Z", "through": 2}]
        })).unwrap();
        let step = fixture.steps.pop().unwrap();
        Replay::new(fixture, &step).unwrap()
    }

    #[test]
    fn group_and_member_share_only_the_bare_id() {
        for (kind, id) in [("group", -20), ("supergroup", -1_000_000_000_020)] {
            let mut client = transport(json!({"kind": kind, "title": "Team"}), Some(20));
            assert_eq!(client.peer.id, id);
            let member = client.message(1, None).unwrap().sender;
            assert_eq!(member.id, 20);
            assert_eq!(member.first_name, "Member");
            let reply = client.message(2, None).unwrap();
            assert_eq!(reply.sender, client.owner);
            assert_eq!(reply.reply_to, Some(1));
        }
    }

    #[test]
    fn only_broadcast_posts_can_omit_a_shared_dialog_sender() {
        let mut client = transport(json!({"kind": "channel", "title": "News"}), None);
        let post = client.message(1, None).unwrap();
        assert_eq!(post.sender.id, -1_000_000_000_020);
        assert_eq!(post.sender.first_name, "News");
        for sender in [None, Some(30)] {
            let mut client = transport(json!({"kind": "supergroup", "title": "Team"}), sender);
            assert!(matches!(client.message(1, None), Err(Error::Invalid)));
        }
    }

    #[tokio::test]
    async fn live_shared_messages_keep_profiles_separate_from_display_names() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        provision(&db).await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let root = tempfile::tempdir().unwrap();
        let archive = Archive::open(db.clone(), root.path().into(), 10, 1, "Test")
            .await
            .unwrap();
        let mut listener = archive.listener();
        let mut group = transport(json!({"kind":"group","title":"Team"}), Some(20));
        let member = group.senders.get_mut(&20).unwrap();
        member.last_name = Some("Example".into());
        member.bot = true;
        let channel = transport(json!({"kind":"channel","title":"News"}), None);
        for mut client in [group, channel] {
            let peer = client.peer.clone();
            let message = client.message(1, None).unwrap();
            let now = message.date;
            listener
                .dispatch(&mut client, &peer, Update::New(message), now)
                .await
                .unwrap();
        }
        let profiles: Vec<(i64, String, String, i32)> =
            sqlx::query_as("SELECT id,first_name,last_name,is_bot FROM users")
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(profiles, [(20, "Member".into(), "Example".into(), 1)]);
        let messages: Vec<(String, String, i64, String)> = sqlx::query_as(
            "SELECT c.type,c.title,m.sender_id,m.sender_name FROM chats c JOIN messages m
             ON c.account_id=m.account_id AND c.id=m.chat_id ORDER BY c.id",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(
            messages,
            [
                (
                    "channel".into(),
                    "News".into(),
                    -1_000_000_000_020,
                    "News".into()
                ),
                ("group".into(), "Team".into(), 20, "Member Example".into()),
            ]
        );
    }
}

#[cfg(test)]
mod replay_record_tests {
    use super::*;
    #[tokio::test]
    async fn replay_statistics_use_the_step_clock() {
        let fixture: Fixture = serde_json::from_str(include_str!(
            "../../../../parity/backup/fixtures/shared_document.json"
        ))
        .unwrap();
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let root = tempfile::tempdir().unwrap();
        replay(&db, root.path(), fixture, 0).await.unwrap();
        let Database::Sqlite(pool) = db else {
            unreachable!()
        };
        let stamp: String =
            sqlx::query_scalar("SELECT value FROM metadata WHERE key='stats_calculated_at'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stamp, "2025-08-01T09:01:00");
    }

    #[tokio::test]
    async fn private_owner_and_reused_document_keep_their_record_flags() {
        let mut fixture: Fixture = serde_json::from_str(include_str!(
            "../../../../parity/backup/fixtures/shared_document.json"
        ))
        .unwrap();
        let step = fixture.steps.remove(0);
        fixture.owner = fixture.peer;
        fixture.history[0].blocks = Some(json!([]));
        fixture.history[0].document.as_mut().unwrap().short_once = true;
        let mut replay = Replay::new(fixture, &step).unwrap();
        let first = replay.message(1, None).unwrap();
        assert!(replay.formatting.rich_message.is_none());
        assert!(!replay.metadata.take().unwrap().outgoing);
        let second = replay.message(2, None).unwrap();
        assert_eq!(
            replay
                .download(7, 1, first.document.as_ref().unwrap())
                .await
                .unwrap(),
            [1, 2]
        );
        assert_eq!(
            replay
                .download(7, 2, second.document.as_ref().unwrap())
                .await
                .unwrap(),
            [1, 2, 3]
        );
    }
}
