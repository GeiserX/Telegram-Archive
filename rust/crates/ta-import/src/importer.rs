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

/// The name of an HTML chat whose pages have no header, as in 9.x.
pub(crate) const UNKNOWN: &str = "Unknown";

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

/// 10.x keeps its import progress apart from 9.x's `import_progress` key,
/// which 10.x never reads, writes or clears.
pub fn marker_key(account: i64) -> String {
    if account == DEFAULT_ACCOUNT_ID {
        "import_progress_v10".to_owned()
    } else {
        format!("import_progress_v10_account_{account}")
    }
}

/// Hash every byte. The tag also keeps the value distinct from 9.x's
/// size-and-first-MiB fingerprint.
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
    // A finished chat whose rows were removed is waiting for a later run.
    deferred: bool,
    // The line about the chats that the override leaves out was written.
    limited: bool,
    // An entry without an id was left out.
    nameless: bool,
}

fn effective_id(meta: &ChatMeta, options: &Options) -> Result<i64> {
    if let Some(id) = options.chat_id_override.filter(|id| *id != 0) {
        return Ok(id);
    }
    let id = meta.id.ok_or(Error::MissingId)?;
    derive_chat_id(id, meta.kind.as_deref().unwrap_or("personal_chat")).ok_or(Error::InvalidId)
}

impl<S: Storage> Run<'_, S> {
    /// Write the type of a chat, and its name if that may enter the archive.
    fn name_chat(&mut self, key: ChatKey, meta: &ChatMeta) -> Result<()> {
        let existing = self.db.chat_names(key)?;
        let kind = meta.kind.as_deref().unwrap_or("personal_chat");
        let kept = meta.placeholder && existing.as_ref().is_some_and(|names| !names.blank());
        let name = meta.name.clone().filter(|_| !kept);
        self.db
            .upsert_chat(key, ChatPatch::new(kind, name, existing.as_ref()))
    }

    fn begin(&mut self, meta: ChatMeta) -> Result<Option<Chat>> {
        let options = self.options;
        let kind = meta.kind.as_deref().unwrap_or("personal_chat");
        if options.chat_id_override.is_some_and(|id| id != 0)
            && (!self.summary.details.is_empty() || self.summary.chats_skipped != 0)
        {
            if !std::mem::replace(&mut self.limited, true) {
                ta_say::say!(
                    Info,
                    "telegram_import",
                    "--chat-id provided with multi-chat export; only importing first chat"
                );
            }
            return Ok(None);
        }
        let id = match effective_id(&meta, options) {
            // As in 9.x, it costs only itself.
            Err(Error::MissingId) => {
                self.nameless = true;
                0
            }
            id => id?,
        };
        if id == 0 {
            ta_say::say!(Warn, "telegram_import", "Skipping a chat entry with no ID");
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
            // While another chat holds the one resume permission, a chat
            // with removed rows waits for the next run: replaying it now
            // would take that permission away.
            let progress = &resume.progress;
            let replay = progress.finished
                && (options.merge
                    || progress.started == Some(id)
                    || (progress.started.is_none() && !self.db.has_messages(key)?));
            if !replay {
                self.summary.chats_skipped += 1;
                // A finished chat whose rows were removed waits for the
                // next run, and so do its attachments: their messages are gone.
                if progress.finished && !self.db.has_messages(key)? {
                    self.deferred = true;
                    return Ok(None);
                }
                if options.skip_media || !progress.retry_media.contains_key(&id) {
                    return Ok(None);
                }
                media_only = true;
            }
        }
        if !options.dry_run && !media_only {
            // Only a chat this importer started writing may be replayed
            // without --merge. A refusal writes nothing: it grants no later
            // write and keeps any other export's checkpoint.
            let resuming = self
                .resume
                .as_ref()
                .is_some_and(|r| r.progress.started == Some(id));
            if !options.merge && !resuming {
                let count = self.db.message_count(key)?;
                if count > 0 {
                    return Err(Error::AlreadyImported { chat_id: id, count });
                }
            }
            if let Some(resume) = &mut self.resume {
                resume.checkpoint(self.db, Some(id))?;
            }
            self.name_chat(key, &meta)?;
        }
        if !media_only {
            ta_say::say!(
                Info,
                "telegram_import",
                "Importing chat (type: {})",
                known_kind(kind)
            );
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
        let far = crate::convert::out_of_range(&raw["id"]);
        let msg = (!far).then(|| convert_message(&raw, self.owner)).flatten();
        let Some(msg) = msg else {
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
            // Without an ID 9.x says nothing (telegram_import.py:1138).
            if far {
                ta_say::say!(
                    Warn,
                    "telegram_import",
                    "Skipping a message whose id is out of range"
                );
            } else if let Some(id) = id.filter(|&id| id > 0) {
                ta_say::say!(
                    Warn,
                    "telegram_import",
                    "Skipping message {id}: no valid date"
                );
            }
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
        let full = batch.len() >= self.options.batch_size.max(1);
        let mut refused = vec![];
        if !self.options.dry_run && !batch.is_empty() {
            refused = self.db.upsert_messages(chat.key, batch)?;
            chat.stats.messages -= refused.len();
        }
        for (position, pending) in chat.media.drain(..) {
            // As in 9.x, the file of a refused message stays out with it.
            if refused.contains(&pending.row.message_id) {
                continue;
            }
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
        if full {
            let read = chat.stats.messages;
            ta_say::say!(Info, "telegram_import", "  Progress: {read} messages");
        }
        Ok(())
    }

    fn end(&mut self, mut chat: Chat, meta: ChatMeta) -> Result<()> {
        self.flush(&mut chat)?;
        let mut stats = chat.stats;
        let late_name = meta.name != stats.chat_name;
        stats.chat_name = meta.name.clone();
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
                    self.name_chat(chat.key, &meta)?;
                }
                // Never cross a rejected ID. A trailing rejection is still
                // reachable from the last successfully imported message.
                if stats.messages > 0
                    && chat.minimum == Some(1)
                    && chat
                        .first_rejected
                        .is_none_or(|id| id > stats.max_message_id)
                {
                    self.db.advance_sync(chat.key, stats.max_message_id)?;
                } else if let Some(first) = chat.minimum.filter(|&first| first > 1) {
                    ta_say::say!(
                        Warn,
                        "telegram_import",
                        "Export starts at message id {first}, not the chat head - sweep cursor left unchanged so the next backup run can still fetch the older history"
                    );
                }
                if let Some(resume) = &mut self.resume {
                    resume.progress.completed.insert(chat.key.chat_id);
                    resume.checkpoint(self.db, None)?;
                }
            }
        }
        if !chat.media_only {
            self.summary.chats_imported += 1;
            ta_say::say!(
                Info,
                "telegram_import",
                "{} {} messages and {} media files",
                if self.options.dry_run {
                    "Would import"
                } else {
                    "Imported"
                },
                stats.messages,
                stats.media
            );
        }
        self.summary.total_messages += stats.messages;
        self.summary.total_media += stats.media;
        self.summary.details.push(stats);
        Ok(())
    }
}

