//! Persistent transcription for an already initialized archive.
//!
//! A backup calls [Runner::drain] per account. The timer uses [Runner::tick]
//! and the listener passes a newly inserted storage ID to [Runner::download].
//! The next drain resumes from the saved feed cursor, polls old assigned jobs,
//! and picks up abandoned submissions without resetting their request time.
//!
//! A matching completed transcript can be reused even if the local audio
//! file is missing. A sweep that has already requested a fresh download
//! defers reuse until the next pass. Only sweeps request downloads. A
//! listener cannot replace a completed transcript with a later skip reason.
//!
//! A viewer needs no provider client. Check permissions and rate limits before
//! [Runner::ask], and bound the raw request before [Runner::callback].
//! Use the returned row ID for the viewer's scoped transcript read.
//!
//! ```no_run
//! use std::sync::Arc;
//! use ta_jobs::{Runner, transcription::{DrainSettings, TranscriptionClient}};
//! use ta_notify::realtime::RealtimeNotifier;
//!
//! async fn backup(db: ta_db::Database, root: &std::path::Path, account: i64,
//!                 client: &mut TranscriptionClient, settings: &DrainSettings,
//!                 notifier: Arc<RealtimeNotifier>) -> ta_db::Result<()> {
//!     let runner = Runner::new(db, root).with_notifier(notifier);
//!     let stats = runner.drain(account, client, settings).await?;
//!     println!("{} submitted, {} completed", stats.submitted, stats.done);
//!     Ok(())
//! }
//! ```
mod db;
mod queue;
mod selection;
mod store;
mod viewer;

use async_trait::async_trait;
use db::read;
use serde_json::json;
use std::{path::PathBuf, sync::Arc};
use ta_db::{Database, Result};
use ta_notify::realtime::{Notification, NotificationType, RealtimeNotifier};
pub use ta_transcription as transcription;
use ta_transcription::{Disposition, DrainSettings, DrainStats, TranscriptionClient};
pub use viewer::{Ask, CallbackError, SavedServer};

/// In-process viewer delivery. The payload contains identifiers and status only.
#[async_trait]
pub trait LocalUpdates: Send + Sync {
    async fn publish(&self, notification: Notification);
}

#[derive(Clone)]
pub struct Runner {
    db: Database,
    root: PathBuf,
    notifier: Option<Arc<RealtimeNotifier>>,
    local: Option<Arc<dyn LocalUpdates>>,
}

impl Runner {
    /// Storage only by default. Construction never reads environment settings,
    /// migrates the archive, opens a provider connection or starts a task.
    pub fn new(db: Database, media_root: impl Into<PathBuf>) -> Self {
        Self {
            db,
            root: media_root.into(),
            notifier: None,
            local: None,
        }
    }

    /// Worker delivery via PostgreSQL or the viewer push route.
    pub fn with_notifier(mut self, notifier: Arc<RealtimeNotifier>) -> Self {
        self.notifier = Some(notifier);
        self
    }

    pub fn with_local_updates(mut self, local: Arc<dyn LocalUpdates>) -> Self {
        self.local = Some(local);
        self
    }

    /// Serialize with other drains, reconcile jobs, then process the remaining
    /// budget. Run after downloads so missing files can be marked for refetch.
    pub async fn drain(
        &self,
        account: i64,
        client: &mut TranscriptionClient,
        settings: &DrainSettings,
    ) -> Result<DrainStats> {
        transcription::drain_transcriptions(self, account, client, settings).await
    }

    /// Return None on an idle, disabled or busy tick. Never mark for refetch.
    pub async fn tick(
        &self,
        account: i64,
        client: &mut TranscriptionClient,
        settings: &DrainSettings,
    ) -> Result<Option<DrainStats>> {
        transcription::drain_if_waiting(self, account, client, settings).await
    }

    /// Listener entry point for a new current download, independent of the drain budget.
    pub async fn download(
        &self,
        account: i64,
        id: &str,
        client: &mut TranscriptionClient,
        settings: &DrainSettings,
    ) -> Result<Disposition> {
        if !settings.enabled {
            return Ok(Disposition::Noop);
        }
        let Some(media) = self.downloaded(account, id, settings).await? else {
            return Ok(Disposition::Noop);
        };
        transcription::transcribe_download(self, account, media, client, settings).await
    }

    // Lookup and delivery happen only after commit. Missing owners and transport
    // failures cannot turn a completed transcription into a failed job.
    async fn notify(&self, id: i64) -> Result<()> {
        if self.local.is_none() && self.notifier.is_none() {
            return Ok(());
        }
        let mut owner: Option<(i64, i64, Option<i64>, String, String)> = read!(
            self.db,
            fetch_optional,
            "SELECT CAST(t.account_id AS BIGINT), m.chat_id, m.message_id, t.media_id, t.status
             FROM media_transcripts t JOIN media m ON m.account_id=t.account_id AND m.id=t.media_id
             WHERE t.id=$1 AND m.chat_id IS NOT NULL",
            id
        );
        // An edit can replace a message's media while its transcript waits:
        // the newest historical copy still names the chat and message.
        if owner.is_none() {
            owner = read!(
                self.db,
                fetch_optional,
                "SELECT CAST(t.account_id AS BIGINT), v.chat_id, v.message_id, t.media_id, t.status
                 FROM media_transcripts t JOIN media_versions v
                 ON v.account_id=t.account_id AND v.media_id=t.media_id
                 WHERE t.id=$1 ORDER BY v.id DESC LIMIT 1",
                id
            );
        }
        if let Some((account, chat, message, media, status)) = owner {
            let data = json!({"account_id":account, "chat_id":chat, "message_id":message,
                              "media_id":media, "transcript_id":id, "status":status});
            let kind = NotificationType::Transcript;
            if let Some(local) = &self.local {
                local
                    .publish(Notification::new(kind, chat, Some(account), data.clone()))
                    .await;
            }
            if let Some(notifier) = &self.notifier {
                notifier.notify(kind, chat, Some(account), data).await;
            }
        }
        Ok(())
    }
}
