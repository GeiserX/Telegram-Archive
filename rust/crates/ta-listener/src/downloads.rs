// SPDX-License-Identifier: GPL-3.0-or-later
//! Files of live messages. They download beside the updates, three at a time
//! for each account as in 9.x (listener.py), so a slow file or a long wait
//! from Telegram delays no message, edit or deletion.
//!
//! The message and its pending media row are stored first, in one transaction.
//! The row is what counts: a full queue, a failure, a stop or a crash leaves it
//! pending, and the retry pass of the next backup fetches the file.
use crate::media::Attachment;
use futures_util::{
    future::{AbortHandle, AbortRegistration, Abortable},
    stream::{StreamExt, poll_fn},
};
use serde_json::Value;
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use ta_backup::{Client, Document};
use ta_config::Config;
use ta_db::Database;
use ta_telegram::{Backup, Download, FileOutcome};
use tokio::sync::{Mutex as Gate, OwnedMutexGuard, mpsc};

/// The files that download at once.
const SLOTS: usize = 3;
/// The files that download or wait. More stay pending in the database only.
pub(crate) const LIMIT: usize = 512;

/// Reads the files of one message through the receiving account's own client.
pub trait Files {
    /// Whether the whole file is at `to`.
    fn file(
        &self,
        message: (i64, i64),
        file: &Download,
        document: Option<&Document>,
        to: &Path,
    ) -> impl Future<Output = bool>;
    /// Telegram's own small picture of a video.
    fn still(
        &self,
        message: (i64, i64),
        thumb: &Download,
        document: Option<&Document>,
    ) -> impl Future<Output = Option<Vec<u8>>>;
}

impl Files for Backup<'_> {
    async fn file(&self, _: (i64, i64), file: &Download, _: Option<&Document>, to: &Path) -> bool {
        matches!(self.download(file, to).await, Ok(FileOutcome::Saved { .. }))
    }
    async fn still(
        &self,
        _: (i64, i64),
        thumb: &Download,
        _: Option<&Document>,
    ) -> Option<Vec<u8>> {
        self.read_small(thumb).await
    }
}

/// The caller's client, for a listener whose downloads nobody runs.
pub(crate) struct Inline<'c, C>(pub Gate<&'c mut C>);

impl<C: Client> Files for Inline<'_, C> {
    async fn file(
        &self,
        (chat, id): (i64, i64),
        _: &Download,
        document: Option<&Document>,
        to: &Path,
    ) -> bool {
        let Some(doc) = document else { return false };
        match self.0.lock().await.download(chat, id, doc).await {
            Ok(bytes) => tokio::fs::write(to, bytes).await.is_ok(),
            Err(_) => false,
        }
    }
    async fn still(
        &self,
        (chat, id): (i64, i64),
        _: &Download,
        document: Option<&Document>,
    ) -> Option<Vec<u8>> {
        self.0.lock().await.video_thumb(chat, id, document?).await
    }
}

/// Where an account's files and their rows go.
#[derive(Clone)]
pub(crate) struct Place<'a> {
    pub base: &'a Config,
    pub db: Database,
    pub account: i32,
}

struct Job {
    message: (i64, i64),
    storage: String,
    file: Attachment,
    gate: Arc<Gate<()>>,
    stop: AbortRegistration,
}

/// A file that downloads or waits. Its gate is closed while the finished file
/// takes its place and its row.
struct Active {
    message: (i64, i64),
    gate: Arc<Gate<()>>,
    abort: AbortHandle,
}
type Running = Arc<Mutex<HashMap<String, Active>>>;

fn lock(active: &Running) -> MutexGuard<'_, HashMap<String, Active>> {
    active.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The listener's end of the queue.
pub(crate) struct Queue<'a> {
    jobs: mpsc::UnboundedSender<Job>,
    active: Running,
    pub done: mpsc::UnboundedReceiver<(String, Value)>,
    /// None once somebody runs the downloads.
    pub worker: Option<FileDownloads<'a>>,
}

/// The other end: the files that `drive` and `apply` queue.
pub struct FileDownloads<'a> {
    place: Place<'a>,
    jobs: mpsc::UnboundedReceiver<Job>,
    active: Running,
    done: mpsc::UnboundedSender<(String, Value)>,
}

pub(crate) fn queue(place: Place<'_>) -> Queue<'_> {
    let (jobs, queued) = mpsc::unbounded_channel();
    let (finished, done) = mpsc::unbounded_channel();
    let active = Running::default();
    let worker = Some(FileDownloads {
        place,
        jobs: queued,
        active: active.clone(),
        done: finished,
    });
    Queue {
        jobs,
        active,
        done,
        worker,
    }
}

impl Queue<'_> {
    /// Queue the file of a pending row, once. With no place left, the row waits
    /// for the retry pass.
    pub fn push(&self, message: (i64, i64), storage: String, file: Attachment) {
        let (abort, stop) = AbortHandle::new_pair();
        let gate = Arc::<Gate<()>>::default();
        let mut active = lock(&self.active);
        if active.len() >= LIMIT || active.contains_key(&storage) {
            return;
        }
        let entry = Active {
            message,
            gate: gate.clone(),
            abort,
        };
        active.insert(storage.clone(), entry);
        let _ = self.jobs.send(Job {
            message,
            storage,
            file,
            gate,
            stop,
        });
    }

    /// Keep the files of this message from taking their place meanwhile.
    pub async fn hold(&self, message: (i64, i64)) -> Vec<OwnedMutexGuard<()>> {
        let gates: Vec<_> = lock(&self.active)
            .values()
            .filter(|a| a.message == message)
            .map(|a| a.gate.clone())
            .collect();
        let mut held = Vec::new();
        for gate in gates {
            held.push(gate.lock_owned().await);
        }
        held
    }

    pub fn cancel(&self, message: (i64, i64)) {
        lock(&self.active)
            .values()
            .filter(|a| a.message == message)
            .for_each(|a| a.abort.abort());
    }
}

impl<'a> FileDownloads<'a> {
    pub(crate) fn place(&self) -> &Place<'a> {
        &self.place
    }

    /// Download the files of live messages as they come. Run it beside `drive`.
    pub async fn run(self, files: &impl Files) {
        let Self {
            place,
            mut jobs,
            active,
            done,
        } = self;
        let (place, active, done) = (&place, &active, &done);
        poll_fn(move |cx| jobs.poll_recv(cx))
            .for_each_concurrent(SLOTS, |job| async move {
                let (message, file, storage) = (job.message, &job.file, &job.storage);
                let work = async {
                    let own = Some((storage.as_str(), job.gate));
                    let (saved, held) = file.fetch(place, files, message, own).await?;
                    let row = place.record(message, file, storage, &saved).await;
                    drop(held);
                    if let Some(row) = row.ok()? {
                        let _ = done.send((storage.clone(), row));
                    }
                    file.still(place, files, message, &saved).await;
                    Some(())
                };
                let _ = Abortable::new(work, job.stop).await;
                lock(active).remove(storage);
            })
            .await;
        std::future::pending().await
    }
}