/// The export's own word for a chat's type. Any other text stays unsaid.
fn known_kind(kind: &str) -> &str {
    let known = !kind.is_empty() && kind.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    if known && kind.len() <= 32 {
        kind
    } else {
        "unknown"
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
        return Err(Error::UnreadableExport);
    }
    Ok(io::read_to_string(open_export(export, name)?)?)
}

/// The numbered pages in the folder. Pages are read later, one at a time.
fn html_pages(export: &Path) -> Result<BTreeSet<u64>> {
    let entries = match std::fs::read_dir(export) {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Err(Error::MissingExport(export.to_owned()));
        }
        entries => entries?,
    };
    let mut numbers = BTreeSet::new();
    for entry in entries {
        if let Some(number) = entry?.file_name().to_str().and_then(page_number) {
            numbers.insert(number);
        }
    }
    Ok(numbers)
}

/// A page that cannot be read, or that has no content at all. The parser
/// also refuses a page with neither Desktop's header nor a message block.
fn readable_page(export: &Path, name: &str) -> Option<String> {
    read_page(export, name)
        .ok()
        .filter(|page| !page.trim().is_empty())
}

/// Read, parse and apply one page at a time, in page order, including
/// every page after a gap. A missing or unreadable page may hide messages
/// anywhere in the chat, so each one adds a warning and a rejected row
/// that holds the sync cursor, and later messages inherit nothing across it.
fn import_html(
    db: &mut impl Storage,
    export: &Path,
    root: &Path,
    options: &Options,
) -> Result<Summary> {
    let numbers = html_pages(export)?;
    if numbers.is_empty() {
        return Err(Error::MissingExport(export.to_owned()));
    }
    if options.chat_id_override.unwrap_or_default() == 0 {
        return Err(Error::MissingId);
    }
    ta_say::say!(
        Info,
        "telegram_import",
        "Detected HTML export format ({} file(s))",
        numbers.len()
    );
    let mut meta = ChatMeta {
        id: None,
        kind: Some("html_export".into()),
        name: None,
        placeholder: false,
    };
    let mut run = Run {
        db,
        options,
        export,
        root,
        resume: None,
        owner: None,
        summary: Summary::default(),
        deferred: false,
        limited: false,
        nameless: false,
    };
    let mut parser = crate::html::Parser::default();
    let mut warnings = Vec::new();
    // Rejected rows for gaps before the first readable page wait here.
    let mut waiting = Vec::new();
    let mut chat = None;
    // This import created the chat before any page header named it.
    let mut unnamed = false;
    let key = ChatKey {
        account_id: options.account_id,
        chat_id: options.chat_id_override.unwrap_or_default(),
    };
    let mut linked = 0;
    let mut next: u64 = 1;
    let gap = serde_json::json!({"id": null});
    for number in numbers {
        let mut rows = Vec::new();
        if number > next {
            let last = page_name(number - 1);
            warnings.push(if number - 1 == next {
                format!("{last} is missing from the export")
            } else {
                format!("{} to {last} are missing from the export", page_name(next))
            });
            parser.gap();
            rows.push(gap.clone());
        }
        next = number.saturating_add(1);
        let name = page_name(number);
        match readable_page(export, &name).and_then(|page| parser.page(&page)) {
            Some((records, links)) => {
                rows.extend(records);
                // Desktop links each page to the next one it wrote.
                linked = links
                    .iter()
                    .filter_map(|link| page_number(link))
                    .fold(linked, u64::max);
                if chat.is_none() {
                    unnamed = !options.dry_run
                        && parser.title.is_none()
                        && run.db.chat_names(key)?.is_none();
                    meta.name = Some(parser.title.clone().unwrap_or_else(|| UNKNOWN.into()));
                    chat = Some(run.begin(meta.clone())?.ok_or(Error::MissingId)?);
                }
            }
            None => {
                warnings.push(format!("{name} could not be read"));
                parser.gap();
                rows.push(gap.clone());
            }
        }
        match &mut chat {
            Some(chat) => {
                for row in waiting.drain(..).chain(rows) {
                    run.message(chat, row)?;
                }
            }
            None => waiting.extend(rows),
        }
    }
    let Some(mut chat) = chat else {
        return Err(Error::UnreadableExport);
    };
    // A last page that links to a page the folder lacks.
    if linked >= next {
        warnings.push(format!("{} is missing from the export", page_name(next)));
        run.message(&mut chat, gap)?;
    }
    // A later header names a chat this import created with the fallback,
    // unless another writer named it since.
    if unnamed && let Some(title) = &parser.title {
        run.db.replace_placeholder_title(key, UNKNOWN, title)?;
    }
    meta.name = Some(parser.title.unwrap_or_else(|| UNKNOWN.into()));
    run.end(chat, meta)?;
    run.summary.warnings = warnings;
    Ok(run.summary)
}

