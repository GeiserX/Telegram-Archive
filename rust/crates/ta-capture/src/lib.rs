// SPDX-License-Identifier: GPL-3.0-or-later
//! Account-scoped, incremental Telegram capture. See [sweep].
#![forbid(unsafe_code)]

mod dialogs;
mod mapping;
mod migrations;
mod progress;
#[macro_use]
mod store;
mod failures;
mod forwards;
mod topics;
mod transport;
mod wire;
pub use wire::{giveaway_until, rich as rich_message, service_action};

use chrono::Utc;
use dialogs::{Catalog, Dialog};
pub use forwards::{name_forwards, session_names, unnamed_forwards};
pub use mapping::{
    Attachment, Extra, Mapped, Names, convert, map_content, names, preview_file, profiles, topic,
};
use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    num::NonZeroUsize,
    path::Path,
    time::Duration,
};
use store::Store;
use ta_assets::map::{Location, Previews};
use ta_backup::{
    Archive, Client, Document, Error, Folder, ForumTopic, HistoryMetadata, Message, Result,
    Running, SharedDialog, SharedKind, User,
};
use ta_config::AccountScopedConfig;
use ta_db::Database;
use ta_telegram::{Account, PeerRef, tl::enums as e};
use tokio::time::Instant;
use transport::Source;
pub use transport::{
    RefreshPolicy, download_failed, passing as refresh_failure_passes, refreshable, refreshed,
    stopped_early, timed_out, unavailable,
};

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error(transparent)]
    Archive(#[from] Error),
    /// The cause, from [`reason`].
    #[error("Telegram read failed: {0}")]
    Telegram(String),
    #[error("Telegram rate limit exceeded, retry after {seconds} seconds")]
    Flood { seconds: u32 },
    /// 9.14.2's words (telegram_backup.py:1272) and its login page.
    #[error("{}", ta_backup::SIGN_IN)]
    Unauthorized,
}

impl From<ta_telegram::Error> for CaptureError {
    fn from(error: ta_telegram::Error) -> Self {
        match error {
            ta_telegram::Error::Flood { seconds, .. } => Self::Flood { seconds },
            ta_telegram::Error::Unauthorized | ta_telegram::Error::CodeExpired => {
                Self::Unauthorized
            }
            error => Self::Telegram(reason(&error)),
        }
    }
}

/// The cause of a Telegram failure in words fit for the log.
pub fn reason(error: &ta_telegram::Error) -> String {
    match error {
        ta_telegram::Error::SessionCandidate { .. } => "the session file is not usable".into(),
        error => error.describe(),
    }
}

/// Counts for this sweep across all capture passes.
#[derive(Default, Debug)]
pub struct Report {
    pub account_id: i32,
    pub dialogs: usize,
    /// Marked peers whose final history page was accessible and stored in this
    /// sweep.
    pub completed: Vec<i64>,
    /// Marked peers whose chat row is saved but whose history failed.
    pub unfinished: Vec<i64>,
    /// New rows committed by the history writer.
    pub messages: usize,
    /// Rows processed, including already-known rows encountered on replay.
    pub messages_read: usize,
    pub downloads: usize,
    pub topics: usize,
    pub unresolved: usize,
    pub inaccessible: usize,
    /// Set while the backup runs. The caller ends it after its last step.
    pub running: Option<Running>,
}

/// BATCH_SIZE. As in 9.x, zero or less writes every message at once.
fn batch_size(setting: i64) -> Option<NonZeroUsize> {
    NonZeroUsize::new(setting.max(1).try_into().ok()?)
}

/// Messages that failed in this run, by chat and ID. A message is given up only
/// after it fails in two runs, so every repeat inside one run shares this.
pub type Held = HashSet<(i64, i64)>;

/// The archive as the settings of this account describe it.
async fn open(
    db: Database,
    config: &AccountScopedConfig<'_>,
    owner: i64,
) -> ta_backup::Result<Archive> {
    let index = u32::try_from(config.account.index).map_err(|_| Error::Invalid)?;
    let media = config.base.media_path.clone();
    let archive = Archive::open(db, media, owner, index, &config.account.label).await?;
    Ok(archive
        .deduplicate_media(config.base.deduplicate_media)
        .thumbnail_cache(config.base.thumbnail_cache.clone())
        .backup_path(config.base.backup_path.clone()))
}

