// SPDX-License-Identifier: GPL-3.0-or-later
//! Incremental dialog capture. The caller supplies the transport,
//! an initialized database, the media directory and UTC observation times.
mod formatting;
mod media;
pub use formatting::Formatting;
mod store;

use chrono::NaiveDateTime;
use indexmap::IndexMap;
use std::{
    collections::{HashMap, HashSet},
    num::NonZeroUsize,
    path::PathBuf,
};
use store::Tx;
use ta_db::Database;

/// Match the entire account and chat components, including the final delimiter.
pub fn reaction_prefix(account: i32, chat: i64) -> String {
    format!("reaction_observed_us:{account}:{chat}:")
}

/// Execute inside the chat purge transaction, after deleting its messages.
/// Bind [reaction_prefix] as the sole parameter. Literal comparison avoids
/// treating underscores as wildcards or folding case on SQLite.
pub const PURGE_REACTION_OBSERVATIONS: &str = "DELETE FROM metadata WHERE key >= CAST($1 AS TEXT)
        AND key <= CAST($1 AS TEXT) || '99999999999999999999'
        AND substr(key,1,length(CAST($1 AS TEXT)))=CAST($1 AS TEXT)";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("history interrupted")]
    Interrupted,
    #[error("invalid capture data")]
    Invalid,
    #[error("archive database operation failed")]
    Database,
    #[error("media storage operation failed")]
    Storage,
    #[error("incomplete document")]
    ShortDownload,
    #[error("client request failed")]
    Client,
}

impl From<sqlx::Error> for Error {
    fn from(_: sqlx::Error) -> Self {
        Self::Database
    }
}
impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        Self::Storage
    }
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    pub id: i64,
    pub first_name: String,
}

#[derive(Clone, Copy)]
pub enum SharedKind {
    Group,
    Channel,
}

/// Shared peers have a marked ID and a title, never a private first name.
#[derive(Clone, Copy)]
pub struct SharedDialog<'a> {
    pub kind: SharedKind,
    pub title: &'a str,
    pub username: Option<&'a str>,
    pub participants: Option<i32>,
    pub forum: bool,
}

pub struct ForumTopic {
    pub id: i64,
    pub title: String,
    pub date: NaiveDateTime,
    pub icon_color: i32,
    pub icon_emoji_id: Option<i64>,
    pub icon_emoji: Option<String>,
    pub closed: bool,
    pub pinned: bool,
    pub hidden: bool,
}

#[derive(Clone, Debug)]
pub struct Document {
    pub id: i64,
    pub name: String,
    pub size: u64,
    pub mime_type: String,
}

#[derive(Clone, Debug)]
pub struct Message {
    pub id: i64,
    pub date: NaiveDateTime,
    pub sender: User,
    pub text: String,
    pub reply_to: Option<i64>,
    pub edit_date: Option<NaiveDateTime>,
    pub document: Option<Document>,
    /// None means unknown or incomplete. An observed empty list clears
    /// prior aggregates during reconciliation.
    pub reactions: Option<Vec<(String, i32)>>,
}

/// Additional observations that must commit with a history message and its cursor.
/// The legacy Client interface remains sufficient for replay and gap recovery.
#[derive(Default)]
pub struct HistoryMetadata {
    pub raw: serde_json::Value,
    pub sender: Option<SenderProfile>,
    pub top: Option<i64>,
    pub quote: Option<String>,
    pub forward_from: Option<i64>,
    pub hidden: bool,
    pub outgoing: bool,
    pub pinned: bool,
    pub reactions_min: bool,
    pub media: Option<MediaMetadata>,
}

#[derive(Clone, Default)]
pub struct SenderProfile {
    pub first: Option<String>,
    pub last: Option<String>,
    pub username: Option<String>,
    pub phone: Option<String>,
    pub bot: bool,
    pub deleted: bool,
}

/// Independent of download admission. Filtered edits can still replace media.
/// With a document, file_id must be None or equal to the document ID.
/// A stored name is reused only when it carries that ID as its prefix.
#[derive(Default)]
pub struct MediaMetadata {
    pub kind: &'static str,
    pub file_id: Option<i64>,
    pub name: Option<String>,
    pub size: Option<i64>,
    pub mime: Option<String>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub duration: Option<i32>,
    pub skip_reason: Option<&'static str>,
}