/// Import a Desktop export. Prefer `result.json` over per-chat HTML pages.
/// HTML requires a nonzero chat ID override and never uses resume metadata.
/// For interrupted JSON imports, repeat with the same options and
/// export. Replay the started chat and retry only missing or failed copies
/// in completed chats. A pending copy, or a finished chat whose rows were
/// removed while another chat held the replay, keeps the checkpoint.
/// A refusal of a populated chat writes nothing, so a retry still needs
/// --merge. 9.x checkpoints live under another key and are never touched.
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
        // The copy is as large as the export, and /tmp is often memory. It has
        // no name, so it goes away with this process, however that ends.
        // An archive that takes no files can still take the messages.
        let mut staged = std::fs::create_dir_all(root)
            .and_then(|()| tempfile::tempfile_in(root))
            .or_else(|_| tempfile::tempfile())?;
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
            // If the account marker holds pending attachments, isolate other
            // exports by identity.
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
    ta_say::say!(Info, "telegram_import", "Reading result.json...");
    if !progress.completed.is_empty() {
        ta_say::say!(
            Info,
            "telegram_import",
            "Resuming interrupted import: {} chat(s) already complete",
            progress.completed.len()
        );
    }
    // Before overwriting any archived rows, validate the staged export
    // through EOF, including identities after the last batch. A fresh import
    // still commits new chats incrementally if the input is truncated.
    if !options.dry_run
        && (options.merge || progress.started.is_some() || !progress.completed.is_empty())
    {
        stream_export(&mut file, |event| {
            if let Event::Begin(meta) = event {
                match effective_id(&meta, options) {
                    Err(Error::MissingId) => {}
                    id => drop(id?),
                }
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
        deferred: false,
        limited: false,
        nameless: false,
    };
    let mut chat = None;
    stream_export(file, |event| {
        match event {
            Event::Owner(id) => run.owner = Some(id),
            Event::NoOwner => ta_say::say!(
                Warn,
                "telegram_import",
                "personal_information not seen before chats \u{2014} messages will carry no is_outgoing flag"
            ),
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
    // An export of one chat without an id needs --chat-id.
    if run.nameless && run.summary.details.is_empty() && run.summary.chats_skipped == 0 {
        return Err(Error::MissingId);
    }
    if !options.dry_run
        && let Some(mut resume) = run.resume
    {
        // A replayed chat can leave an empty retry set behind.
        resume
            .progress
            .retry_media
            .retain(|_, pending| !pending.is_empty());
        if resume.progress.retry_media.is_empty() && !run.deferred {
            run.db.set_metadata(&resume.marker, "")?;
        } else {
            // Only pending copies and waiting restores keep this marker.
            // Record that the export finished so later runs do not treat
            // completed chats as done when they were merged or emptied since.
            resume.progress.finished = true;
            resume.checkpoint(run.db, None)?;
        }
    }
    Ok(run.summary)
}