/// Run once per account, serially. The caller owns the authorized account and
/// migrated database. The account's retry policy applies to every page/chunk.
pub async fn sweep(
    db: Database,
    account: &Account,
    mut config: AccountScopedConfig<'_>,
    held: &mut Held,
) -> std::result::Result<Report, CaptureError> {
    let e::User::User(me) = account.me() else {
        return Err(Error::Invalid.into());
    };
    if me.bot || me.id <= 0 {
        return Err(Error::Invalid.into());
    }
    let batch = batch_size(config.base.batch_size).ok_or(Error::Invalid)?;
    let archive = open(db.clone(), &config, me.id).await?;
    let store = Store {
        db,
        account: archive.account_id(),
    };
    normalize_capture(&mut config, &store.chat_kinds().await?);
    let source = account.backup();
    let followed = store
        .followed(config.base.follow_chat_migrations)
        .await
        .unwrap_or_else(|_| {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Could not load followed migrations."
            );
            Default::default()
        });
    let running = archive.begin(Utc::now().naive_utc()).await?;
    let listing = dialogs::discover(source, &config, me.id, followed, &store);
    let (running, catalog) = listed(running, listing).await?;
    let mut client = TelegramClient::new(source, store, config, me.id, catalog, batch);
    client.report.running = Some(running);
    client.finish(&archive, held).await
}

/// A backup that cannot list its chats is over.
async fn listed(
    running: Running,
    listing: impl Future<Output = std::result::Result<Catalog, CaptureError>>,
) -> std::result::Result<(Running, Catalog), CaptureError> {
    match listing.await {
        Ok(catalog) => Ok((running, catalog)),
        Err(e) => {
            running.end().await;
            Err(e)
        }
    }
}

impl Report {
    /// Clear the in-progress flag of this backup.
    pub async fn end(&mut self) {
        if let Some(running) = self.running.take() {
            running.end().await;
        }
    }
}

fn broken_links(met: usize) {
    ta_say::say!(
        Warn,
        "telegram_backup",
        "This run met {met} downloaded media file(s) whose link into media/_shared points at nothing. An archive can hold more: run `archive-tg check-media` to count them, then `archive-tg check-media --repair` to restore them."
    );
}

fn normalize_capture(config: &mut AccountScopedConfig<'_>, chats: &[(i64, String)]) {
    let archived = chats.iter().map(|(id, _)| *id).collect();
    let (corrected, unresolved) = config.normalize_filter_ids(&archived);
    let mut excluded = ta_config::Ids::new();
    if !config.whitelist_mode() {
        for (id, kind) in chats {
            let kind = ta_config::ChatKind::archived(kind, false);
            if config.explicitly_excluded(*id, kind) {
                excluded.insert(*id);
            }
        }
    }
    let (skips, excludes, priorities) = config
        .account
        .filters
        .conflicting_entries(&archived, &excluded);
    if skips > 0 && config.base.media.download_media {
        let noun = if skips == 1 { "entry" } else { "entries" };
        ta_say::say!(
            Warn,
            "telegram_backup",
            "{skips} {noun} in SKIP_MEDIA_CHAT_IDS could not be corrected because another entry uses the same number. Media for the matching archived chat may still be downloaded. To skip it, write its full ID as shown in the archive."
        );
    }
    if excludes > 0 && !config.whitelist_mode() {
        let noun = if excludes == 1 { "entry" } else { "entries" };
        ta_say::say!(
            Warn,
            "telegram_backup",
            "{excludes} {noun} in the exclude lists could not be corrected because another entry uses the same number. The matching archived chat may still be eligible for backup. To exclude it, write its full ID as shown in the archive in the matching list."
        );
    }
    if priorities > 0 {
        let noun = if priorities == 1 { "entry" } else { "entries" };
        ta_say::say!(
            Warn,
            "telegram_backup",
            "{priorities} {noun} in PRIORITY_CHAT_IDS could not be corrected because another entry uses the same number. To give the matching archived chat priority, write its full ID as shown in the archive."
        );
    }
    if corrected > 0 {
        ta_say::say!(
            Warn,
            "telegram_backup",
            "Capture filters: auto-corrected {corrected} configured ID(s)."
        );
    }
    if unresolved > 0 {
        ta_say::say!(
            Info,
            "telegram_backup",
            "Capture filters: {unresolved} configured ID(s) not in the archive yet."
        );
    }
}

/// Transfer a gap attachment with reference checks and the media parallel policy.
pub async fn download_attachment(
    source: ta_telegram::Backup<'_>,
    peer: PeerRef,
    message: i64,
    file: &Attachment,
    config: &ta_config::MediaConfig,
) -> Result<Vec<u8>> {
    let temp = tempfile::tempdir()?;
    let path = temp.path().join("payload");
    download_attachment_to(source, peer, message, file, config, &path).await?;
    read_attachment(&path, file.download.expected_bytes).await
}

// Only callers explicitly requesting the original byte API need this copy.
async fn read_attachment(path: &Path, expected: Option<u64>) -> Result<Vec<u8>> {
    let bytes = tokio::fs::read(path).await.map_err(|_| Error::Client)?;
    if Some(bytes.len() as u64) != expected {
        return Err(Error::Client);
    }
    Ok(bytes)
}

