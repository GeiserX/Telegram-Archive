use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
use std::io::{self, Read, Seek, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::media::{Outcome, Pending, open_export};
use crate::{
    ChatKey, ChatMeta, ChatPatch, DEFAULT_ACCOUNT_ID, Error, Event, Message, Result, Storage,
    convert_message, derive_chat_id, stream_export,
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

/// Full-file checkpoint identity. The version tag prevents even a short
/// legacy prefix-only marker from granting merge permission.
pub fn fingerprint(file: &mut File) -> io::Result<String> {
    hash_export(file, io::sink())
}

fn hash_export(file: &mut File, mut stage: impl Write) -> io::Result<String> {
    file.rewind()?;
    let mut digest = Sha256::new();
    let mut buf = [0; 16384];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
        stage.write_all(&buf[..n])?;
    }
    file.rewind()?;
    Ok(format!("sha256:{}", hex::encode(digest.finalize())))
}

#[derive(Default, Deserialize, Serialize)]
struct Progress {
    fingerprint: String,
    #[serde(default)]
    completed: BTreeSet<i64>,
    started: Option<i64>,
    #[serde(default)]
    chat_id_override: Option<i64>,
    // Positions in the verified input distinguish repeated message IDs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    retry_media: BTreeMap<i64, BTreeSet<usize>>,
}

struct Chat {
    key: ChatKey,
    stats: ChatSummary,
    seen_users: HashSet<i64>,
    minimum: Option<i64>,
    messages: Vec<Message>,
    media: Vec<(usize, Pending)>,
    position: usize,
    media_only: bool,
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

fn effective_id(meta: &ChatMeta, options: &Options) -> Result<i64> {
    if let Some(id) = options.chat_id_override.filter(|id| *id != 0) {
        return Ok(id);
    }
    let id = meta.id.ok_or(Error::MissingId)?;
    derive_chat_id(id, meta.kind.as_deref().unwrap_or("personal_chat")).ok_or(Error::InvalidId)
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
        if options.chat_id_override.is_some_and(|id| id != 0)
            && (!self.summary.details.is_empty() || self.summary.chats_skipped != 0)
        {
            return Ok(None);
        }
        let id = effective_id(&meta, options)?;
        if id == 0 {
            return Ok(None);
        }
        let media_only = self.progress.completed.contains(&id);
        if media_only {
            self.summary.chats_skipped += 1;
            if options.skip_media || !self.progress.retry_media.contains_key(&id) {
                return Ok(None);
            }
        }
        let key = ChatKey {
            account_id: options.account_id,
            chat_id: id,
        };
        if !options.dry_run && !media_only {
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
            position: 0,
            media_only,
        }))
    }

    fn message(&mut self, chat: &mut Chat, raw: Value) -> Result<()> {
        chat.position += 1;
        if chat.media_only && !self.progress.retry_media[&chat.key.chat_id].contains(&chat.position)
        {
            return Ok(());
        }
        let Some(msg) = convert_message(&raw, self.owner) else {
            chat.stats.skipped_messages += 1;
            return Ok(());
        };
        if !self.options.skip_media
            && let Some(media) =
                Pending::new(chat.key, msg.id, &raw, self.options.max_filename_bytes)
        {
            chat.media.push((chat.position, media));
        }
        if chat.media_only {
            return self.flush(chat);
        }
        if !self.options.dry_run
            && let Some(id) = msg.sender_id.filter(|id| *id > 0)
            && !chat.seen_users.contains(&id)
        {
            let existing = self.db.user_names(id)?;
            if existing.as_ref().is_some_and(|n| !n.blank()) {
                chat.seen_users.insert(id);
            } else if let Some(name) = &msg.sender_name {
                self.db.set_first_name(id, name)?;
                chat.seen_users.insert(id);
            } else if existing.is_none() {
                self.db.set_first_name(id, "")?;
            }
        }
        chat.minimum = Some(chat.minimum.map_or(msg.id, |min| min.min(msg.id)));
        chat.stats.max_message_id = chat.stats.max_message_id.max(msg.id);
        chat.stats.messages += 1;
        chat.messages.push(msg);
        if chat.messages.len() >= self.options.batch_size {
            self.flush(chat)?;
        }
        Ok(())
    }

    fn flush(&mut self, chat: &mut Chat) -> Result<()> {
        let batch = std::mem::take(&mut chat.messages);
        if !self.options.dry_run && !batch.is_empty() {
            self.db.upsert_messages(chat.key, batch)?;
        }
        for (position, pending) in chat.media.drain(..) {
            let outcome = pending.save(
                self.db,
                chat.key,
                self.export,
                self.root,
                self.options.dry_run,
            )?;
            if outcome == Outcome::Saved {
                chat.stats.media += 1;
            } else {
                chat.stats.skipped_media += 1;
            }
            if outcome == Outcome::Retry {
                self.progress
                    .retry_media
                    .entry(chat.key.chat_id)
                    .or_default()
                    .insert(position);
            } else if let Some(retries) = self.progress.retry_media.get_mut(&chat.key.chat_id) {
                retries.remove(&position);
            }
        }
        Ok(())
    }

    fn end(&mut self, mut chat: Chat, meta: ChatMeta) -> Result<()> {
        self.flush(&mut chat)?;
        let mut stats = chat.stats;
        let late_name = meta.name != stats.chat_name;
        stats.chat_name = meta.name;
        if !self.options.dry_run {
            if chat.media_only {
                // A later chat may already have committed partial batches.
                // Keep its resume permission while checkpointing this retry.
                self.progress
                    .retry_media
                    .retain(|_, pending| !pending.is_empty());
                self.checkpoint(self.progress.started)?;
            } else {
                if late_name {
                    let existing = self.db.chat_names(chat.key)?;
                    let kind = meta.kind.as_deref().unwrap_or("personal_chat");
                    self.db.upsert_chat(
                        chat.key,
                        ChatPatch::new(kind, stats.chat_name.clone(), existing.as_ref()),
                    )?;
                }
                // A partial export or rejected row leaves work for backup.
                if chat.minimum == Some(1) && stats.skipped_messages == 0 {
                    self.db.advance_sync(chat.key, stats.max_message_id)?;
                }
                self.progress.completed.insert(chat.key.chat_id);
                self.checkpoint(None)?;
            }
        }
        if !chat.media_only {
            self.summary.chats_imported += 1;
        }
        self.summary.total_messages += stats.messages;
        self.summary.total_media += stats.media;
        self.summary.details.push(stats);
        Ok(())
    }
}

