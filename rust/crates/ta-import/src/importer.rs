use std::collections::{BTreeSet, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::media::{Pending, open_export};
use crate::{
    ChatKey, ChatMeta, ChatPatch, DEFAULT_ACCOUNT_ID, Error, Event, Message, Result, Storage,
    SyncStatus, convert_message, derive_chat_id, stream_export,
};

pub const BATCH_SIZE: usize = 500;

#[derive(Debug, Clone)]
pub struct Options {
    pub account_id: i64,
    pub chat_id_override: Option<i64>,
    pub merge: bool,
    pub skip_media: bool,
    pub dry_run: bool,
    pub max_filename_bytes: usize,
    /// Zero is treated as one.
    pub batch_size: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            account_id: DEFAULT_ACCOUNT_ID,
            chat_id_override: None,
            merge: false,
            skip_media: false,
            dry_run: false,
            max_filename_bytes: 143,
            batch_size: BATCH_SIZE,
        }
    }
}

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct Summary {
    pub chats_imported: usize,
    pub chats_skipped: usize,
    pub total_messages: usize,
    pub total_media: usize,
    pub details: Vec<ChatSummary>,
}

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct ChatSummary {
    pub chat_id: i64,
    pub chat_name: Option<String>,
    pub messages: usize,
    pub media: usize,
    pub max_message_id: i64,
    pub skipped_messages: usize,
    pub skipped_media: usize,
}

pub fn marker_key(account: i64) -> String {
    if account == DEFAULT_ACCOUNT_ID {
        "import_progress".to_owned()
    } else {
        format!("import_progress_account_{account}")
    }
}

/// Python-compatible progress identity. This is a cheap change detector,
/// not an integrity check for the remainder of a large export.
pub fn fingerprint(file: &mut File) -> io::Result<String> {
    file.rewind()?;
    let mut prefix = Vec::new();
    file.take(1024 * 1024).read_to_end(&mut prefix)?;
    file.rewind()?;
    Ok(format!(
        "{}:{}",
        file.metadata()?.len(),
        hex::encode(Sha256::digest(prefix))
    ))
}

#[derive(Default, Deserialize, Serialize)]
struct Progress {
    fingerprint: String,
    #[serde(default)]
    completed: BTreeSet<i64>,
    started: Option<i64>,
}

struct Chat {
    key: ChatKey,
    stats: ChatSummary,
    seen_users: HashSet<i64>,
    minimum: Option<i64>,
    messages: Vec<Message>,
    media: Vec<Pending>,
}

struct Run<'a, S> {
    db: &'a mut S,
    options: &'a Options,
    export: &'a Path,
    root: &'a Path,
    marker: String,
    progress: Progress,
    owner: Option<i64>,
    summary: Summary,
}

