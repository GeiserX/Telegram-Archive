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
    /// Problems the caller must show, such as a missing HTML page.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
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

const PREFIX: usize = 1024 * 1024;

/// Hash every byte. The tag keeps the value distinct from 9.x's fingerprint
/// for every size, so 9.x never resumes from a marker this importer wrote.
pub fn fingerprint(file: &mut File) -> io::Result<String> {
    Ok(hash_export(file, io::sink())?.0)
}

/// Return the full fingerprint and 9.x's fingerprint: size plus a hash of
/// the first MiB.
fn hash_export(file: &mut File, mut stage: impl Write) -> io::Result<(String, String)> {
    file.rewind()?;
    let mut digest = Sha256::new();
    let mut prefix = Sha256::new();
    let mut seen = 0;
    let mut buf = [0; 16384];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
        let take = n.min(PREFIX - seen);
        prefix.update(&buf[..take]);
        seen += take;
        stage.write_all(&buf[..n])?;
    }
    file.rewind()?;
    let len = file.metadata()?.len();
    Ok((
        format!("sha256:{}", hex::encode(digest.finalize())),
        format!("{len}:{}", hex::encode(prefix.finalize())),
    ))
}

#[derive(Default, Deserialize, Serialize)]
struct Progress {
    fingerprint: String,
    #[serde(default)]
    completed: BTreeSet<i64>,
    started: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chat_id_override: Option<i64>,
    // Positions in the verified input distinguish repeated message IDs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    retry_media: BTreeMap<i64, BTreeSet<usize>>,
    // The run reached EOF and kept the marker only for pending attachments.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    finished: bool,
}

struct Chat {
    key: ChatKey,
    stats: ChatSummary,
    seen_users: HashSet<i64>,
    minimum: Option<i64>,
    first_rejected: Option<i64>,
    messages: Vec<Message>,
    media: Vec<(usize, Pending)>,
    position: usize,
    media_only: bool,
}

// Only JSON imports participate in checkpointing and attachment replay.
struct Resume {
    marker: String,
    progress: Progress,
}

impl Resume {
    fn checkpoint(&mut self, db: &mut impl Storage, started: Option<i64>) -> Result<()> {
        self.progress.started = started;
        db.set_metadata(&self.marker, &crate::archive_json(&self.progress)?)
    }
}