/// Import result.json. On interruption, repeat with the same options and
/// export. Replay the started chat and retry only missing or failed copies
/// in completed chats. A pending copy keeps the checkpoint until resolved.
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
    let mut marker = marker_key(options.account_id);
    let progress = if options.dry_run {
        Progress::default()
    } else {
        // Parse exactly the bytes that granted resume, even if the source
        // is edited in place between fingerprinting and reading the marker.
        let mut staged = tempfile::tempfile()?;
        let fingerprint = hash_export(&mut file, &mut staged)?;
        staged.rewind()?;
        file = staged;
        let chat_id_override = options.chat_id_override.filter(|id| *id != 0);
        let matches =
            |p: &Progress| p.fingerprint == fingerprint && p.chat_id_override == chat_id_override;
        let current = db
            .metadata(&marker)?
            .and_then(|raw| serde_json::from_str::<Progress>(&raw).ok());
        let pending = current.as_ref().is_some_and(|p| !p.retry_media.is_empty());
        if let Some(progress) = current.filter(matches) {
            progress
        } else {
            // Keep the account marker compatible with existing archives. If
            // it holds pending attachments, isolate other exports by identity.
            // Look there even after the original export has finished.
            let scoped = format!("{marker}_{fingerprint}_{}", chat_id_override.unwrap_or(0));
            let saved = db
                .metadata(&scoped)?
                .and_then(|raw| serde_json::from_str::<Progress>(&raw).ok())
                .filter(matches);
            if pending || saved.is_some() {
                marker = scoped;
            }
            saved.unwrap_or_else(|| Progress {
                fingerprint,
                chat_id_override,
                ..Default::default()
            })
        }
    };
    // Before overwriting any archived rows, validate the staged export
    // through EOF, including identities after the last batch. A fresh import
    // still commits new chats incrementally if the input is truncated.
    if !options.dry_run
        && (options.merge || progress.started.is_some() || !progress.completed.is_empty())
    {
        stream_export(&mut file, |event| {
            if let Event::Begin(meta) = event {
                effective_id(&meta, options)?;
            }
            Ok(())
        })?;
        file.rewind()?;
    }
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
            Event::End(meta) => {
                if let Some(c) = chat.take() {
                    run.end(c, meta)?;
                }
            }
        }
        Ok(())
    })?;
    if !options.dry_run && run.progress.retry_media.is_empty() {
        run.db.set_metadata(&run.marker, "")?;
    }
    Ok(run.summary)
}