pub struct Folder {
    pub id: i32,
    pub title: String,
    pub chat_ids: Vec<i64>,
}

/// History yields one message at a time in strictly ascending order. Report
/// cooperative cancellation with Error::Interrupted from next_message.
pub trait Client {
    /// Available for both sweep and listener upserts. None means private.
    fn shared_dialog(&self, _peer: i64) -> Option<SharedDialog<'_>> {
        None
    }
    /// Required for forums. Start a fresh listing on each call. The transport owns pagination.
    fn topics(&mut self, _peer: i64) -> impl Future<Output = Result<Vec<ForumTopic>>> + Send {
        std::future::ready(Err(Error::Invalid))
    }
    /// Called immediately after receiving a message, before any download.
    fn formatting(&self, _message: &Message) -> Formatting {
        Formatting::default()
    }
    /// Called once per sweep row or live message. When present, raw includes formatting.
    fn take_metadata(&mut self) -> Option<HistoryMetadata> {
        None
    }
    /// Highest deliberately filtered message at the end of a successful read.
    fn filtered_through(&self) -> Option<i64> {
        None
    }
    fn dialogs(&mut self, archived: bool) -> impl Future<Output = Result<Vec<User>>> + Send;
    fn history(&mut self, peer: i64, after: i64) -> impl Future<Output = Result<()>> + Send;
    fn next_message(&mut self) -> impl Future<Output = Result<Option<Message>>> + Send;
    /// UTC receipt time of the current history result, sampled before any
    /// enrichment or download. Return the original page stamp for every
    /// buffered row, or the result's receipt time for an unbuffered read.
    /// Sampling the clock here would misdate delayed deliveries.
    fn history_observed_at(&self) -> NaiveDateTime;
    fn download(
        &mut self,
        peer: i64,
        message: i64,
        document: &Document,
    ) -> impl Future<Output = Result<Vec<u8>>> + Send;
    fn pinned(&mut self, peer: i64, limit: usize) -> impl Future<Output = Result<Vec<i64>>> + Send;
    fn folders(&mut self) -> impl Future<Output = Result<Vec<Folder>>> + Send;
}

fn observations(
    client: &mut impl Client,
    message: &Message,
) -> Result<(serde_json::Value, Option<HistoryMetadata>)> {
    let mut metadata = client.take_metadata();
    // Every write keys the attachment by the document that is transferred.
    if let (Some(doc), Some(media)) = (
        &message.document,
        metadata.as_mut().and_then(|f| f.media.as_mut()),
    ) {
        match media.file_id {
            None => media.file_id = Some(doc.id),
            Some(id) if id != doc.id => return Err(Error::Invalid),
            Some(_) => {}
        }
    }
    let raw = match &mut metadata {
        Some(fields) => fields.raw.take(),
        None => client.formatting(message).raw(),
    };
    Ok((raw, metadata))
}

fn stored_name(metadata: Option<&HistoryMetadata>) -> Option<&str> {
    metadata
        .and_then(|f| f.media.as_ref())
        .and_then(|m| m.name.as_deref())
}

pub struct Archive {
    db: Database,
    media: PathBuf,
    account: i32,
    owner: i64,
}

/// Bound to the account and chat that prepared its file.
pub struct Prepared {
    account: i32,
    chat: i64,
    message: Message,
    observed_at: NaiveDateTime,
    raw: serde_json::Value,
    metadata: Option<HistoryMetadata>,
    file: Option<media::FileRecord>,
}

impl Archive {
    /// Resolve the immutable account identity. Only index one can claim
    /// an unowned legacy account.
    pub async fn open(
        db: Database,
        media: PathBuf,
        owner: i64,
        index: u32,
        label: &str,
    ) -> Result<Self> {
        let media = std::path::absolute(media)?;
        let account = Tx::resolve(&db, owner, index, label).await?;
        Ok(Self {
            db,
            media,
            owner,
            account,
        })
    }

    pub fn account_id(&self) -> i32 {
        self.account
    }