struct Run<'a, S> {
    db: &'a mut S,
    options: &'a Options,
    export: &'a Path,
    root: &'a Path,
    resume: Option<Resume>,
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
        let key = ChatKey {
            account_id: options.account_id,
            chat_id: id,
        };
        let mut media_only = false;
        if let Some(resume) = &self.resume
            && resume.progress.completed.contains(&id)
        {
            // A finished marker survives only for pending attachments. It
            // must not hide a merge or a chat whose rows were removed since.
            let progress = &resume.progress;
            let replay = progress.finished
                && (options.merge || progress.started == Some(id) || !self.db.has_messages(key)?);
            if !replay {
                self.summary.chats_skipped += 1;
                if options.skip_media || !progress.retry_media.contains_key(&id) {
                    return Ok(None);
                }
                media_only = true;
            }
        }
        if !options.dry_run && !media_only {
            // Python checkpoints even a refusal. Only a matching marker
            // from the previous invocation permits replay without --merge.
            let resuming = self
                .resume
                .as_ref()
                .is_some_and(|r| r.progress.started == Some(id));
            if !options.merge && !resuming && self.db.has_messages(key)? {
                // A refused override must not replace another chat's resume
                // point or grant a future merge into a different target.
                if let Some(resume) = &mut self.resume
                    && resume.progress.chat_id_override.is_none()
                {
                    resume.checkpoint(self.db, Some(id))?;
                }
                return Err(Error::AlreadyImported);
            }
            if let Some(resume) = &mut self.resume {
                resume.checkpoint(self.db, Some(id))?;
            }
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
            first_rejected: None,
            messages: Vec::new(),
            media: Vec::new(),
            position: 0,
            media_only,
        }))
    }

    fn message(&mut self, chat: &mut Chat, raw: Value) -> Result<()> {
        chat.position += 1;
        if chat.media_only
            && let Some(resume) = &self.resume
            && !resume.progress.retry_media[&chat.key.chat_id].contains(&chat.position)
        {
            return Ok(());
        }
        let Some(msg) = convert_message(&raw, self.owner) else {
            // An unknown ID could precede any proposed cursor. Telegram IDs
            // are positive, so a non-positive one (a Desktop HTML day
            // separator) cannot hide a reachable message.
            let id = match crate::convert::integer(&raw["id"]) {
                None => Some(i64::MIN),
                Some(id) => (id > 0).then_some(id),
            };
            if let Some(id) = id {
                chat.first_rejected = Some(chat.first_rejected.map_or(id, |first| first.min(id)));
            }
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
        // Only a real message ID can show that the export covers the head.
        if msg.id > 0 {
            chat.minimum = Some(chat.minimum.map_or(msg.id, |min| min.min(msg.id)));
        }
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
            let Some(resume) = &mut self.resume else {
                continue;
            };
            if outcome == Outcome::Retry {
                resume
                    .progress
                    .retry_media
                    .entry(chat.key.chat_id)
                    .or_default()
                    .insert(position);
            } else if let Some(retries) = resume.progress.retry_media.get_mut(&chat.key.chat_id) {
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
            if chat.media_only
                && let Some(resume) = &mut self.resume
            {
                // A later chat may already have committed partial batches.
                // Keep its resume permission while checkpointing this retry.
                resume
                    .progress
                    .retry_media
                    .retain(|_, pending| !pending.is_empty());
                resume.checkpoint(self.db, resume.progress.started)?;
            } else {
                if late_name {
                    let existing = self.db.chat_names(chat.key)?;
                    let kind = meta.kind.as_deref().unwrap_or("personal_chat");
                    self.db.upsert_chat(
                        chat.key,
                        ChatPatch::new(kind, stats.chat_name.clone(), existing.as_ref()),
                    )?;
                }
                // Never cross a rejected ID. A trailing rejection is still
                // reachable from the last successfully imported message.
                if chat.minimum == Some(1)
                    && chat
                        .first_rejected
                        .is_none_or(|id| id > stats.max_message_id)
                {
                    self.db.advance_sync(chat.key, stats.max_message_id)?;
                }
                if let Some(resume) = &mut self.resume {
                    resume.progress.completed.insert(chat.key.chat_id);
                    resume.checkpoint(self.db, None)?;
                }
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

fn is_control(export: &Path, name: &str) -> Result<bool> {
    // Discovery only. Always reopen through open_export so its checks also
    // apply if an entry changes between discovery and reading.
    match export.join(name).symlink_metadata() {
        Ok(meta) => Ok(meta.is_file()),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Err(e.into()),
        Err(_) => Ok(false),
    }
}

/// The page number of `messages.html` (1) or `messagesN.html` (N >= 2).
fn page_number(name: &str) -> Option<u64> {
    let digits = name.strip_prefix("messages")?.strip_suffix(".html")?;
    if digits.is_empty() {
        return Some(1);
    }
    if digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|n| *n >= 2)
}

fn page_name(number: u64) -> String {
    if number == 1 {
        "messages.html".to_owned()
    } else {
        format!("messages{number}.html")
    }
}

fn read_page(export: &Path, name: &str) -> Result<String> {
    if !is_control(export, name)? {
        return Err(Error::MissingExport);
    }
    Ok(io::read_to_string(open_export(export, name)?)?)
}

/// Read every numbered page in the folder, not only the run before a gap.
/// A missing or unreadable page may hide messages anywhere in the chat, so
/// each one adds a warning and a rejected row that holds the sync cursor.
fn read_html(export: &Path, options: &Options) -> Result<(String, Vec<Value>, Vec<String>)> {
    let mut numbers = BTreeSet::new();
    for entry in std::fs::read_dir(export)? {
        if let Some(number) = entry?.file_name().to_str().and_then(page_number) {
            numbers.insert(number);
        }
    }
    if numbers.is_empty() {
        return Err(Error::MissingExport);
    }
    if options.chat_id_override.unwrap_or_default() == 0 {
        return Err(Error::MissingId);
    }

    let mut pages = Vec::with_capacity(numbers.len());
    let mut warnings = Vec::new();
    let mut next = 1;
    for number in numbers {
        if number > next {
            let last = page_name(number - 1);
            warnings.push(if number - 1 == next {
                format!("{last} is missing from the export")
            } else {
                format!("{} to {last} are missing from the export", page_name(next))
            });
        }
        next = number + 1;
        let name = page_name(number);
        match read_page(export, &name) {
            Ok(page) => pages.push(page),
            Err(_) => warnings.push(format!("{name} could not be read")),
        }
    }
    if pages.is_empty() {
        return Err(Error::MissingExport);
    }
    let (title, mut messages) = crate::html::parse(&pages)?;
    messages.extend(warnings.iter().map(|_| serde_json::json!({"id": null})));
    Ok((title, messages, warnings))
}

fn import_html(
    db: &mut impl Storage,
    export: &Path,
    root: &Path,
    options: &Options,
) -> Result<Summary> {
    let (name, messages, warnings) = read_html(export, options)?;
    let meta = ChatMeta {
        id: None,
        kind: Some("html_export".into()),
        name: Some(name),
    };
    let mut run = Run {
        db,
        options,
        export,
        root,
        resume: None,
        owner: None,
        summary: Summary::default(),
    };
    let mut chat = run.begin(meta.clone())?.ok_or(Error::MissingId)?;
    for message in messages {
        run.message(&mut chat, message)?;
    }
    run.end(chat, meta)?;
    run.summary.warnings = warnings;
    Ok(run.summary)
}

/// Import a Desktop export. Prefer `result.json` over per-chat HTML pages.
/// HTML requires a nonzero chat ID override and never uses resume metadata.
/// For interrupted JSON imports, repeat with the same options and
/// export. Replay the started chat and retry only missing or failed copies
/// in completed chats. A pending copy keeps the checkpoint until resolved.
/// Without an override, a JSON refusal also records that chat as started.
/// Retrying the same export then resumes it even without an explicit merge.
/// Dry runs neither read nor write storage and never create media folders.
pub fn import(
    db: &mut impl Storage,
    export: &Path,
    root: &Path,
    options: &Options,
) -> Result<Summary> {
    if !options.dry_run {
        crate::media::collect_stale_copies(root);
    }
    if !is_control(export, "result.json")? {
        return import_html(db, export, root, options);
    }
    let mut file = open_export(export, "result.json")?;
    let mut marker = marker_key(options.account_id);
    let progress = if options.dry_run {
        Progress::default()
    } else {
        // Parse exactly the bytes that granted resume, even if the source
        // is edited in place between fingerprinting and reading the marker.
        let mut staged = tempfile::tempfile()?;
        let (fingerprint, legacy) = hash_export(&mut file, &mut staged)?;
        staged.rewind()?;
        file = staged;
        let chat_id_override = options.chat_id_override.filter(|id| *id != 0);
        let matches =
            |p: &Progress| p.fingerprint == fingerprint && p.chat_id_override == chat_id_override;
        let current = db
            .metadata(&marker)?
            .and_then(|raw| serde_json::from_str::<Progress>(&raw).ok());
        let pending = current.as_ref().is_some_and(|p| !p.retry_media.is_empty());
        // A 9.x marker records no override and no pending attachments, so
        // it cannot prove which source chat its started ID came from. It
        // grants no skip or replay. Keep it intact so 9.x can still resume,
        // and checkpoint this run beside it under the scoped key.
        let python_marker = current.as_ref().is_some_and(|p| p.fingerprint == legacy);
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
            if pending || python_marker || saved.is_some() {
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
        resume: Some(Resume { marker, progress }),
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
    if !options.dry_run
        && let Some(mut resume) = run.resume
    {
        // A replayed chat can leave an empty retry set behind.
        resume
            .progress
            .retry_media
            .retain(|_, pending| !pending.is_empty());
        if resume.progress.retry_media.is_empty() {
            // Never clear a 9.x marker: this run ignored it.
            run.db.set_metadata(&resume.marker, "")?;
        } else {
            // Only pending copies keep this marker. Record that the export
            // finished so later runs do not treat completed chats as done
            // when they were merged or emptied since.
            resume.progress.finished = true;
            resume.checkpoint(run.db, None)?;
        }
    }
    Ok(run.summary)
}