/// File-backed gap transfer. The caller owns a fresh, absent destination
/// and its cleanup, as for [Client::download_to].
pub async fn download_attachment_to(
    source: ta_telegram::Backup<'_>,
    peer: PeerRef,
    message: i64,
    file: &Attachment,
    config: &ta_config::MediaConfig,
    path: &Path,
) -> Result<()> {
    gap_transfer(&source, peer, message, file, config, path).await
}

async fn gap_transfer(
    source: &impl Source,
    peer: PeerRef,
    message: i64,
    file: &Attachment,
    config: &ta_config::MediaConfig,
    path: &Path,
) -> Result<()> {
    let mut stop = false;
    transport::transfer_with_stop(source, peer, message, file, path, config, None, &mut stop)
        .await
        .map_err(|err| match err {
            // As in the sweep: the session is rejected, so the fill ends.
            ta_telegram::Error::Unauthorized | ta_telegram::Error::CodeExpired => {
                Error::Unauthorized
            }
            // A FloodWait from the message refresh ends the range, as a
            // FloodWait on a gap-fill history page does: the range counts one
            // error and no later message in it is requested. A FloodWait from
            // the download itself costs only the file, as in the sweep.
            ta_telegram::Error::Flood { .. } if stop => Error::Interrupted,
            _ => Error::Client,
        })
}

struct History {
    peer: PeerRef,
    chat: i64,
    after: Option<i32>,
    /// The final page arrived.
    complete: bool,
    earliest: Option<Instant>,
    received: Option<chrono::NaiveDateTime>,
    ready: VecDeque<(Mapped, HistoryMetadata, Option<Location>)>,
    batch_len: usize,
    /// Rows of this chat in the full batches stored so far.
    processed: usize,
    maps: Vec<Location>,
    /// The second try of the chat. There is no third.
    again: bool,
    current: Option<(i64, Attachment)>,
    metadata: Option<HistoryMetadata>,
    progress: failures::Progress,
    /// The new rows of this sweep that are not of this chat.
    stored: usize,
    inaccessible: bool,
}

/// One page of converted rows. File references live only until the next message.
struct TelegramClient<'a, S> {
    source: S,
    store: Store,
    config: AccountScopedConfig<'a>,
    owner: i64,
    catalog: Catalog,
    batch: NonZeroUsize,
    history: Option<History>,
    report: Report,
    seen_topics: HashSet<(i64, i64)>,
    live_migrations: BTreeMap<i64, i64>,
    has_primary: bool,
    failure: Option<CaptureError>,
    rich_paused: Option<Instant>,
    /// Topics that Telegram listed in full and the writer has not stored yet.
    listed_topics: Option<usize>,
    descriptions_paused: bool,
    progress: progress::Progress,
    held: Held,
    /// The map previews that a failed chat still needs and the number of its
    /// new rows, for its second try.
    waiting: BTreeMap<i64, (Vec<Location>, usize)>,
    previews: Previews,
    cdn: Option<ta_telegram::Options>,
}

impl<'a, S: Source> TelegramClient<'a, S> {
    fn new(
        source: S,
        store: Store,
        config: AccountScopedConfig<'a>,
        owner: i64,
        catalog: Catalog,
        batch: NonZeroUsize,
    ) -> Self {
        let report = Report {
            account_id: store.account,
            unresolved: catalog.unresolved,
            ..Report::default()
        };
        Self {
            source,
            store,
            cdn: transport::cdn_options(&config),
            config,
            owner,
            catalog,
            batch,
            history: None,
            report,
            seen_topics: HashSet::new(),
            live_migrations: BTreeMap::new(),
            has_primary: false,
            failure: None,
            rich_paused: None,
            listed_topics: None,
            descriptions_paused: false,
            progress: Default::default(),
            held: Held::new(),
            waiting: BTreeMap::new(),
            previews: Previews::history(),
        }
    }

    /// Run to the end. The caller keeps `held` for a repeat in the same run.
    async fn finish(
        &mut self,
        archive: &Archive,
        held: &mut Held,
    ) -> std::result::Result<Report, CaptureError> {
        self.held = std::mem::take(held);
        let result = self.run(archive).await;
        *held = std::mem::take(&mut self.held);
        // Empty after a success, because the report went to the caller.
        self.report.end().await;
        result
    }

    async fn run(&mut self, archive: &Archive) -> std::result::Result<Report, CaptureError> {
        let result = self.passes(archive).await;
        // VERIFY_MEDIA checks and repairs every row, so it has nothing to add.
        let met = archive.broken_links();
        if met > 0 && !self.config.base.verify_media {
            broken_links(met);
        }
        result
    }