    pub async fn sweep(
        &self,
        client: &mut impl Client,
        now: NaiveDateTime,
        batch_size: NonZeroUsize,
    ) -> Result<()> {
        self.start(now).await?;
        let outcome = self.capture(client, now, batch_size.get()).await;
        self.finish().await?;
        outcome
    }

    async fn capture(
        &self,
        client: &mut impl Client,
        now: NaiveDateTime,
        batch_size: usize,
    ) -> Result<()> {
        let regular = client.dialogs(false).await?;
        let archived = client.dialogs(true).await?;
        if regular.is_empty() && archived.is_empty() {
            return Ok(());
        }
        let mut seen = HashSet::new();
        let mut senders = HashMap::new();
        for (peer, archived) in regular
            .into_iter()
            .map(|p| (p, false))
            .chain(archived.into_iter().map(|p| (p, true)))
        {
            let chat = peer.id;
            if !seen.insert(chat) {
                continue;
            }
            let shared = client.shared_dialog(chat);
            let forum = shared.is_some_and(|d| d.forum);
            let mut tx = self.writer().await?;
            tx.chat(self.account, &peer, shared, Some(archived), now)
                .await?;
            let mut cursor = tx.cursor(self.account, chat).await?;
            tx.commit().await?;
            let avatars = if shared.is_some() {
                "avatars/chats"
            } else {
                "avatars/users"
            };
            tokio::fs::create_dir_all(self.media.join(avatars)).await?;
            if forum {
                self.refresh_topics(client, chat, now).await?;
            }
            client.history(chat, cursor).await?;
            let mut batch = Vec::new();
            while let Some(message) = client.next_message().await? {
                if message.id <= cursor {
                    return Err(Error::Invalid);
                }
                cursor = message.id;
                let observed_at = client.history_observed_at();
                let (raw, metadata) = observations(client, &message)?;
                // Preserve the legacy client's eager sender behavior.
                if metadata.is_none()
                    && message.sender.id > 0
                    && senders.get(&message.sender.id) != Some(&message.sender)
                {
                    let mut tx = self.writer().await?;
                    tx.sender(&message.sender, now).await?;
                    tx.commit().await?;
                    senders.insert(message.sender.id, message.sender.clone());
                }
                let name = stored_name(metadata.as_ref());
                let file = match self.document(client, chat, &message, 3, name).await {
                    Err(Error::ShortDownload) => None,
                    result => result?,
                };
                batch.push(Prepared {
                    account: self.account,
                    chat,
                    message,
                    observed_at,
                    raw,
                    file,
                    metadata,
                });
                if batch.len() == batch_size {
                    self.checkpoint(chat, &batch, now).await?;
                    batch.clear();
                }
            }
            if !batch.is_empty() {
                self.checkpoint(chat, &batch, now).await?
            }
            // Only after all preceding rows are durable. Never use a page offset
            // here, since it may include placeholders or unread rows.
            if let Some(last) = client.filtered_through().filter(|&last| last > cursor) {
                let mut tx = self.writer().await?;
                tx.advance(self.account, chat, last, 0, now).await?;
                tx.commit().await?;
            }
            match client.pinned(chat, 100).await {
                Ok(pins) => self.pins(chat, &pins).await?,
                Err(Error::Client) => {
                    eprintln!("Could not refresh pinned messages. Keeping the previous list.")
                }
                Err(err) => return Err(err),
            }
            if forum {
                self.refresh_topics(client, chat, now).await?;
            }
        }
        let folders = client.folders().await?;
        self.folders(&folders, now).await?;
        self.statistics(now).await
    }