impl<S: Storage> Run<'_, S> {
    fn checkpoint(&mut self, started: Option<i64>) -> Result<()> {
        self.progress.started = started;
        self.db
            .set_metadata(&self.marker, &serde_json::to_string(&self.progress)?)
    }

    fn begin(&mut self, meta: ChatMeta) -> Result<Option<Chat>> {
        let options = self.options;
        let kind = meta.kind.as_deref().unwrap_or("personal_chat");
        let id = if let Some(id) = options.chat_id_override.filter(|id| *id != 0) {
            if !self.summary.details.is_empty() || self.summary.chats_skipped != 0 {
                return Ok(None);
            }
            id
        } else {
            let Some(id) = meta.id else { return Ok(None) };
            derive_chat_id(id, kind).ok_or(Error::InvalidId)?
        };
        if id == 0 {
            return Ok(None);
        }
        if self.progress.completed.contains(&id) {
            self.summary.chats_skipped += 1;
            return Ok(None);
        }
        let key = ChatKey {
            account_id: options.account_id,
            chat_id: id,
        };
        if !options.dry_run {
            // Never mark a rejected chat started: on a second invocation
            // that would turn a merge refusal into permission to overwrite.
            if !options.merge && self.progress.started != Some(id) && self.db.has_messages(key)? {
                return Err(Error::AlreadyImported);
            }
            self.checkpoint(Some(id))?;
            let existing = self.db.chat_names(key)?;
            self.db.upsert_chat(
                key,
                ChatPatch::new(kind, meta.name.clone(), existing.as_ref()),
            )?;
        }
        Ok(Some(Chat {
            key,
            stats: ChatSummary {
                chat_id: id,
                chat_name: meta.name,
                ..Default::default()
            },
            seen_users: HashSet::new(),
            minimum: None,
            messages: Vec::new(),
            media: Vec::new(),
        }))
    }

    fn message(&mut self, chat: &mut Chat, raw: Value) -> Result<()> {
        let Some(msg) = convert_message(&raw, self.owner) else {
            chat.stats.skipped_messages += 1;
            return Ok(());
        };
        if !self.options.dry_run
            && let Some(id) = msg.sender_id.filter(|id| *id > 0)
            && chat.seen_users.insert(id)
        {
            let existing = self.db.user_names(id)?;
            if existing.is_none()
                || (msg.sender_name.is_some() && existing.is_some_and(|n| n.blank()))
            {
                self.db
                    .set_first_name(id, msg.sender_name.as_deref().unwrap_or_default())?;
            }
        }
        chat.minimum = Some(chat.minimum.map_or(msg.id, |min| min.min(msg.id)));
        chat.stats.max_message_id = chat.stats.max_message_id.max(msg.id);
        chat.stats.messages += 1;
        if !self.options.skip_media
            && let Some(media) =
                Pending::new(chat.key, msg.id, &raw, self.options.max_filename_bytes)
        {
            chat.media.push(media);
        }
        chat.messages.push(msg);
        if chat.messages.len() >= self.options.batch_size {
            self.flush(chat)?;
        }
        Ok(())
    }

    fn flush(&mut self, chat: &mut Chat) -> Result<()> {
        if chat.messages.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut chat.messages);
        if !self.options.dry_run {
            self.db.upsert_messages(chat.key, batch)?;
        }
        for pending in chat.media.drain(..) {
            if pending.save(
                self.db,
                chat.key,
                self.export,
                self.root,
                self.options.dry_run,
            )? {
                chat.stats.media += 1;
            } else {
                chat.stats.skipped_media += 1;
            }
        }
        Ok(())
    }

    fn end(&mut self, mut chat: Chat) -> Result<()> {
        self.flush(&mut chat)?;
        let stats = chat.stats;
        if !self.options.dry_run {
            // Date-range exports must leave the sweep free to fetch the head.
            if chat.minimum == Some(1) {
                self.db.advance_sync(
                    chat.key,
                    SyncStatus {
                        last_message_id: stats.max_message_id,
                        message_count: stats.messages,
                    },
                )?;
            }
            self.progress.completed.insert(chat.key.chat_id);
            self.checkpoint(None)?;
        }
        self.summary.chats_imported += 1;
        self.summary.total_messages += stats.messages;
        self.summary.total_media += stats.media;
        self.summary.details.push(stats);
        Ok(())
    }
}

/// Import result.json. On interruption, repeat with the same options and
/// export. Completed chats are skipped and the started chat is replayed.
/// Dry runs neither read nor write storage and never create media folders.
pub fn import(
    db: &mut impl Storage,
    export: &Path,
    root: &Path,
    options: &Options,
) -> Result<Summary> {
    let mut file = open_export(export, "result.json").map_err(|e| match e.kind() {
        io::ErrorKind::PermissionDenied => Error::Io(e),
        _ => Error::MissingExport,
    })?;
    let marker = marker_key(options.account_id);
    let progress = if options.dry_run {
        Progress::default()
    } else {
        let fingerprint = fingerprint(&mut file)?;
        db.metadata(&marker)?
            .and_then(|raw| serde_json::from_str::<Progress>(&raw).ok())
            .filter(|p| p.fingerprint == fingerprint)
            .unwrap_or_else(|| Progress {
                fingerprint,
                ..Default::default()
            })
    };
    let mut run = Run {
        db,
        options,
        export,
        root,
        marker,
        progress,
        owner: None,
        summary: Summary::default(),
    };
    let mut chat = None;
    stream_export(file, |event| {
        match event {
            Event::Owner(id) => run.owner = Some(id),
            Event::Begin(meta) => chat = run.begin(meta)?,
            Event::Message(raw) => {
                if let Some(c) = &mut chat {
                    run.message(c, raw)?;
                }
            }
            Event::End => {
                if let Some(c) = chat.take() {
                    run.end(c)?;
                }
            }
        }
        Ok(())
    })?;
    if !options.dry_run {
        run.db.set_metadata(&run.marker, "")?;
    }
    Ok(run.summary)
}
