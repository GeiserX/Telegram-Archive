// SPDX-License-Identifier: GPL-3.0-or-later
//! Account-scoped realtime capture. Open one listener per authorized account.
//! Only the Telegram envelope advances update state. Live writes never advance
//! the backup history cursor, including when an edit fills a missing message.
#![forbid(unsafe_code)]

mod delivery;
mod downloads;
mod driver;
mod guard;
mod media;
mod names;
mod reactions;
mod store;
mod wire;

use chrono::{DateTime, NaiveDateTime, Utc};
use indexmap::IndexMap;
use reactions::{Pending, Snapshot};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use ta_backup::{Archive, Client, Update, User, set_aside};
use ta_config::{AccountScopedConfig, CaptureDecision, ChatKind, DeletionMode, Ids, LogLevel};
use ta_db::{Database, clean};
use ta_notify::{event_webhook::Event as Hook, realtime::NotificationType};
use ta_telegram::{Event, PeerId, UpdateAndPeers, classify, tl::enums as tl};
use tokio::time::{Duration, Instant};
use wire::{Message, Peers, marked};

pub use delivery::DisabledDelivery;
use downloads::{Done, Work};
pub use downloads::{FileDownloads, Files};
pub use driver::Source;
pub use media::Failure as DownloadFailure;
pub use names::{SenderLookup, Senders};
pub use ta_notify::realtime::RealtimeConfig;

/// Asks a running listener to reload the archived chats it follows, between
/// envelopes, without a reconnect. The mass-deletion windows are kept. A
/// request made while an envelope is applied waits for the next one.
#[derive(Clone)]
pub struct ScopeReload(Arc<tokio::sync::Notify>);