    async fn refresh_topics(
        &self,
        client: &mut impl Client,
        chat: i64,
        now: NaiveDateTime,
    ) -> Result<()> {
        let topics = match client.topics(chat).await {
            Ok(topics) => topics,
            Err(Error::Client) => {
                eprintln!("Could not refresh forum topics. Continuing history capture.");
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        if topics.is_empty() {
            return Ok(());
        }
        let mut tx = self.writer().await?;
        for topic in topics {
            tx.topic(self.account, chat, &topic, now).await?;
        }
        tx.commit().await
    }

    async fn checkpoint(&self, chat: i64, batch: &[Prepared], now: NaiveDateTime) -> Result<()> {
        let mut tx = self.write_batch(chat, batch, now, false).await?;
        tx.advance(
            self.account,
            chat,
            batch.last().ok_or(Error::Invalid)?.message.id,
            batch.len().try_into().map_err(|_| Error::Invalid)?,
            now,
        )
        .await?;
        tx.commit().await
    }

    /// Prepare media before opening a transaction or taking any account lock.
    pub async fn prepare_recovery(
        &self,
        chat: i64,
        message: Message,
        client: &mut impl Client,
    ) -> Result<Prepared> {
        let observed_at = client.history_observed_at();
        // Clients without metadata keep the formatting fallback.
        let (raw, metadata) = observations(client, &message)?;
        let name = stored_name(metadata.as_ref());
        let file = self.document(client, chat, &message, 3, name).await?;
        Ok(Prepared {
            account: self.account,
            chat,
            message,
            observed_at,
            raw,
            file,
            metadata,
        })
    }

    /// Commit one batch without updating the incremental sweep cursor.
    /// Reject the whole batch if any row was prepared for another account or chat.
    pub async fn recover(&self, chat: i64, batch: &[Prepared], now: NaiveDateTime) -> Result<()> {
        self.write_batch(chat, batch, now, true)
            .await?
            .commit()
            .await
    }

    async fn write_batch(
        &self,
        chat: i64,
        batch: &[Prepared],
        now: NaiveDateTime,
        recovery: bool,
    ) -> Result<Tx> {
        if batch
            .iter()
            .any(|item| item.account != self.account || item.chat != chat)
        {
            return Err(Error::Invalid);
        }
        let mut tx = self.writer().await?;
        tx.lock_chats(self.account, std::iter::once(chat)).await?;
        for item in batch {
            if let Some(profile) = item.metadata.as_ref().and_then(|f| f.sender.as_ref()) {
                tx.profile(item.message.sender.id, profile, now).await?;
            } else if recovery && item.message.sender.id > 0 {
                tx.sender(&item.message.sender, now).await?;
            }
            let inserted = tx
                .insert(self.account, chat, item, self.owner, now, "backup")
                .await?;
            let Some(observed) = &item.message.reactions else {
                continue;
            };
            let partial = item.metadata.as_ref().is_some_and(|m| m.reactions_min);
            if partial && observed.is_empty() {
                continue;
            }
            if partial
                && !inserted
                && tx
                    .has_reactions(self.account, chat, item.message.id)
                    .await?
            {
                continue;
            }
            tx.reconcile(
                self.account,
                chat,
                item.message.id,
                observed,
                item.observed_at,
                "backup",
            )
            .await?;
        }
        Ok(tx)
    }

    pub fn listener(&self) -> Listener<'_> {
        Listener {
            archive: self,
            pending: IndexMap::new(),
        }
    }
}

pub enum Update {
    New(Message),
    Edit(Message),
    Delete(i64),
    /// A complete aggregate snapshot. An empty list removes all reactions.
    Reactions(i64, Vec<(String, i32)>),
}

pub struct Listener<'a> {
    archive: &'a Archive,
    pending: IndexMap<(i64, i64), Pending>,
}

struct Pending {
    at: NaiveDateTime,
    counts: Vec<(String, i32)>,
    /// Omits reactions it did not list. It never removes stored reactions.
    partial: bool,
}