    async fn passes(&mut self, archive: &Archive) -> std::result::Result<Report, CaptureError> {
        let wanted = migrations::additions(&self.config, &self.catalog.followed);
        let admitted = self.catalog.admit_followed(&self.source, &wanted).await?;
        self.report.unresolved += wanted.len() - admitted.len();
        // Both lists and all required lookups succeeded. Run once, even if
        // every primary dialog was excluded, before the migration replay.
        self.catalog
            .apply_exclusions(&self.store, &self.config)
            .await;
        self.capture(archive).await?;

        if !self.has_primary {
            return Ok(std::mem::take(&mut self.report));
        }
        let before = self.report.completed.len();
        let (adopted, ready) = self.reconcile_migrations().await?;
        if ready > 0 {
            // 9.16.0 counts only the chats of the first pass.
            self.progress = progress::Progress::silent();
        }
        if ready > 0
            && let Err(e) = self.capture(archive).await
        {
            // The primary chats are saved. The next run captures these. An error
            // of the database gets here only when it answers no more.
            if let CaptureError::Unauthorized
            | CaptureError::Archive(
                Error::Interrupted | Error::Unauthorized | Error::Database | Error::Disconnected,
            ) = e
            {
                return Err(e);
            }
            migrations::not_captured(&e);
        }
        if adopted > 0 {
            ta_say::say!(
                Info,
                "telegram_backup",
                "FOLLOW_CHAT_MIGRATIONS adopted {adopted} supergroup(s), captured {} this run.",
                self.report.completed.len() - before
            );
        }
        Ok(std::mem::take(&mut self.report))
    }

    async fn capture(&mut self, archive: &Archive) -> std::result::Result<(), CaptureError> {
        // A swallowed pin, topic or folder failure records an error too.
        // Never let one pass report the previous pass's failure.
        self.failure = None;
        let batch = self.batch;
        let now = Utc::now().naive_utc();
        let mut running = match self.report.running.take() {
            Some(running) => running,
            None => archive.begin(now).await?,
        };
        let result = archive.run(&mut running, self, now, batch).await;
        self.report.running = Some(running);
        if let Err(Error::Client) = result
            && let Some(error) = self.failure.take()
        {
            return Err(error);
        }
        if let Err(Error::Unauthorized) = result {
            return Err(CaptureError::Unauthorized);
        }
        Ok(result?)
    }

    fn dialog(&self, id: i64) -> Result<&Dialog> {
        self.catalog.peers.get(&id).ok_or(Error::Invalid)
    }

    /// Say that this chat's turn begins, once. LOG_CHAT_TITLES adds its name.
    fn start(&mut self, chat: i64) -> Result<()> {
        let dialog = self.catalog.peers.get(&chat).ok_or(Error::Invalid)?;
        let titles = self.config.base.log_chat_titles;
        let both = self.catalog.in_both_lists.contains(&chat);
        self.progress.start(chat, dialog, titles, both);
        Ok(())
    }

    // ta-backup commits each full batch before asking for another row, and
    // commits the final partial batch before requesting pins.
    async fn finish_maps(&mut self) -> Result<()> {
        let h = self.history.as_mut().ok_or(Error::Invalid)?;
        h.batch_len = 0;
        // A preview leaves the list only when it is done.
        while let Some(location) = h.maps.first().cloned() {
            if self
                .previews
                .capture(
                    &self.store.db,
                    self.store.account,
                    &self.config,
                    Some(&self.source),
                    location,
                )
                .await?
                .is_some()
            {
                self.report.downloads += 1;
            }
            h.maps.remove(0);
        }
        Ok(())
    }

    /// The map previews of a full batch failed with `error`. If no message
    /// follows, the whole chat is stored. Then `pinned` tries them again and
    /// reports the error. Telegram ends a chat with an empty page.
    async fn last_batch(&mut self, error: Error) -> Result<Option<Message>> {
        let again = self.history.as_ref().is_some_and(|h| h.again);
        if error.ends_the_run() || matches!(error, Error::Disconnected) && !again {
            return Err(error);
        }
        loop {
            let h = self.history.as_ref().ok_or(Error::Invalid)?;
            if !h.ready.is_empty() {
                return Err(error);
            }
            if h.after.is_none() {
                return Ok(None);
            }
            self.read_page().await?;
        }
    }

