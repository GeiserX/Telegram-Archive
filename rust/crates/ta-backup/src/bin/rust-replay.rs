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
use ta_backup::{Archive, Client, Document, Error, Folder, Message, Result, Update, User};
use ta_db::Database;

#[derive(Deserialize)]
struct Fixture {
    version: u32,
    owner: i64,
    peer: i64,
    history: Vec<Record>,
    steps: Vec<Step>,
}
#[derive(Deserialize)]
struct Step {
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
    edit_date: Option<DateTime<Utc>>,
    reply_to: Option<i64>,
    document: Option<Attachment>,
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
#[serde(tag = "kind", rename_all = "lowercase")]
enum Event {
    New {
        id: i64,
    },
    Edit {
        id: i64,
        text: String,
        edit_date: DateTime<Utc>,
    },
    Delete {
        id: i64,
    },
    Reaction {
        id: i64,
        emoji: String,
        count: i32,
    },
}

struct Replay {
    observed_at: chrono::NaiveDateTime,
    peer: User,
    history: Vec<Message>,
    files: HashMap<i64, (Vec<u8>, bool)>,
    attempted: HashSet<i64>,
    through: Option<i64>,
    offset: usize,
    interrupt_after: Option<i64>,
    interrupted: bool,
    trace: Vec<Value>,
}

impl Replay {
    fn new(fixture: Fixture, step: &Step) -> Result<Self> {
        let owner = User {
            id: fixture.owner,
            first_name: "Owner".into(),
        };
        let peer = User {
            id: fixture.peer,
            first_name: "Peer".into(),
        };
        let mut files = HashMap::new();
        let mut history = Vec::new();
        for item in fixture.history {
            let document = if let Some(doc) = item.document {
                let bytes = hex::decode(doc.hex.split_ascii_whitespace().collect::<String>())
                    .map_err(|_| Error::Invalid)?;
                let size = bytes.len() as u64;
                files.insert(item.id, (bytes, doc.short_once));
                Some(Document {
                    id: doc.id,
                    name: doc.name,
                    size,
                    mime_type: "application/octet-stream".into(),
                })
            } else {
                None
            };
            history.push(Message {
                id: item.id,
                date: item.date.naive_utc(),
                sender: if item.out {
                    owner.clone()
                } else {
                    peer.clone()
                },
                text: item.text,
                edit_date: item.edit_date.map(|t| t.naive_utc()),
                reply_to: item.reply_to,
                document,
                reactions: None,
            });
        }
        Ok(Self {
            peer,
            history,
            files,
            attempted: HashSet::new(),
            observed_at: step.now.naive_utc(),
            through: step.through,
            offset: 0,
            interrupt_after: step.interrupt_after,
            interrupted: false,
            trace: Vec::new(),
        })
    }

    fn update(&self, event: Event) -> Result<Update> {
        let message = |id| {
            self.history
                .iter()
                .find(|m| m.id == id)
                .cloned()
                .ok_or(Error::Invalid)
        };
        Ok(match event {
            Event::New { id } => Update::New(message(id)?),
            Event::Edit {
                id,
                text,
                edit_date,
            } => Update::Edit(Message {
                text,
                edit_date: Some(edit_date.naive_utc()),
                ..message(id)?
            }),
            Event::Delete { id } => Update::Delete(id),
            Event::Reaction { id, emoji, count } => Update::Reactions(id, vec![(emoji, count)]),
        })
    }
}

impl Client for Replay {
    fn history_observed_at(&self) -> chrono::NaiveDateTime {
        self.observed_at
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
        Ok(Some(message.clone()))
    }
    async fn download(&mut self, _: i64, id: i64, doc: &Document) -> Result<Vec<u8>> {
        let (bytes, short) = self.files.get(&id).ok_or(Error::Invalid)?;
        let mut data = bytes.clone();
        if self.attempted.insert(id) && *short {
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
        return Err(Error::Invalid);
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
    let archive = Archive::open(
        db.clone(),
        root.join("backup/media"),
        fixture.owner,
        1,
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
        let Database::Sqlite(pool) = db else {
            return Err(Error::Invalid);
        };
        let stored: HashSet<i64> = sqlx::query_scalar(STORED)
            .bind(archive.account_id())
            .bind(client.peer.id)
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();
        for message in &mut client.history {
            if stored.contains(&message.id) {
                message.reactions = Some(Vec::new());
            }
        }
        match archive.sweep(&mut client, now, 2.try_into().unwrap()).await {
            Ok(()) if step.interrupt_after.is_some() => return Err(Error::Invalid),
            Err(Error::Interrupted) if client.interrupted => {}
            other => other?,
        }
    }
    Ok(client.trace)
}

async fn run() -> Result<Vec<Value>> {
    let (mut path, mut step, mut root) = (None, None, None);
    let mut args = env::args_os().skip(1);
    while let Some(key) = args.next() {
        let value = args.next().ok_or(Error::Invalid)?;
        match key.to_str() {
            Some("--fixture") => path = Some(PathBuf::from(value)),
            Some("--step") => step = value.to_str().and_then(|s| s.parse::<usize>().ok()),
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
    let path = root.join("archive.sqlite");
    let url = path
        .to_str()
        .ok_or(Error::Invalid)?
        .replace('%', "%25")
        .replace('?', "%3F");
    let db = Database::connect(&format!("sqlite:///{url}"))
        .await
        .map_err(|_| Error::Database)?;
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