impl Listener<'_> {
    fn observe(
        &mut self,
        chat: i64,
        id: i64,
        counts: Vec<(String, i32)>,
        partial: bool,
        at: NaiveDateTime,
    ) {
        // A partial snapshot never displaces a queued complete one.
        if self
            .pending
            .get(&(chat, id))
            .is_none_or(|prior| prior.at <= at && (prior.partial || !partial))
        {
            self.pending.insert(
                (chat, id),
                Pending {
                    at,
                    counts,
                    partial,
                },
            );
        }
    }

    /// Apply the sweep's completeness rule before queuing a message snapshot.
    fn observe_message(
        &mut self,
        chat: i64,
        id: i64,
        counts: Option<Vec<(String, i32)>>,
        metadata: Option<&HistoryMetadata>,
        at: NaiveDateTime,
    ) {
        let Some(counts) = counts else {
            return;
        };
        let partial = metadata.is_some_and(|m| m.reactions_min);
        if !(partial && counts.is_empty()) {
            self.observe(chat, id, counts, partial, at);
        }
    }

    pub async fn dispatch(
        &mut self,
        client: &mut impl Client,
        peer: &User,
        event: Update,
        now: NaiveDateTime,
    ) -> Result<()> {
        let db = self.archive;
        let chat = peer.id;
        let (message, raw, metadata) = match event {
            Update::Reactions(id, counts) => {
                self.observe(chat, id, counts, false, now);
                return Ok(());
            }
            Update::Delete(id) => return db.delete(chat, id, now).await,
            Update::Edit(mut message) => {
                let counts = message.reactions.take();
                let (raw, metadata) = observations(client, &message)?;
                self.observe_message(chat, message.id, counts, metadata.as_ref(), now);
                let mut tx = db.writer().await?;
                let outcome = tx
                    .edit(
                        db.account,
                        chat,
                        &message,
                        &raw,
                        now,
                        store::Origin::Live(metadata.as_ref()),
                    )
                    .await?;
                let media = metadata.as_ref().and_then(|fields| fields.media.as_ref());
                if matches!(outcome, store::Edit::Replaced)
                    && let Some(info) = media
                {
                    tx.save_media(db.account, chat, message.id, info, None, now)
                        .await?;
                }
                tx.commit().await?;
                match outcome {
                    store::Edit::Missing => (message, raw, metadata),
                    store::Edit::Existing => return Ok(()),
                    store::Edit::Replaced | store::Edit::Added | store::Edit::Pending => {
                        // The empty row is durable before transport starts.
                        // Completion checks the file identity again.
                        match db
                            .document(client, chat, &message, 1, stored_name(metadata.as_ref()))
                            .await
                        {
                            Ok(Some(file)) => {
                                let mut tx = db.writer().await?;
                                if let Some(info) = media {
                                    tx.save_media(
                                        db.account,
                                        chat,
                                        message.id,
                                        info,
                                        Some(&file),
                                        now,
                                    )
                                    .await?;
                                } else {
                                    tx.save_file(db.account, chat, &message, &file, now).await?;
                                }
                                tx.commit().await?;
                            }
                            Ok(None) | Err(Error::ShortDownload) => {}
                            Err(err) => return Err(err),
                        }
                        return Ok(());
                    }
                }
            }
            Update::New(mut message) => {
                let counts = message.reactions.take();
                let (raw, metadata) = observations(client, &message)?;
                self.observe_message(chat, message.id, counts, metadata.as_ref(), now);
                (message, raw, metadata)
            }
        };
        let file = match db.document(client, chat, &message, 1, None).await {
            Err(Error::ShortDownload) => None,
            result => result?,
        };
        let mut tx = db.writer().await?;
        tx.chat(db.account, peer, client.shared_dialog(chat), None, now)
            .await?;
        if let Some(profile) = metadata.as_ref().and_then(|f| f.sender.as_ref()) {
            tx.profile(message.sender.id, profile, now).await?;
        } else if metadata.is_none() && message.sender.id > 0 {
            tx.sender(&message.sender, now).await?;
        }
        tx.insert(
            db.account,
            chat,
            &Prepared {
                account: db.account,
                chat,
                message,
                observed_at: now,
                raw,
                file,
                metadata,
            },
            db.owner,
            now,
            "listener",
        )
        .await?;
        tx.commit().await
    }

    /// Preserve first arrival order while retaining only the newest snapshot.
    /// Leave the queue intact if the transaction fails.
    pub async fn flush(&mut self, _now: NaiveDateTime) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let mut tx = self.archive.writer().await?;
        tx.lock_chats(
            self.archive.account,
            self.pending.keys().map(|&(chat, _)| chat),
        )
        .await?;
        for (&(chat, id), snapshot) in &self.pending {
            // Same rule as the sweep: a partial list only fills an empty set.
            if snapshot.partial && tx.has_reactions(self.archive.account, chat, id).await? {
                continue;
            }
            tx.reconcile(
                self.archive.account,
                chat,
                id,
                &snapshot.counts,
                snapshot.at,
                "listener",
            )
            .await?;
        }
        tx.commit().await?;
        self.pending.clear();
        Ok(())
    }
}
