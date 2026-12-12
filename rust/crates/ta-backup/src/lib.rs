// SPDX-License-Identifier: GPL-3.0-or-later
//! Incremental private-dialog capture. The caller supplies the transport,
//! an initialized database, the media directory and UTC observation times.
mod media;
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

pub struct Folder {
    pub id: i32,
    pub title: String,
    pub chat_ids: Vec<i64>,
}

/// History yields one message at a time in strictly ascending order. Report
/// cooperative cancellation with Error::Interrupted from next_message.
pub trait Client {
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

pub struct Archive {
    db: Database,
    media: PathBuf,
    account: i32,
    owner: i64,
}

struct Prepared {
    message: Message,
    observed_at: NaiveDateTime,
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
            let mut tx = self.writer().await?;
            tx.chat(self.account, &peer, Some(archived), now).await?;
            let mut cursor = tx.cursor(self.account, chat).await?;
            tx.commit().await?;
            tokio::fs::create_dir_all(self.media.join("avatars/users")).await?;
            client.history(chat, cursor).await?;
            let mut batch = Vec::new();
            while let Some(message) = client.next_message().await? {
                if message.id <= cursor {
                    return Err(Error::Invalid);
                }
                cursor = message.id;
                let observed_at = client.history_observed_at();
                // Sender enrichment survives cancellation of a partial batch.
                if senders.get(&message.sender.id) != Some(&message.sender) {
                    let mut tx = self.writer().await?;
                    tx.sender(&message.sender, now).await?;
                    tx.commit().await?;
                    senders.insert(message.sender.id, message.sender.clone());
                }
                let file = match self.document(client, chat, &message, 3).await {
                    Err(Error::ShortDownload) => None,
                    result => result?,
                };
                batch.push(Prepared {
                    message,
                    file,
                    observed_at,
                });
                if batch.len() == batch_size {
                    self.checkpoint(chat, &batch, now).await?;
                    batch.clear();
                }
            }
            if !batch.is_empty() {
                self.checkpoint(chat, &batch, now).await?
            }
            let pins = client.pinned(chat, 100).await?;
            self.pins(chat, &pins).await?;
        }
        let folders = client.folders().await?;
        self.folders(&folders, now).await?;
        self.statistics(now).await
    }

    async fn checkpoint(&self, chat: i64, batch: &[Prepared], now: NaiveDateTime) -> Result<()> {
        let mut tx = self.writer().await?;
        tx.lock_chats(self.account, std::iter::once(chat)).await?;
        for item in batch {
            tx.insert(self.account, chat, item, self.owner, now, "backup")
                .await?;
            if let Some(observed) = &item.message.reactions {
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
        }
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
}

impl Listener<'_> {
    fn observe(&mut self, chat: i64, id: i64, counts: Vec<(String, i32)>, at: NaiveDateTime) {
        if self
            .pending
            .get(&(chat, id))
            .is_none_or(|prior| prior.at <= at)
        {
            self.pending.insert((chat, id), Pending { at, counts });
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
        let message = match event {
            Update::Reactions(id, counts) => {
                self.observe(chat, id, counts, now);
                return Ok(());
            }
            Update::Delete(id) => return db.delete(chat, id, now).await,
            Update::Edit(mut message) => {
                if let Some(counts) = message.reactions.take() {
                    self.observe(chat, message.id, counts, now);
                }
                let mut tx = db.writer().await?;
                let found = tx
                    .edit(db.account, chat, &message, now, "listener", true)
                    .await?;
                tx.commit().await?;
                if found {
                    return Ok(());
                }
                message
            }
            Update::New(mut message) => {
                if let Some(counts) = message.reactions.take() {
                    self.observe(chat, message.id, counts, now);
                }
                message
            }
        };
        let file = match db.document(client, chat, &message, 1).await {
            Err(Error::ShortDownload) => None,
            result => result?,
        };
        let mut tx = db.writer().await?;
        tx.chat(db.account, peer, None, now).await?;
        tx.sender(&message.sender, now).await?;
        tx.insert(
            db.account,
            chat,
            &Prepared {
                message,
                file,
                observed_at: now,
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
