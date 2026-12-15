// SPDX-License-Identifier: GPL-3.0-or-later
//! Account-scoped realtime capture. Open one listener per authorized account.
//! Only the Telegram envelope advances update state. Live writes never advance
//! the backup history cursor, including when an edit fills a missing message.
#![forbid(unsafe_code)]

mod delivery;
mod driver;
mod media;
mod reactions;
mod store;
mod wire;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use reactions::{Pending, Snapshot};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};
use ta_backup::{Archive, Client, Update, User};
use ta_config::{AccountScopedConfig, ChatKind, DeletionMode, Ids};
use ta_db::Database;
use ta_notify::{event_webhook::Event as Hook, realtime::NotificationType};
use ta_telegram::{Event, PeerId, UpdateAndPeers, classify, tl::enums as tl};
use tokio::time::{Duration, Instant};
use wire::{Message, Peers, marked};

pub use delivery::DisabledDelivery;
pub use driver::Source;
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
    #[error("invalid listener account or update")]
    Invalid,
    #[error(transparent)]
    Writer(#[from] ta_backup::Error),
    #[error(transparent)]
    Telegram(#[from] ta_telegram::Error),
}

impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Database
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

#[derive(Default, Clone)]
struct Window {
    times: VecDeque<DateTime<Utc>>,
    blocked_at: Option<DateTime<Utc>>,
}

impl Window {
    fn allow(
        &mut self,
        now: DateTime<Utc>,
        seconds: i64,
        threshold: i64,
        stats: &mut Stats,
    ) -> bool {
        let recent = |t: DateTime<Utc>| now.signed_duration_since(t);
        if self
            .blocked_at
            .is_some_and(|t| recent(t).num_seconds() < seconds)
        {
            stats.operations_discarded += 1;
            return false;
        }
        self.blocked_at = None;
        while self.times.front().is_some_and(|&t| {
            recent(t) > chrono::TimeDelta::try_seconds(seconds).unwrap_or(chrono::TimeDelta::MAX)
        }) {
            self.times.pop_front();
        }
        self.times.push_back(now);
        if self.times.len() as i64 <= threshold {
            return true;
        }
        self.blocked_at = Some(now);
        stats.last_rate_limit = Some(now);
        stats.operations_discarded += 1;
        stats.rate_limit_trips += 1;
        false
    }
}

struct PollTargets {
    targets: Vec<Target>,
    fetched: Instant,
}

pub struct Listener<'a> {
    config: AccountScopedConfig<'a>,
    archive: Archive,
    telegram: Option<ta_telegram::Backup<'a>>,
    previews: ta_assets::map::Previews,
    db: Database,
    owner: i64,
    tracked: Ids,
    followed: Ids,
    windows: HashMap<i64, Window>,
    polls: IndexMap<i64, PollTargets>,
    stats: Stats,
    delivery: Option<delivery::Delivery>,
    notify: Option<tokio::sync::broadcast::Sender<Value>>,
    scope: Arc<tokio::sync::Notify>,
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
        .deduplicate_media(config.base.deduplicate_media);
        let mut this = Self {
            config,
            archive,
            telegram: None,
            previews: ta_assets::map::Previews::listener(),
            db,
            owner,
            tracked: Ids::new(),
            followed: Ids::new(),
            windows: HashMap::new(),
            polls: IndexMap::new(),
            stats: Stats::default(),
            delivery: None,
            notify: None,
            scope: Arc::default(),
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

    /// Best-effort viewer events. Subscribers must enforce their own grants.
    pub fn subscribe(&mut self) -> tokio::sync::broadcast::Receiver<Value> {
        self.notify
            .get_or_insert_with(|| tokio::sync::broadcast::channel(256).0)
            .subscribe()
    }
    fn allows(&self, chat: i64, kind: Option<ChatKind>) -> bool {
        let filters = &self.config.filters;
        if filters.whitelist_mode() {
            return filters.chat_ids.contains(&chat) || self.followed.contains(&chat);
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

    async fn delete(&mut self, known: Option<i64>, ids: &[i32]) -> Result<()> {
        let cfg = &self.config.base.listener;
        if !cfg.listen_deletions {
            self.stats.deletions_skipped += ids.len() as u64;
            return Ok(());
        }
        if known.is_some_and(|c| !self.allows(c, None)) {
            return Ok(());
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
            let now = ta_clock::now();
            if !self.windows.entry(chat).or_default().allow(
                now,
                cfg.mass_operation_window_seconds,
                cfg.mass_operation_threshold,
                &mut self.stats,
            ) {
                continue;
            }
            let mut data = json!({"chat_id":chat,"message_id":id});
            let prior = self.remove(chat, id, now.naive_utc()).await?;
            let date = match cfg.deletion_mode {
                DeletionMode::Soft => {
                    let date = now.naive_utc().format("%FT%T%.6f").to_string();
                    data["deletion_mode"] = "soft".into();
                    data["deleted_at"] = json!(date);
                    date
                }
                DeletionMode::Hard => {
                    data["deletion_mode"] = "hard".into();
                    ta_clock::now().naive_utc().format("%FT%T%.6f").to_string()
                }
            };
            self.stats.deletions_applied += 1;
            self.emit(NotificationType::Delete, chat, data).await;
            if let Some(prior) = prior {
                self.webhook(Hook::MessageDeleted, chat, id, prior, Some(&date), None)
                    .await;
            }
        }
        Ok(())
    }

    async fn message(
        &mut self,
        client: &mut impl Client,
        msg: Message<'_>,
        edit: bool,
        peers: &Peers<'_>,
        pending: &mut Pending,
    ) -> Result<()> {
        let cfg = &self.config.base.listener;
        let chat = msg.chat();
        let service = matches!(msg, Message::Service(_));
        if (service && !cfg.listen_chat_actions)
            || (edit && !cfg.listen_edits)
            || !self.allows(chat, if service { None } else { peers.kind(chat) })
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
        let mut row = msg.snapshot(peers, self.owner);
        if !service
            && cfg.listen_reactions
            && let Some(counts) = msg.reactions()
        {
            self.stats.reactions_received += 1;
            let snapshot = Snapshot::new(counts, edit);
            if edit {
                pending.insert((chat, id), snapshot);
            } else {
                pending.entry((chat, id)).or_insert(snapshot);
            }
        }
        if row["text_may_be_truncated"] == true
            && let Some(full) = self.complete(msg).await
        {
            // Keep the original event's timestamp, peer, topic and flags.
            let completed = Message::Regular(&full).snapshot(peers, self.owner);
            row["text"] = completed["text"].clone();
            row["text_may_be_truncated"] = completed["text_may_be_truncated"].clone();
            for key in ["entities", "rich_message"] {
                row["raw_data"][key] = completed["raw_data"][key].clone();
            }
        }
        let file = media::Attachment::from_message(
            msg,
            self.config.base.media.max_filename_bytes.max(1) as usize,
        );
        let kind = file.as_ref().map(|f| f.kind);
        let (outcome, storage) = self
            .save(client, &msg, peers, &row, edit, file.as_ref())
            .await?;
        if let (Some(file), Some(storage)) = (file, storage)
            && let Some(media) = self.capture(client, msg, file, &storage).await?
        {
            if let Some(delivery) = &mut self.delivery {
                delivery.download(storage, &media);
            }
            row["media"] = media;
        }
        if matches!(outcome, store::Outcome::Missing) {
            self.stats.edits_skipped += 1;
            return Ok(());
        }
        if (!edit || matches!(outcome, store::Outcome::Inserted))
            && let Message::Regular(m) = msg
            && let Some(loc) = ta_assets::map::Location::from_message(chat, m)
            && let Some(media) = self
                .previews
                .capture(
                    &self.db,
                    self.archive.account_id(),
                    &self.config,
                    self.telegram.as_ref(),
                    loc,
                )
                .await?
        {
            row["media"] = media;
        }
        if let Some(poll) = row["raw_data"]["poll"]["id"].as_i64() {
            self.remember_poll(poll, (chat, id, topic));
        }
        let states = ta_messages::observed_snapshot_states(&row["raw_data"]);
        if states != json!({}) {
            self.stats.snapshots_kept += self.snapshots(chat, id, &states).await?;
        }
        match outcome {
            _ if service => {
                if let (Message::Service(event), Some(source)) = (msg, self.telegram) {
                    let capture = ta_assets::avatar::Capture {
                        db: &self.db,
                        account: self.account_id(),
                        owner: self.owner,
                        scope: &self.config,
                    };
                    capture
                        .chat_action(source.with_retry(ta_telegram::Retry::default()), event)
                        .await;
                }
            }
            store::Outcome::Inserted if edit => {
                self.tracked.insert(chat);
                self.stats.edits_stored_as_new += 1;
            }
            _ if !edit => {
                self.stats.new_messages_saved += 1;
                row["version_source"] = "listener".into();
                if row.get("media").is_none() {
                    row["media"] = Value::Null;
                }
                let sender = row["sender_id"]
                    .as_i64()
                    .filter(|id| *id > 0)
                    .map(|id| peers.identity(id))
                    .unwrap_or_default();
                for field in ["first_name", "last_name", "username"] {
                    row[field] = sender[field].clone();
                }
                self.emit(NotificationType::NewMessage, chat, json!({"message":row}))
                    .await;
            }
            store::Outcome::Applied {
                preserved,
                mut prior,
            } => {
                self.stats.edits_applied += 1;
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
                self.emit(NotificationType::Edit, chat, data).await;
                if self.wants(Hook::MessageEdited, chat) {
                    prior.media_type = kind.or_else(|| msg.metadata_kind()).map(str::to_owned);
                    // 9.x sends Telegram's edit time with its UTC offset.
                    let date = msg.edit_date().map(|d| d.format("%FT%T+00:00").to_string());
                    self.webhook(
                        Hook::MessageEdited,
                        chat,
                        id,
                        prior,
                        date.as_deref(),
                        new_text,
                    )
                    .await;
                }
            }
            _ => self.stats.edits_skipped += 1,
        }
        Ok(())
    }

    /// Apply one whole envelope in wire order. Coalesce reactions within it,
    /// then commit them before allowing the caller to checkpoint the envelope.
    pub async fn apply(&mut self, client: &mut impl Client, batch: &UpdateAndPeers) -> Result<()> {
        self.apply_envelope(client, batch, None).await
    }

    async fn apply_envelope(
        &mut self,
        client: &mut impl Client,
        batch: &UpdateAndPeers,
        window: Option<&mut Pending>,
    ) -> Result<()> {
        // A failed write must not spend the retry's deletion budget.
        let saved = batch
            .0
            .iter()
            .any(|(update, _)| matches!(classify(update), Event::Delete { .. }))
            .then(|| self.windows.clone());
        let before = self.stats.clone();
        if let Err(e) = self.dispatch(client, batch, window).await {
            if let Some(windows) = saved {
                self.windows = windows;
            }
            self.stats = Stats {
                // A capacity drain can commit older, checkpointed work
                // even when the current envelope then fails.
                reactions_applied: self.stats.reactions_applied,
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
        window: Option<&mut Pending>,
    ) -> Result<()> {
        let peers = Peers::new(&batch.1, &batch.2);
        let mut pending = IndexMap::new();
        for (update, _) in &batch.0 {
            self.stats.last_update = Some(Utc::now());
            let cfg = &self.config.base.listener;
            match classify(update) {
                Event::New(tl::Message::Message(m)) => {
                    self.message(client, Message::Regular(m), false, &peers, &mut pending)
                        .await?
                }
                Event::Edit(tl::Message::Message(m)) => {
                    self.message(client, Message::Regular(m), true, &peers, &mut pending)
                        .await?
                }
                Event::Service(m) => {
                    self.message(client, Message::Service(m), false, &peers, &mut pending)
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
                    self.delete(chat, ids).await?;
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
                        )
                        .await;
                    }
                }
                Event::Reactions(r) if cfg.listen_reactions => {
                    let chat = marked(&r.peer);
                    if self.allows(chat, None)
                        && !self.skip(chat, r.top_msg_id.map(i64::from))
                        && let Some(counts) = wire::counts(&r.reactions)
                    {
                        self.stats.reactions_received += 1;
                        pending.insert((chat, r.msg_id.into()), Snapshot::new(counts, true));
                    }
                }
                Event::Poll(p) if cfg.listen_edits => self.poll(p).await?,
                _ => {}
            }
        }
        if let Some(window) = window {
            self.stage_reactions(client, window, pending).await
        } else {
            self.flush(client, pending.iter(), false).await
        }
    }

    async fn flush<'s>(
        &mut self,
        client: &mut impl Client,
        pending: impl Iterator<Item = (&'s (i64, i64), &'s Snapshot)>,
        journaled: bool,
    ) -> Result<()> {
        let mut writer = self.archive.listener();
        let mut changes = IndexMap::new();
        for (&(chat, id), snapshot) in pending {
            let counts = &snapshot.counts;
            if self.reaction_changed(chat, id, counts).await? {
                for (emoji, _) in counts {
                    if let Some(doc) = ta_messages::custom_emoji_reaction_id(emoji) {
                        self.note_emoji(doc).await?
                    }
                }
                changes.insert((chat, id), counts);
            }
            writer
                .dispatch(
                    client,
                    &peer(chat),
                    Update::Reactions(id, counts.clone()),
                    snapshot.at,
                )
                .await?;
        }
        writer.flush(ta_clock::now().naive_utc()).await?;
        for ((chat, id), counts) in changes {
            // A newer backup observation can supersede a queued snapshot.
            // The writer skips it under the account lock. Don't publish it.
            if journaled && self.reaction_changed(chat, id, counts).await? {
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
            )
            .await;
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn limiter_includes_window_edge_and_block_does_not_slide() {
        let start = DateTime::from_timestamp(100, 0).unwrap();
        let mut window = Window::default();
        let mut stats = Stats::default();
        let mut allowed = |offset| {
            window.allow(
                start + chrono::TimeDelta::seconds(offset),
                30,
                2,
                &mut stats,
            )
        };
        assert!(allowed(0));
        assert!(allowed(1));
        assert!(!allowed(30));
        assert!(!allowed(59));
        assert!(allowed(60));
        assert_eq!(stats.rate_limit_trips, 1);
        assert_eq!(stats.operations_discarded, 2);
        assert_eq!(
            stats.last_rate_limit,
            Some(start + chrono::TimeDelta::seconds(30))
        );
    }
}