impl ScopeReload {
    pub fn request(&self) {
        self.0.notify_one();
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid listener delivery settings")]
    Delivery,
    #[error("archive operation failed")]
    Database,
    /// See [ta_backup::Error::Refused].
    #[error("the archive database refused a value ({0})")]
    Refused(String),
    #[error("invalid listener account or update")]
    Invalid,
    #[error(transparent)]
    Writer(#[from] ta_backup::Error),
    #[error(transparent)]
    Telegram(#[from] ta_telegram::Error),
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        clean::refusal(&e).map_or(Self::Database, Self::Refused)
    }
}

impl Error {
    /// The code of a refused value. A repeat of the update fails too, so only
    /// this error sets the update aside. Any other one keeps it.
    fn refused(&self) -> Option<&str> {
        match self {
            Self::Refused(code) | Self::Writer(ta_backup::Error::Refused(code)) => Some(code),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
type Counts = Vec<(String, i32)>;
type Target = (i64, i64, Option<i64>);

#[derive(Default, Clone, Debug)]
pub struct Stats {
    pub new_messages_received: u64,
    pub new_messages_saved: u64,
    pub edits_received: u64,
    pub edits_applied: u64,
    pub edits_stored_as_new: u64,
    pub edits_skipped: u64,
    pub deletions_received: u64,
    pub deletions_skipped: u64,
    pub deletions_applied: u64,
    pub operations_discarded: u64,
    pub rate_limit_trips: u64,
    pub reactions_received: u64,
    pub reactions_applied: u64,
    pub pins: u64,
    pub chat_actions: u64,
    pub snapshots_kept: u64,
    pub errors: u64,
    pub last_update: Option<DateTime<Utc>>,
    pub last_rate_limit: Option<DateTime<Utc>>,
}

struct PollTargets {
    targets: Vec<Target>,
    fetched: Instant,
}

pub struct Listener<'a> {
    config: AccountScopedConfig<'a>,
    archive: Archive,
    db: Database,
    owner: i64,
    tracked: Ids,
    excluded: Ids,
    followed: Ids,
    polls: IndexMap<i64, PollTargets>,
    stats: Stats,
    delivery: Option<delivery::Delivery>,
    outlet: Arc<Mutex<delivery::Outlet>>,
    names: names::Queue,
    lookup: Option<SenderLookup>,
    files: downloads::Queue<'a>,
    scope: Arc<tokio::sync::Notify>,
    // The envelope the source still holds after a failure, and its receipt time.
    receipt: Option<(u64, Receipt)>,
    // The media rows the driven envelope replaced. Only these retry a
    // transfer on an edit; any other pending row stays with the backup, as in 9.x.
    // A standalone call passes its own set instead, so this one never leaves.
    replacing: HashSet<String>,
    applied: Applied,
    // A failed standalone envelope: its digest, receipt time and replacements.
    standalone: Option<(u64, Receipt, HashSet<String>)>,
    // The deletions of one event that the limiter refused.
    refused: Vec<i64>,
    // The chats that the limiter blocked, for the line at the end.
    blocked: IndexMap<i64, guard::Block>,
}

/// When an envelope came. A new try keeps it.
#[derive(Clone, Copy)]
struct Receipt {
    at: NaiveDateTime,
    /// The clock can repeat or go back, this number cannot in one process. It
    /// names the requests for cut texts, so no two updates share an answer.
    number: i64,
}

impl Receipt {
    fn new(at: NaiveDateTime) -> Self {
        static LAST: Mutex<i64> = Mutex::new(0);
        let mut last = LAST.lock().unwrap_or_else(PoisonError::into_inner);
        *last = at.and_utc().timestamp_micros().max(*last + 1);
        Self { at, number: *last }
    }
}

/// The updates of the driven envelope that are stored and sent. A new try goes
/// on after them, so that it sends and counts none of them twice.
#[derive(Default)]
struct Applied {
    updates: usize,
    /// The messages of the next update that are deleted already.
    deleted: usize,
    pending: Pending,
    stats: Option<Stats>,
}

/// What the envelope of one message collects: its reactions and, for a
/// standalone call, its own replacements. None uses the driven envelope's.
struct Envelope<'a> {
    pending: &'a mut Pending,
    own: Option<&'a mut HashSet<String>>,
    /// The updates that came together, if any.
    batch: Option<&'a UpdateAndPeers>,
    /// The place of this update among them.
    place: usize,
}

impl<'a> Listener<'a> {
    /// The caller migrates the database first. The authenticated user determines
    /// archive identity, while the config index selects filters and the label.
    pub async fn open(db: Database, config: AccountScopedConfig<'a>, owner: i64) -> Result<Self> {
        if owner <= 0 {
            return Err(Error::Invalid);
        }
        let index = config
            .account
            .index
            .try_into()
            .map_err(|_| Error::Invalid)?;
        let archive = Archive::open(
            db.clone(),
            config.base.media_path.clone(),
            owner,
            index,
            &config.account.label,
        )
        .await?
        .deduplicate_media(config.base.deduplicate_media)
        .thumbnail_cache(config.base.thumbnail_cache.clone());
        let outlet = Arc::default();
        let (names, lookup) =
            names::queue(db.clone(), archive.account_id(), owner, Arc::clone(&outlet));
        let files = downloads::queue(downloads::Place {
            config: AccountScopedConfig {
                filters: config.filters.clone(),
                ..config
            },
            owner,
            db: db.clone(),
            account: archive.account_id(),
        });
        let mut this = Self {
            config,
            files,
            archive,
            db,
            owner,
            tracked: Ids::new(),
            excluded: Ids::new(),
            followed: Ids::new(),
            polls: IndexMap::new(),
            stats: Stats::default(),
            delivery: None,
            outlet,
            names,
            lookup: Some(lookup),
            scope: Arc::default(),
            receipt: None,
            replacing: HashSet::new(),
            applied: Applied::default(),
            standalone: None,
            refused: Vec::new(),
            blocked: IndexMap::new(),
        };
        this.reload_scope().await?;
        Ok(this)
    }
    pub fn account_id(&self) -> i32 {
        self.archive.account_id()
    }
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// A handle that applies a scope change to this listener while it runs.
    pub fn scope_reload(&self) -> ScopeReload {
        ScopeReload(self.scope.clone())
    }

    /// The lookup of names that updates left out, once, for a caller of `drive`
    /// or `apply` that serves it with the account's own client. `run` takes it
    /// itself.
    pub fn sender_lookup(&mut self) -> Option<SenderLookup> {
        self.lookup.take()
    }

    /// The downloads of live files, once, for a caller of `drive` or `apply`
    /// that runs them beside it. Until somebody takes them, each file downloads
    /// in turn with its message. `run` takes them itself.
    ///
    /// Only `drive` stores the rest of a long text and releases the webhook
    /// that waits for it. With `apply` alone, only files are recorded.
    pub fn file_downloads(&mut self) -> Option<FileDownloads<'a>> {
        self.files.worker.take()
    }

    fn outlet(&self) -> MutexGuard<'_, delivery::Outlet> {
        self.outlet.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Best-effort viewer events. Subscribers must enforce their own grants.
    pub fn subscribe(&mut self) -> tokio::sync::broadcast::Receiver<Value> {
        self.outlet()
            .local
            .get_or_insert_with(|| tokio::sync::broadcast::channel(256).0)
            .subscribe()
    }
    fn allows(&self, chat: i64, kind: Option<ChatKind>) -> bool {
        let filters = &self.config.filters;
        if filters.whitelist_mode() {
            return filters.chat_ids.contains(&chat) || self.followed.contains(&chat);
        }
        // Updates such as deletions have no type. Never let an excluded
        // stored peer fall through to the explicit-include fallback.
        if self.excluded.contains(&chat) {
            return false;
        }
        if self.tracked.contains(&chat) {
            return true;
        }
        if let Some(kind) = kind {
            return filters.should_backup_chat(chat, kind);
        }
        let folders = filters.folder_snapshot();
        [
            &filters.global.include_ids,
            &filters.private.include_ids,
            &filters.groups.include_ids,
            &filters.channels.include_ids,
            &folders.global_ids,
            &folders.private_ids,
            &folders.group_ids,
            &folders.channel_ids,
        ]
        .iter()
        .any(|s| s.contains(&chat))
    }
    fn skip(&self, chat: i64, topic: Option<i64>) -> bool {
        self.config.base.should_skip_topic(chat, topic)
    }
    fn trim_polls(&mut self) {
        if self.polls.len() > 4096 {
            self.polls.shift_remove_index(0);
        }
    }
    fn remember_poll(&mut self, poll: i64, target: Target) {
        let entry = self.polls.entry(poll).or_insert_with(|| PollTargets {
            targets: vec![],
            fetched: Instant::now(),
        });
        if !entry.targets.contains(&target) {
            entry.targets.push(target)
        }
        self.trim_polls();
    }

    async fn poll(&mut self, update: &ta_telegram::tl::types::UpdateMessagePoll) -> Result<()> {
        let id = update.poll_id;
        let targets = if let (Some(peer), Some(msg)) = (&update.peer, update.msg_id) {
            vec![(marked(peer), msg.into(), update.top_msg_id.map(i64::from))]
        } else {
            if self.polls.get(&id).is_none_or(|p| {
                p.targets.is_empty() && p.fetched.elapsed() >= Duration::from_secs(21600)
            }) {
                let targets = self.poll_targets(id).await?;
                self.polls.insert(
                    id,
                    PollTargets {
                        targets,
                        fetched: Instant::now(),
                    },
                );
                self.trim_polls();
            }
            self.polls[&id].targets.clone()
        };
        let state = wire::poll(update.poll.as_ref(), &update.results);
        let observed = ta_messages::observed_snapshot_states(
            &json!({"poll":ta_messages::extract_media_poll(&state)}),
        );
        for (chat, id, topic) in targets {
            if self.allows(chat, None) && !self.skip(chat, topic) {
                self.stats.snapshots_kept += self.snapshots(chat, id, &observed).await?;
            }
        }
        Ok(())
    }

    /// The messages that a hard delete removed.
    async fn delete(&mut self, known: Option<i64>, ids: &[i32]) -> Result<Vec<(i64, i64)>> {
        let removed = self.delete_each(known, ids).await;
        self.log_refused();
        removed
    }

    async fn delete_each(&mut self, known: Option<i64>, ids: &[i32]) -> Result<Vec<(i64, i64)>> {
        let cfg = &self.config.base.listener;
        let mut removed = Vec::new();
        if !cfg.listen_deletions {
            self.stats.deletions_skipped += ids.len() as u64;
            return Ok(removed);
        }
        if known.is_some_and(|c| !self.allows(c, None)) {
            return Ok(removed);
        }
        for &id in ids {
            self.stats.deletions_received += 1;
            let id = i64::from(id);
            let chat = match known {
                Some(c) => c,
                None => match self.resolve(id).await? {
                    Some(c) => c,
                    None => continue,
                },
            };
            if !self.allows(chat, None) {
                continue;
            }
            // The limiter decides in the deletion's own transaction. A
            // retry meets its stored decision and is not charged again.
            let now = guard::clock();
            let Some(prior) = self.remove(chat, id, now).await? else {
                continue;
            };
            let mut data = json!({"chat_id":chat,"message_id":id});
            let date = match cfg.deletion_mode {
                DeletionMode::Soft => {
                    let date = now.naive_utc().format("%FT%T%.6f").to_string();
                    data["deletion_mode"] = "soft".into();
                    data["deleted_at"] = json!(date);
                    date
                }
                DeletionMode::Hard => {
                    // A file that takes its place just now stays on disk, as
                    // one from before the deletion does. It gets no row.
                    self.files.cancel((chat, id));
                    self.outlet().completed((chat, id), None, None);
                    removed.push((chat, id));
                    data["deletion_mode"] = "hard".into();
                    ta_clock::now().naive_utc().format("%FT%T%.6f").to_string()
                }
            };
            self.stats.deletions_applied += 1;
            self.emit(NotificationType::Delete, chat, data);
            if let Some(mut prior) = prior {
                prior.date = Some(date);
                self.webhook(Hook::MessageDeleted, (chat, id), prior, None)
                    .await;
            }
        }
        Ok(removed)
    }

    fn log_save(&self, msg: Message<'_>, file: Option<&media::Attachment>, edit: bool) {
        if !matches!(
            self.config.base.log_level,
            LogLevel::NotSet | LogLevel::Debug | LogLevel::Info
        ) {
            return;
        }
        let line = if edit {
            "📩 Message stored from an edit"
        } else {
            "📩 New message saved"
        };
        let indicator = match file {
            Some(file) => file.allowed(&self.config.base.media).then_some(file.kind),
            None => msg.metadata_kind(),
        };
        match indicator {
            Some(kind) => ta_say::say!(Info, "listener", "{line} [{kind}]"),
            None => ta_say::say!(Info, "listener", "{line}"),
        }
    }

    async fn message(
        &mut self,
        client: &mut impl Client,
        msg: Message<'_>,
        edit: bool,
        peers: &Peers<'_>,
        envelope: Envelope<'_>,
        receipt: Receipt,
    ) -> Result<()> {
        let (pending, own, batch) = (envelope.pending, envelope.own, envelope.batch);
        let cfg = &self.config.base.listener;
        let chat = msg.chat();
        let service = matches!(msg, Message::Service(_));
        let kind = peers.kind(chat);
        if (service && !cfg.listen_chat_actions)
            || (edit && !cfg.listen_edits)
            || !self.allows(chat, if service { None } else { kind })
            // A service action needs an explicit include for first contact,
            // but a known type can still rule the chat out.
            || kind.is_some_and(|kind| {
                self.config.filters.capture_decision(chat, kind) == CaptureDecision::Excluded
            })
        {
            return Ok(());
        }
        if service {
            self.stats.chat_actions += 1
        } else if !edit {
            self.tracked.insert(chat);
        }
        let topic = msg.topic();
        if self.skip(chat, topic) {
            return Ok(());
        }
        if edit {
            self.stats.edits_received += 1
        } else if !service {
            self.stats.new_messages_received += 1;
            if !cfg.listen_new_messages {
                return Ok(());
            }
        }
        let id = msg.id();
        let pg = self.db.is_postgres();
        let mut row = msg.snapshot(peers, self.owner);
        clean::json(pg, &mut row);
        if !service
            && cfg.listen_reactions
            && let Some(counts) = msg.reactions()
        {
            self.stats.reactions_received += 1;
            let snapshot = Snapshot::new(counts, edit, receipt.at);
            if edit {
                pending.insert((chat, id), snapshot);
            } else {
                pending.entry((chat, id)).or_insert(snapshot);
            }
        }
        // The rest of a long rich message comes later, beside the updates.
        let cut = match msg {
            Message::Regular(m)
                if row["text_may_be_truncated"] == true && self.files.worker.is_none() =>
            {
                Some(driver::Cut::new(m, edit).of(receipt.number, envelope.place))
            }
            _ => None,
        };
        let mut file = media::Attachment::from_message(
            msg,
            self.config.base.media.max_filename_bytes.max(1) as usize,
        );
        let kind = file.as_ref().map(|f| f.kind);
        if let Some(file) = &mut file {
            clean::fix(pg, &mut file.name, 255);
            if let Value::String(mime) = &mut file.attrs["mime_type"] {
                clean::fix(pg, mime, 100);
            }
        }
        let replacing = own.as_deref().unwrap_or(&self.replacing);
        let mut lost = None;
        let (outcome, storage, stored) = loop {
            let media = file.as_ref().map(|f| (f, replacing));
            let how = (edit, cut.as_ref(), lost.is_some());
            match self.save(client, &msg, peers, &row, how, media).await {
                // The message is worth more than its file row and the names in it.
                Err(error) if lost.is_none() && error.refused().is_some() => {
                    lost = error.refused().map(str::to_owned);
                    file = None;
                }
                result => break result?,
            }
        };
        if let Some(code) = lost {
            ta_say::say!(
                Warn,
                "listener",
                "The database refused a detail ({code}). Retried message {id} without the attachment or sender and chat profiles."
            );
        }
        if let Some(name) = stored.as_ref().and_then(|s| s.sender_name.as_ref()) {
            row["sender_name"] = json!(name);
        }
        let stored = stored.as_ref();
        let mut unnamed = stored.map_or_else(Vec::new, |s| self.unnamed(msg, peers, &row, s));
        // The insert has committed. Media and snapshots can fail and
        // replay this same envelope without inserting a second row.
        if !service && matches!(outcome, store::Outcome::Inserted) {
            if edit {
                self.tracked.insert(chat);
                self.stats.edits_stored_as_new += 1;
            } else {
                self.stats.new_messages_saved += 1;
            }
            self.log_save(msg, file.as_ref(), edit);
            // Before the media, which can take minutes or fail. After a gap, an
            // edit comes before its own new message in one envelope.
            let new = |(update, _): &(tl::Update, _)| {
                matches!(classify(update), Event::New(tl::Message::Message(m))
                    if (marked(&m.peer_id), i64::from(m.id)) == (chat, id))
            };
            if self.wants(Hook::MessageNew, chat)
                && (!edit || batch.is_some_and(|batch| batch.0.iter().any(new)))
            {
                // The name is asked for now, not with the viewer's after the media.
                let waits = stored.map_or_else(Vec::new, |s| self.unnamed(msg, peers, &row, s));
                let field = |name| row[name].as_str().map(str::to_owned);
                let message = delivery::Before {
                    sender_id: row["sender_id"].as_i64(),
                    sender_name: field("sender_name"),
                    text: field("text"),
                    media_type: kind.or_else(|| msg.metadata_kind()).map(str::to_owned),
                    outgoing: row["is_outgoing"] == 1,
                    date: Some(msg.date().format("%FT%T+00:00").to_string()),
                    unnamed: !waits.is_empty(),
                    cut: cut.as_ref().map(|cut| cut.request((chat, id))),
                };
                let held = self
                    .webhook(Hook::MessageNew, (chat, id), message, None)
                    .await;
                for mut row in waits.into_iter().filter(|_| held) {
                    row.held = true;
                    self.names.push(row);
                }
            }
        }
        let mut shown = storage
            .clone()
            .filter(|_| edit && matches!(outcome, store::Outcome::Applied { .. }));
        if let Some(storage) = &shown {
            own.unwrap_or(&mut self.replacing).insert(storage.clone());
        }
        let mut failure = None;
        if let (Some(file), Some(storage)) = (file, storage)
            && file.wanted(&self.config, chat)
        {
            if self.files.worker.is_none() {
                self.files
                    .push((chat, id), storage.clone(), Work::File(Box::new(file)));
                shown = Some(storage);
            } else {
                match self.capture(client, (chat, id), &file, &storage).await {
                    Ok(Some(media)) => {
                        if let Some(delivery) = &mut self.delivery {
                            delivery.download(storage, &media);
                        }
                        row["media"] = media;
                    }
                    Ok(None) => {}
                    // The edit is committed. Deliver it now: the retry for the
                    // media row finds the text unchanged and would deliver nothing.
                    Err(e) if edit && e.refused().is_none() => failure = Some(e),
                    Err(e) => self.unless_refused(Err(e), "file row", id)?,
                }
            }
        }
        if matches!(outcome, store::Outcome::Missing) {
            self.stats.edits_skipped += 1;
            return failure.map_or(Ok(()), Err);
        }
        // A file not fetched now: the frame shows the row the archive holds,
        // so subscribers drop the attachment that an edit replaced, as in 9.x.
        // As there, an edit whose row cannot be read goes out without it.
        if let Some(storage) = &shown
            && row.get("media").is_none()
            && let Ok(Some(media)) = self.media_row(storage).await
        {
            row["media"] = media;
        }
        if (!edit || matches!(outcome, store::Outcome::Inserted))
            && let Message::Regular(m) = msg
            && let Some(loc) = ta_assets::map::Location::from_message(chat, m)
        {
            // A picture on disk comes with the event, as in 9.x. For another
            // one Telegram is asked later. It needs no event of its own: the
            // viewer reads its newest messages again every few seconds.
            let (db, config) = (&self.db, &self.config);
            let disk = None::<&ta_telegram::Backup<'_>>;
            let picture = ta_assets::map::Previews::listener()
                .capture(db, self.account_id(), config, disk, loc.clone())
                .await?;
            if let Some(media) = picture {
                row["media"] = media;
            } else {
                let key = format!("map:{chat}:{id}");
                self.files.push((chat, id), key, Work::Map(loc));
            }
        }
        if let Some(poll) = row["raw_data"]["poll"]["id"].as_i64() {
            self.remember_poll(poll, (chat, id, topic));
        }
        let states = ta_messages::observed_snapshot_states(&row["raw_data"]);
        if states != json!({}) {
            match self.snapshots(chat, id, &states).await {
                Ok(kept) => self.stats.snapshots_kept += kept,
                // The edit is committed here too.
                Err(e) if edit && e.refused().is_none() => failure = Some(e),
                Err(e) => self.unless_refused(Err(e), "snapshot", id)?,
            }
        }
        match outcome {
            _ if service => {
                if let Message::Service(event) = msg {
                    // For the chat, not the message: a deletion leaves it alone.
                    let work = Work::Chat(Box::new(event.clone()));
                    self.files
                        .push((chat, 0), format!("chat:{chat}:{id}"), work);
                }
            }
            store::Outcome::Inserted if edit => {}
            _ if !edit => {
                row["version_source"] = "listener".into();
                if row.get("media").is_none() {
                    row["media"] = Value::Null;
                }
                let sender = row["sender_id"]
                    .as_i64()
                    .filter(|id| *id > 0)
                    .map(|id| store::identity(pg, peers, id))
                    .unwrap_or_default();
                for field in ["first_name", "last_name", "username"] {
                    row[field] = sender[field].clone();
                }
                let mut data = json!({"message":row});
                if !unnamed.is_empty() {
                    // A lookup follows. The viewer holds the push for its end.
                    data["name_pending"] = true.into();
                    unnamed.iter_mut().for_each(|r| r.shown = true);
                }
                self.emit(NotificationType::NewMessage, chat, data);
            }
            store::Outcome::Applied {
                preserved,
                mut prior,
            } => {
                prior.cut = cut.as_ref().map(|cut| cut.request((chat, id)));
                let kind = kind.or_else(|| msg.metadata_kind());
                self.edited(msg, &mut row, kind, preserved, Some(prior))
                    .await;
            }
            _ => self.stats.edits_skipped += 1,
        }
        // Only now, so that the message's own event waits for its text.
        if let Some(cut) = cut {
            let name = cut.request((chat, id));
            if !self.files.push((chat, id), name.clone(), Work::Rich(cut)) {
                self.outlet().completed((chat, id), Some(&name), None);
            }
        }
        // Only now, so that no name overtakes the message's own event.
        for row in unnamed {
            self.names.push(row);
        }
        failure.map_or(Ok(()), Err)
    }

    /// Tell the viewer and the webhook about an applied edit.
    async fn edited(
        &mut self,
        msg: Message<'_>,
        row: &mut Value,
        kind: Option<&str>,
        preserved: Option<String>,
        prior: Option<delivery::Before>,
    ) {
        let (chat, id) = (msg.chat(), msg.id());
        let media = row.get_mut("media").map(Value::take).unwrap_or_default();
        let entities = &row["raw_data"]["entities"];
        let new_text = preserved.as_deref().or_else(|| row["text"].as_str());
        let mut data = json!({"chat_id":chat,"message_id":id,"new_text":new_text,
            "edit_date":row["edit_date"],"edit_hide":row["edit_hide"],
            "entities":entities.as_array().filter(|a|!a.is_empty())});
        if preserved.is_some() {
            data.as_object_mut().unwrap().remove("entities");
        }
        if !media.is_null() {
            data["media"] = media;
        }
        self.emit(NotificationType::Edit, chat, data);
        let Some(mut prior) = prior else { return };
        self.stats.edits_applied += 1;
        if self.wants(Hook::MessageEdited, chat) {
            prior.media_type = kind.map(str::to_owned);
            // 9.x sends Telegram's edit time with its UTC offset.
            prior.date = msg.edit_date().map(|d| d.format("%FT%T+00:00").to_string());
            self.webhook(Hook::MessageEdited, (chat, id), prior, new_text)
                .await;
        }
    }

    /// Take over what ended beside the updates.
    async fn finished(&mut self, done: &Done) -> Result<()> {
        let (message, cut, full) = match done {
            Done::File(storage, media) => {
                if let Some(delivery) = &mut self.delivery {
                    delivery.download(storage.clone(), media);
                }
                return Ok(());
            }
            Done::Rich(message, cut, full) => (*message, cut, full),
        };
        let name = cut.request(message);
        // The journal row stays while a later try can bring the text.
        let Some(full) = full else {
            self.outlet().completed(message, Some(&name), None);
            return Ok(());
        };
        let kept = !self.excluded.contains(&message.0);
        let full = full.as_ref().filter(|_| kept);
        let msg = full.map(|m| Message::Regular(m));
        let mut row = msg.map_or(Value::Null, |m| {
            m.snapshot(&Peers::new(&[], &[]), self.owner)
        });
        clean::json(self.db.is_postgres(), &mut row);
        let mut filled = self.fill_text(message, cut, msg, &row).await;
        let refused = filled.as_ref().err().and_then(Error::refused);
        let refused = refused.map(str::to_owned);
        if refused.is_some() {
            // The cut text stays. Only its journal row goes.
            filled = self.fill_text(message, cut, None, &Value::Null).await;
        }
        // After any other error the held webhook waits for the next try.
        let outcome = filled?;
        // It gets the whole text, also when a newer edit has replaced that text
        // in the archive since. A refused text stays out, and so does the rest
        // of one that an edit has removed.
        let kept = refused.is_none() && !matches!(outcome, store::Outcome::Removed);
        let text = row["text"].as_str().filter(|_| kept);
        self.outlet().completed(message, Some(&name), text);
        if let Some(code) = refused {
            set_aside("telegram_archive.listener", "text", message.1, &code);
            self.stats.errors += 1;
        }
        let Some(msg) = msg else { return Ok(()) };
        let (preserved, prior) = match outcome {
            store::Outcome::Applied { preserved, prior } => (preserved, Some(prior)),
            // The event of this edit had the cut text. That of a new message
            // needs none: the viewer reads its newest messages again.
            store::Outcome::Completed if cut.edit => (None, None),
            _ => return Ok(()),
        };
        self.edited(msg, &mut row, msg.metadata_kind(), preserved, prior)
            .await;
        Ok(())
    }

    /// Download the file in turn, for a caller that runs no downloads.
    async fn capture(
        &self,
        client: &mut impl Client,
        message: (i64, i64),
        file: &media::Attachment,
        storage: &str,
    ) -> Result<Option<Value>> {
        let place = self.files.worker.as_ref().map(FileDownloads::place);
        let files = downloads::Inline(tokio::sync::Mutex::new(client));
        let Some(place) = place else { return Ok(None) };
        let Some(saved) = file.fetch(place, &files, message, None).await else {
            return Ok(None);
        };
        let row = place.record(message, file, storage, &saved).await?;
        file.still(place, &files, message, &saved).await;
        Ok(row)
    }

    /// The names this stored row lacks and the update does not carry: its
    /// sender's, and that of the person its service line is about.
    fn unnamed(
        &mut self,
        msg: Message<'_>,
        peers: &Peers<'_>,
        row: &Value,
        stored: &store::Stored,
    ) -> Vec<names::Unnamed> {
        let sender = row["sender_id"].as_i64().unwrap_or_default();
        // Ask for a channel only if the archive has no title for it either.
        let channel = |id| id < -1_000_000_000_000 && stored.sender_name.is_none();
        let unknown = |id: &i64| (*id > 0 || channel(*id)) && peers.identity(*id).is_null();
        let by_name = row["sender_name"].is_null().then_some(sender);
        let by_name = by_name.filter(unknown);
        let by_line = msg.subject().filter(|_| stored.own_text).filter(unknown);
        let people = [by_name, by_line.filter(|id| by_name != Some(*id))];
        let place = |user| {
            Some(names::Unnamed {
                user,
                chat: msg.chat(),
                message: msg.id(),
                sender,
                created: stored.created,
                service: msg.service().cloned(),
                shown: false,
                held: false,
                request: 0,
                _place: self.names.place()?,
            })
        };
        people.into_iter().flatten().filter_map(place).collect()
    }

    /// Apply one whole envelope in wire order. Coalesce reactions within it,
    /// then commit them before allowing the caller to checkpoint the envelope.
    /// A caller retries by passing the same envelope again. The retry keeps
    /// the first receipt time and replacements; any other envelope starts fresh.
    /// The envelope that a driven source holds keeps its own state.
    pub async fn apply(&mut self, client: &mut impl Client, batch: &UpdateAndPeers) -> Result<()> {
        let id = driver::digest(batch);
        let (receipt, mut replacing) = match self.standalone.take() {
            Some((held, receipt, replacing)) if held == id => (receipt, replacing),
            _ => (Receipt::new(Utc::now().naive_utc()), HashSet::new()),
        };
        let result = self
            .apply_envelope(client, batch, receipt, None, Some(&mut replacing))
            .await;
        if result.is_err() {
            self.standalone = Some((id, receipt, replacing));
        }
        result
    }

    async fn apply_envelope(
        &mut self,
        client: &mut impl Client,
        batch: &UpdateAndPeers,
        receipt: Receipt,
        window: Option<&mut Pending>,
        own: Option<&mut HashSet<String>>,
    ) -> Result<()> {
        let driven = own.is_none();
        let held = driven.then(|| std::mem::take(&mut self.applied));
        let mut done = held.unwrap_or_default();
        let mut before = self.stats.clone();
        let result = self.dispatch(client, batch, receipt, window, own, &mut done);
        if let Err(e) = result.await {
            if driven {
                before = done.stats.get_or_insert(before).clone();
                self.applied = done;
            }
            self.stats = Stats {
                // Inserts commit before media and snapshots. A retry
                // finds those rows and cannot count them again.
                new_messages_saved: self.stats.new_messages_saved,
                edits_stored_as_new: self.stats.edits_stored_as_new,
                // A capacity drain can commit older, checkpointed work
                // even when the current envelope then fails.
                reactions_applied: self.stats.reactions_applied,
                // The retry reuses the deletion decisions, so it counts none.
                operations_discarded: self.stats.operations_discarded,
                rate_limit_trips: self.stats.rate_limit_trips,
                last_rate_limit: self.stats.last_rate_limit,
                errors: self.stats.errors.max(before.errors + 1),
                last_update: self.stats.last_update,
                ..before
            };
            return Err(e);
        }
        Ok(())
    }

    async fn dispatch(
        &mut self,
        client: &mut impl Client,
        batch: &UpdateAndPeers,
        receipt: Receipt,
        mut window: Option<&mut Pending>,
        mut own: Option<&mut HashSet<String>>,
        done: &mut Applied,
    ) -> Result<()> {
        let peers = Peers::new(&batch.1, &batch.2);
        let pending = &mut done.pending;
        for (update, _) in batch.0.iter().skip(done.updates) {
            self.stats.last_update = Some(Utc::now());
            let cfg = &self.config.base.listener;
            let outcome: Result<()> = async {
                match classify(update) {
                    Event::New(tl::Message::Message(m)) => {
                        self.message(
                            client,
                            Message::Regular(m),
                            false,
                            &peers,
                            Envelope {
                                pending: &mut *pending,
                                own: own.as_deref_mut(),
                                batch: Some(batch),
                                place: done.updates,
                            },
                            receipt,
                        )
                        .await?
                    }
                    Event::Edit(tl::Message::Message(m)) => {
                        self.message(
                            client,
                            Message::Regular(m),
                            true,
                            &peers,
                            Envelope {
                                pending: &mut *pending,
                                own: own.as_deref_mut(),
                                batch: Some(batch),
                                place: done.updates,
                            },
                            receipt,
                        )
                        .await?
                    }
                    Event::Service(m) => {
                        self.message(
                            client,
                            Message::Service(m),
                            false,
                            &peers,
                            Envelope {
                                pending: &mut *pending,
                                own: own.as_deref_mut(),
                                batch: Some(batch),
                                place: done.updates,
                            },
                            receipt,
                        )
                        .await?
                    }
                    Event::Delete { channel, ids } => {
                        let chat = channel
                            .map(|c| {
                                PeerId::channel(c)
                                    .and_then(PeerId::bot_api_dialog_id)
                                    .ok_or(Error::Invalid)
                            })
                            .transpose()?;
                        // One at a time: a new try goes on after the last deleted
                        // one, whose decision the limiter can have forgotten by then.
                        for &id in ids.iter().skip(done.deleted) {
                            let removed = self.delete_each(chat, &[id]).await;
                            if removed.is_err() {
                                self.log_refused();
                            }
                            // A hard delete also removed the message's journaled snapshot.
                            for key in removed? {
                                pending.shift_remove(&key);
                                if let Some(window) = window.as_deref_mut() {
                                    window.shift_remove(&key);
                                }
                            }
                            done.deleted += 1;
                            done.stats = Some(self.stats.clone());
                        }
                        self.log_refused();
                    }
                    Event::Pins { peer, pinned, ids } => {
                        let chat = peer.bot_api_dialog_id().ok_or(Error::Invalid)?;
                        if self.allows(chat, None) {
                            self.stats.pins += ids.len() as u64;
                            for &id in ids {
                                self.pin(chat, id.into(), pinned).await?
                            }
                            self.emit(
                                NotificationType::Pin,
                                chat,
                                json!({"chat_id":chat,"message_ids":ids,"pinned":pinned}),
                            );
                        }
                    }
                    Event::Reactions(r) if cfg.listen_reactions => {
                        let chat = marked(&r.peer);
                        if self.allows(chat, None)
                            && !self.skip(chat, r.top_msg_id.map(i64::from))
                            && let Some(counts) = wire::counts(&r.reactions)
                        {
                            self.stats.reactions_received += 1;
                            pending.insert(
                                (chat, r.msg_id.into()),
                                Snapshot::new(counts, true, receipt.at),
                            );
                        }
                    }
                    Event::Poll(p) if cfg.listen_edits => self.poll(p).await?,
                    _ => {}
                }
                Ok(())
            }
            .await;
            let id = match classify(update) {
                Event::New(m) | Event::Edit(m) => m.id(),
                Event::Service(m) => m.id,
                _ => 0,
            };
            // A refused update is done too: a new try must not meet it again.
            self.unless_refused(outcome, "message", id.into())?;
            done.updates += 1;
            done.deleted = 0;
            done.stats = Some(self.stats.clone());
        }
        for snapshot in pending.values_mut() {
            snapshot.counts = clean::reactions(self.db.is_postgres(), &snapshot.counts);
        }
        if let Some(window) = window {
            self.stage_reactions(client, window, pending.clone()).await
        } else {
            self.settle(client, pending).await
        }
    }

    /// Write these reactions together, or one message at a time when the
    /// database refuses a value, so that only the refused one is set aside.
    async fn settle(&mut self, client: &mut impl Client, pending: &Pending) -> Result<()> {
        match self.flush(client, pending.iter()).await {
            Err(error) if error.refused().is_some() => {}
            result => return result,
        }
        for entry in pending {
            let result = self.flush(client, std::iter::once(entry)).await;
            self.unless_refused(result, "reaction", entry.0.1)?;
        }
        Ok(())
    }

    /// Log and count a refused value. Every other error stays one.
    fn unless_refused(&mut self, result: Result<()>, what: &str, message: i64) -> Result<()> {
        let Some(code) = result.as_ref().err().and_then(Error::refused) else {
            return result;
        };
        set_aside("telegram_archive.listener", what, message, code);
        self.stats.errors += 1;
        Ok(())
    }

    async fn flush<'s>(
        &mut self,
        client: &mut impl Client,
        pending: impl Iterator<Item = (&'s (i64, i64), &'s Snapshot)>,
    ) -> Result<()> {
        let mut writer = self.archive.listener();
        let mut snapshots = IndexMap::new();
        let pg = self.db.is_postgres();
        for (&(chat, id), snapshot) in pending {
            // A journaled reaction may predate a restart or scope reload.
            if self.excluded.contains(&chat) {
                continue;
            }
            writer
                .dispatch(
                    client,
                    &peer(chat),
                    Update::Reactions(id, snapshot.counts.clone()),
                    snapshot.at,
                )
                .await?;
            snapshots.insert((chat, id), clean::reactions(pg, &snapshot.counts));
        }
        // The writer decides under its lock, as 9.x frames its in-lock outcome.
        for (chat, id) in writer.flush(ta_clock::now().naive_utc()).await? {
            let Some(counts) = snapshots.get(&(chat, id)) else {
                continue;
            };
            // A newer backup observation can supersede a snapshot, and the
            // writer skips it under the account lock. A message deleted
            // meanwhile has nothing to show. Publish neither. A failed read
            // cannot tell, so publish the committed write rather than lose it.
            if let Ok(None | Some(true)) = self.reaction_changed(chat, id, counts).await {
                continue;
            }
            let mut reactions = Vec::new();
            for (emoji, count) in counts {
                reactions.push(json!({"emoji":emoji,"count":count}));
            }
            self.stats.reactions_applied += 1;
            self.emit(
                NotificationType::Reaction,
                chat,
                json!({"chat_id":chat,"message_id":id,"reactions":reactions}),
            );
        }
        Ok(())
    }
}

fn peer(id: i64) -> User {
    User {
        id,
        first_name: String::new(),
    }
}