    async fn read_page(&mut self) -> Result<()> {
        let h = self.history.as_mut().ok_or(Error::Invalid)?;
        let after = h.after.ok_or(Error::Invalid)?;
        if let Some(earliest) = h.earliest {
            tokio::time::sleep_until(earliest).await;
        }
        h.earliest = Some(Instant::now() + Duration::from_secs(1));
        let mut page = match self.source.page(h.peer, after).await {
            Ok(p) => p,
            Err(err) if transport::inaccessible(&err) => {
                h.after = None;
                h.inaccessible = true;
                self.progress.skipped(h.chat, &err);
                self.report.inaccessible += 1;
                return Ok(());
            }
            Err(ta_telegram::Error::Flood { seconds, .. }) => return Err(Error::Flood(seconds)),
            Err(err) => {
                ends(&err)?;
                return Err(failed(&mut self.failure, err));
            }
        };
        if page.next.is_some_and(|id| id <= after) {
            return Err(Error::Invalid);
        }
        // A mismatched dialog or nonascending page is a source error, never
        // evidence that the same message failed on a second run.
        let mut previous = after;
        for raw in &page.messages {
            mapping::validate(raw, h.chat)?;
            if raw.id() <= previous || page.next.is_some_and(|next| raw.id() > next) {
                return Err(Error::Invalid);
            }
            previous = raw.id();
        }
        let unnamed = unnamed_forwards(&page.messages, &page.names);
        if !unnamed.is_empty() {
            let session = self.source.session_names(&unnamed).await;
            let (db, account) = (&self.store.db, self.store.account);
            name_forwards(db, account, &mut page.messages, &page.names, &session).await;
        }
        // Only fetch a new page after draining the previous one. A slow
        // transfer must not make later rows on the page look newly observed.
        debug_assert!(h.ready.is_empty());
        h.received = Some(page.received);
        h.after = page.next;
        h.complete = h.after.is_none();
        for mut raw in page.messages {
            let id = i64::from(raw.id());
            if matches!(raw, e::Message::Empty(_)) {
                continue;
            }
            if self
                .config
                .base
                .should_skip_topic(h.chat, mapping::topic(&raw))
            {
                h.progress.accept(id);
                continue;
            }
            if let e::Message::Message(m) = &mut raw
                && m.message.is_empty()
                && let Some(e::RichMessage::Message(r)) = &m.rich_message
                && r.part
                && self.rich_paused.is_none_or(|until| Instant::now() >= until)
            {
                match self.source.rich(h.peer, m.id).await {
                    Ok(rows) => complete_rich(m, rows),
                    Err(ta_telegram::Error::Flood { seconds, .. }) => {
                        self.rich_paused =
                            Some(Instant::now() + Duration::from_secs(seconds.into()))
                    }
                    Err(e) => {
                        ends(&e)?;
                        rich_failed(&e);
                    }
                }
            }
            let location = match &raw {
                e::Message::Message(m) => Location::from_message(h.chat, m),
                _ => None,
            };
            match mapping::map_content(raw, &page.names, &self.config, self.owner, h.chat) {
                Ok(Some((mut mapped, mut fields))) => {
                    h.progress.accept(id);
                    // An absent aggregate on a complete history read clears
                    // previous counts. Gap recovery retains its legacy semantics.
                    mapped.message.reactions.get_or_insert_default();
                    fields.sender = page.profiles.get(&mapped.message.sender.id).cloned();
                    let location = location.filter(|_| fields.media.is_some());
                    h.ready.push_back((mapped, fields, location));
                }
                Ok(None) => return Err(Error::Invalid),
                Err(Error::Invalid) => {
                    h.progress
                        .failed(&self.store, h.chat, id, &mut self.held)
                        .await
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

pub fn rich_failed(error: &ta_telegram::Error) {
    ta_say::say!(
        Warn,
        "telegram_backup",
        "Could not fetch the rest of a partial rich message: {}",
        reason(error)
    );
}

fn complete_rich(original: &mut ta_telegram::tl::types::Message, rows: Vec<e::Message>) {
    let Some(tree) = &original.rich_message else {
        return;
    };
    let prefix = ta_messages::render_rich_message(&wire::rich(tree)).0;
    for row in rows {
        if let e::Message::Message(m) = row
            && m.id == original.id
            && m.peer_id == original.peer_id
            && m.edit_date == original.edit_date
            && m.message.is_empty()
            && let Some(tree @ e::RichMessage::Message(r)) = &m.rich_message
            && !r.part
            && ta_messages::render_rich_message(&wire::rich(tree))
                .0
                .starts_with(&prefix)
        {
            original.rich_message = m.rich_message;
            break;
        }
    }
}

fn failed(slot: &mut Option<CaptureError>, err: ta_telegram::Error) -> Error {
    *slot = Some(err.into());
    Error::Client
}

/// A stopped client and a rejected session end the run, in an optional step
/// too. Any other error costs only that step.
fn ends(err: &ta_telegram::Error) -> Result<()> {
    match err {
        ta_telegram::Error::Stopped => Err(Error::Interrupted),
        ta_telegram::Error::Unauthorized | ta_telegram::Error::CodeExpired => {
            Err(Error::Unauthorized)
        }
        _ => Ok(()),
    }
}

impl<S: Source> Client for TelegramClient<'_, S> {
    // The transport runs 9.x's one loop of MEDIA_REFRESH_MAX_ATTEMPTS, short
    // files included, so the writer adds no attempts of its own.
    fn download_tries(&self) -> usize {
        1
    }

    async fn dialogs(&mut self, archived: bool) -> Result<Vec<User>> {
        let list = self.catalog.list(archived, &self.config);
        // The backup captures an archived-only selection too, so its
        // migrations are reconciled like any other. 9.x reconciles both
        // lists it backed up (telegram_backup.py:1913).
        if archived {
            self.has_primary |= !list.is_empty();
        } else {
            self.has_primary = !list.is_empty();
        }
        let priority = &self.config.priority_chat_ids;
        self.progress.list(archived, &list, priority);
        Ok(list)
    }

    fn shared_dialog(&self, chat: i64) -> Option<SharedDialog<'_>> {
        let d = self.catalog.peers.get(&chat)?;
        let kind = if d.kind.is_group {
            SharedKind::Group
        } else if d.kind.is_channel {
            SharedKind::Channel
        } else {
            return None;
        };
        Some(SharedDialog {
            kind,
            title: &d.name,
            username: d.username.as_deref(),
            participants: d.participants,
            forum: d.forum,
        })
    }

    async fn topics(&mut self, chat: i64) -> Result<Vec<ForumTopic>> {
        // A failed write leaves the count of the listing before.
        self.listed_topics = None;
        if self.progress.started(chat) {
            self.progress.topics();
        }
        self.start(chat)?;
        let peer = self.dialog(chat)?.peer;
        let mut topics = Vec::new();
        let mut cursor = Some(ta_telegram::TopicCursor::first(peer));
        while let Some(c) = cursor {
            let page = match self.source.topics(c).await {
                Ok(page) => page,
                Err(e) => {
                    ends(&e)?;
                    // Keep any accepted pages. Only a failed listing with no
                    // usable topics warrants the per-root fallback.
                    let inferred = if topics.is_empty() {
                        self.infer_topics(chat, peer).await?
                    } else {
                        0
                    };
                    topics::failed(&reason(&e), topics.len(), inferred);
                    return Ok(topics);
                }
            };
            cursor = page.next;
            let ids: Vec<_> = page
                .raw
                .iter()
                .filter_map(|t| match t {
                    e::ForumTopic::Topic(t)
                        if !self.config.base.should_skip_topic(chat, Some(t.id.into())) =>
                    {
                        t.icon_emoji_id
                    }
                    _ => None,
                })
                .collect();
            let mut icons = std::collections::HashMap::new();
            if !ids.is_empty() {
                let docs = self.source.icons(&ids).await;
                docs.as_ref().map_or_else(ends, |_| Ok(()))?;
                let resolved = docs.is_ok();
                let docs = docs.unwrap_or_else(|e| {
                    ta_say::say!(
                        Warn,
                        "telegram_backup",
                        "  \u{2192} Could not resolve topic emojis: {}",
                        reason(&e)
                    );
                    Vec::new()
                });
                for doc in docs {
                    if let e::Document::Document(d) = doc
                        && let Some(alt) = d.attributes.iter().find_map(|a| match a {
                            e::DocumentAttribute::CustomEmoji(v) if !v.alt.is_empty() => {
                                Some(v.alt.clone())
                            }
                            e::DocumentAttribute::Sticker(v) if !v.alt.is_empty() => {
                                Some(v.alt.clone())
                            }
                            _ => None,
                        })
                    {
                        icons.insert(d.id, alt);
                    }
                }
                if resolved {
                    ta_say::say!(
                        Info,
                        "telegram_backup",
                        "  \u{2192} Resolved {} topic emojis",
                        icons.len()
                    );
                }
            }
            for topic in page.raw {
                let e::ForumTopic::Topic(t) = topic else {
                    continue;
                };
                if mapping::marked(&t.peer)? != chat {
                    return Err(Error::Invalid);
                }
                if !t.title_missing
                    && !t.title.is_empty()
                    && !self
                        .config
                        .base
                        .should_skip_topic(chat, Some(i64::from(t.id)))
                {
                    let id = i64::from(t.id);
                    topics.push(ForumTopic {
                        id,
                        title: t.title,
                        date: mapping::time(t.date)?,
                        icon_color: t.icon_color,
                        icon_emoji_id: t.icon_emoji_id,
                        icon_emoji: t.icon_emoji_id.and_then(|id| icons.get(&id).cloned()),
                        closed: t.closed,
                        pinned: t.pinned,
                        hidden: t.hidden,
                    });
                    self.count_topic(chat, id);
                }
            }
        }
        self.listed_topics = Some(topics.len());
        Ok(topics)
    }

    async fn history(&mut self, chat: i64, after: i64) -> Result<()> {
        // A second try is not another chat.
        let again = self.report.unfinished.contains(&chat);
        if !again && !self.report.completed.contains(&chat) {
            self.report.unfinished.push(chat);
            self.report.dialogs += 1;
        }
        let after = i32::try_from(after).map_err(|_| Error::Invalid)?;
        if after < 0 {
            return Err(Error::Invalid);
        }
        self.start(chat)?;
        let peer = self.dialog(chat)?.peer;
        let details = if self.config.base.media.download_chat_description
            && !self.descriptions_paused
        {
            match self.source.description(peer).await {
                Ok(observed) => Some(observed),
                Err(ta_telegram::Error::Flood { seconds, .. }) => {
                    ta_say::say!(
                        Warn,
                        "telegram_backup",
                        "Chat descriptions are skipped for the rest of this run after a FloodWait of {seconds}s"
                    );
                    self.descriptions_paused = true;
                    None
                }
                Err(e) => {
                    ends(&e)?;
                    ta_say::say!(
                        Warn,
                        "telegram_backup",
                        "Could not fetch a chat description: {}",
                        reason(&e)
                    );
                    None
                }
            }
        } else {
            None
        };
        let d = self.dialog(chat)?;
        ta_backup::details_stored(self.store.describe(chat, d, details).await)?;
        if let Some(avatar) = d.avatar {
            let capture = ta_assets::avatar::Capture {
                db: &self.store.db,
                account: self.store.account,
                owner: self.owner,
                scope: &self.config,
            };
            let source = &self.source;
            let cdn = self.cdn.as_ref();
            let short_wait = self.config.base.media.media_flood_sleep_threshold;
            let _ = capture
                .dialog(avatar, |req, path| async move {
                    source
                        .save(
                            &req,
                            &path,
                            &ta_telegram::DownloadOptions {
                                cdn,
                                parallel: None,
                            },
                            short_wait,
                        )
                        .await
                })
                .await;
        }

        if let Some(failed) = self.history.take() {
            let new = self.report.messages - failed.stored;
            self.waiting.insert(failed.chat, (failed.maps, new));
        }
        // The messages after the cursor are read again, with their locations.
        let (mut maps, new) = self.waiting.remove(&chat).unwrap_or_default();
        maps.retain(|location| location.id <= i64::from(after));
        self.history = Some(History {
            peer,
            chat,
            after: (after < i32::MAX).then_some(after),
            complete: false,
            earliest: None,
            received: None,
            ready: VecDeque::new(),
            batch_len: 0,
            processed: 0,
            maps,
            again,
            current: None,
            metadata: None,
            progress: failures::Progress::new(i64::from(after)),
            stored: self.report.messages - new,
            inaccessible: false,
        });
        // Only selected dialogs contribute live evidence. An unrelated group
        // seen during discovery must never expand this account's scope.
        if let Some(target) = self
            .dialog(chat)?
            .migrated_to
            .and_then(|p| p.id.bot_api_dialog_id())
        {
            self.live_migrations.insert(chat, target);
        }
        Ok(())
    }

    async fn next_message(&mut self) -> Result<Option<Message>> {
        let h = self.history.as_mut().ok_or(Error::Invalid)?;
        h.current = None;
        if h.batch_len == self.batch.get()
            && let Err(e) = self.finish_maps().await
        {
            return self.last_batch(e).await;
        }
        loop {
            let h = self.history.as_mut().ok_or(Error::Invalid)?;
            if let Some((mapped, fields, location)) = h.ready.pop_front() {
                h.batch_len += 1;
                h.maps.extend(location);
                h.current = mapped.file.map(|f| (mapped.message.id, f));
                h.metadata = Some(fields);
                self.report.messages_read += 1;
                return Ok(Some(mapped.message));
            }
            if h.after.is_none() {
                return Ok(None);
            }
            self.read_page().await?;
        }
    }

    fn messages_inserted(&mut self, count: usize) {
        self.report.messages += count;
        // As in 9.x, the last batch of a chat, if it is not full, has no line.
        if let Some(h) = &mut self.history
            && h.batch_len == self.batch.get()
        {
            h.processed += h.batch_len;
            ta_say::say!(
                Info,
                "telegram_backup",
                "  \u{2192} Processed {} messages...",
                h.processed
            );
        }
    }

    fn topics_stored(&mut self) {
        if let Some(count) = self.listed_topics.take() {
            ta_say::say!(
                Info,
                "telegram_backup",
                "  \u{2192} Backed up {count} forum topics via API"
            );
        }
    }

    fn history_observed_at(&self) -> chrono::NaiveDateTime {
        self.history
            .as_ref()
            .and_then(|h| h.received)
            .expect("history row must have a page timestamp")
    }

    fn take_metadata(&mut self) -> Option<HistoryMetadata> {
        self.history.as_mut()?.metadata.take()
    }

    fn checkpoint_interval(&self) -> i64 {
        self.config.base.checkpoint_interval
    }

    fn history_cursor_limit(&self) -> Option<i64> {
        self.history.as_ref()?.progress.limit()
    }

    fn filtered_through(&self) -> Option<i64> {
        self.history.as_ref()?.progress.suffix()
    }

    async fn download(&mut self, chat: i64, message: i64, document: &Document) -> Result<Vec<u8>> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("payload");
        self.download_to(chat, message, document, &path).await?;
        read_attachment(&path, Some(document.size)).await
    }

    async fn download_to(
        &mut self,
        chat: i64,
        message: i64,
        document: &Document,
        path: &Path,
    ) -> Result<()> {
        let h = self.history.as_ref().ok_or(Error::Invalid)?;
        let (id, file) = h.current.as_ref().ok_or(Error::Invalid)?;
        if h.chat != chat
            || *id != message
            || file.id != document.id
            || file.download.expected_bytes != Some(document.size)
        {
            return Err(Error::Invalid);
        }
        transport::transfer_with_stop(
            &self.source,
            h.peer,
            message,
            file,
            path,
            &self.config.base.media,
            self.cdn.as_ref(),
            &mut false,
        )
        .await
        .map_err(|err| match err {
            // A stop ends the sweep before the batch commits, as 9.x
            // cancels the task. A short read already used the transport's
            // attempts, as 9.x retries it in one loop, so it fails here like
            // any other transfer.
            ta_telegram::Error::Stopped => Error::Interrupted,
            // An auth failure cannot be fixed by another file attempt. It ends
            // the sweep before the batch commits.
            ta_telegram::Error::Unauthorized | ta_telegram::Error::CodeExpired => {
                Error::Unauthorized
            }
            // Any other error costs only the file, as in 9.x, a FloodWait from
            // the message refresh too. The retry pass takes the file up again.
            err => failed(&mut self.failure, err),
        })?;
        // Count completed transfers only. The writer checks again while hashing.
        let meta = tokio::fs::symlink_metadata(path).await?;
        if !meta.is_file() {
            return Err(Error::Storage);
        }
        if meta.len() != document.size {
            return Err(Error::ShortDownload);
        }
        self.report.downloads += 1;
        Ok(())
    }

    // One plain read of a small file: no reference refresh and no retry.
    // A failure here never counts against the sweep.
    async fn video_thumb(
        &mut self,
        chat: i64,
        message: i64,
        document: &Document,
    ) -> Option<Vec<u8>> {
        let h = self.history.as_ref()?;
        let (id, file) = h.current.as_ref()?;
        if h.chat != chat || *id != message || file.id != document.id {
            return None;
        }
        let thumb = file.thumb.as_ref()?;
        let temp = tempfile::tempdir().ok()?;
        let path = temp.path().join("thumb");
        let saved = self
            .source
            .save(
                thumb,
                &path,
                &ta_telegram::DownloadOptions::default(),
                self.config.base.media.media_flood_sleep_threshold,
            )
            .await;
        if !matches!(saved, Ok(ta_telegram::FileOutcome::Saved { bytes }) if Some(bytes) == thumb.expected_bytes)
        {
            return None;
        }
        let bytes = tokio::fs::read(&path).await.ok()?;
        (Some(bytes.len() as u64) == thumb.expected_bytes).then_some(bytes)
    }

    async fn pinned(&mut self, chat: i64, limit: usize) -> Result<Vec<i64>> {
        // The batch before these is stored, so the chat itself cannot fail.
        let maps = self.finish_maps().await;
        // The writer names a lost connection and tries the chat once more.
        if let Err(Error::Disconnected) = maps
            && self.history.as_ref().is_some_and(|h| !h.again)
        {
            return Err(Error::Disconnected);
        }
        let h = self.history.take().ok_or(Error::Invalid)?;
        if h.chat != chat {
            return Err(Error::Invalid);
        }
        h.progress.finish(&self.store, chat).await;
        if !h.inaccessible {
            self.progress.done(chat, self.report.messages - h.stored);
        }
        // Every page is stored now, or the chat was inaccessible.
        self.report.unfinished.retain(|&id| id != chat);
        if h.complete && !self.report.completed.contains(&chat) {
            self.report.completed.push(chat);
        }
        if let Err(e) = maps {
            if !matches!(e, Error::Disconnected) {
                ta_say::say!(Error, "telegram_backup", "Error backing up chat: {e}.")
            }
            return Err(e);
        }
        match self.source.pins(h.peer).await {
            Ok(mut ids) => {
                ids.truncate(limit);
                Ok(ids)
            }
            // 9.x skips the pin sync on a failed request and writes nothing
            // (telegram_backup.py:4254-4271). ta-backup keeps the previous
            // list on Client; no failure is recorded for a closed chat.
            Err(e) if transport::inaccessible(&e) => Err(Error::Client),
            Err(e) => {
                ends(&e)?;
                Err(failed(&mut self.failure, e))
            }
        }
    }

    async fn folders(&mut self) -> Result<Vec<Folder>> {
        self.progress.topics();
        ta_say::say!(Info, "telegram_backup", "Backing up chat folders...");
        self.catalog.folders(&self.store).await
    }
}

#[cfg(test)]
mod tests;
