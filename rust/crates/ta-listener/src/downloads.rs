// SPDX-License-Identifier: GPL-3.0-or-later
//! Files of live messages. They download beside the updates, three at a time
//! for each account as in 9.x (listener.py), so a slow file or a long wait
//! from Telegram delays no message, edit or deletion.
//!
//! The message and its pending media row are stored first, in one transaction.
//! The row is what counts: a full queue, a failure, a stop or a crash leaves it
//! pending, and the retry pass of a later backup fetches the file, within its
//! limits and filters. A file that an edit replaced while it loaded has only the
//! running download: Telegram no longer gives it, so a stop loses it, as in 9.x.
//!
//! Map pictures and the refresh of a chat's title and photo take the same
//! queue, one of each at a time. The next backup makes up for lost ones too.
//!
//! So does the rest of a long rich message that arrived cut. No backup fills in
//! a cut text, so a journal row in the archive keeps it for the next start,
//! which asks for at most `LIMIT` of them.
use crate::{
    driver::{Cut, log_partial},
    media::{Attachment, Failure, check},
};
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
use ta_assets::{
    avatar::Capture,
    map::{self, Location, Previews},
};
use ta_backup::{Client, Document};
use ta_config::AccountScopedConfig;
use ta_db::Database;
use ta_telegram::{
    Backup, Download, Error, FileOutcome, Retry,
    tl::types::{self, MessageService},
};
use tokio::{
    sync::{Mutex as Gate, Semaphore, mpsc},
    time::{Duration, Instant},
};

/// The files that download at once.
const SLOTS: usize = 3;
/// The work that runs or waits. More files stay pending in the database only.
pub(crate) const LIMIT: usize = 512;

/// Reads the files of one message through the receiving account's own client.
pub trait Files {
    /// Write the whole file to `to`.
    fn file(
        &self,
        message: (i64, i64),
        file: &Download,
        document: Option<&Document>,
        to: &Path,
    ) -> impl Future<Output = Result<(), Failure>>;
    /// Telegram's own small picture of a video.
    fn still(
        &self,
        message: (i64, i64),
        thumb: &Download,
        document: Option<&Document>,
    ) -> impl Future<Output = Option<Vec<u8>>>;
    /// The message as Telegram has it now.
    fn whole(
        &self,
        _: (i64, i64),
    ) -> impl Future<Output = ta_telegram::Result<Option<types::Message>>> {
        std::future::ready(Err(ta_telegram::Error::Disconnected))
    }
    /// Telegram's map pictures.
    fn maps(&self) -> Option<&impl map::Source> {
        None::<&Backup<'static>>
    }
    /// Read a chat's title and photo again after this service message.
    fn chat(&self, _: &Capture<'_>, _: &MessageService) -> impl Future<Output = ()> {
        std::future::ready(())
    }
}

impl Files for Backup<'_> {
    async fn file(
        &self,
        _: (i64, i64),
        file: &Download,
        _: Option<&Document>,
        to: &Path,
    ) -> Result<(), Failure> {
        match self.download(file, to).await? {
            FileOutcome::Saved { .. } => Ok(()),
            FileOutcome::Exists => Err(Failure::NoFile),
        }
    }
    async fn still(
        &self,
        _: (i64, i64),
        thumb: &Download,
        _: Option<&Document>,
    ) -> Option<Vec<u8>> {
        self.read_small(thumb).await
    }
    async fn whole(&self, message: (i64, i64)) -> ta_telegram::Result<Option<types::Message>> {
        // Once, as in 9.x: the rest of a text is not worth a wait.
        crate::driver::fetch(&self.with_retry(Retry::ONCE), message).await
    }
    fn maps(&self) -> Option<&impl map::Source> {
        Some(self)
    }
    async fn chat(&self, capture: &Capture<'_>, event: &MessageService) {
        // The threshold for short waits is for media.
        capture.chat_action(self.with_short_floods(0), event).await;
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
    ) -> Result<(), Failure> {
        let doc = document.ok_or(Failure::NoFile)?;
        let bytes = self.0.lock().await.download(chat, id, doc).await?;
        check(bytes.len() as u64, doc.size)?;
        Ok(tokio::fs::write(to, bytes).await?)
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
pub(crate) struct Place<'a> {
    pub config: AccountScopedConfig<'a>,
    pub owner: i64,
    pub db: Database,
    pub account: i32,
}

pub(crate) enum Work {
    File(Box<Attachment>),
    Map(Location),
    Chat(Box<MessageService>),
    Rich(Cut),
}

/// What the loop writes when work ends.
pub(crate) enum Done {
    File(String, Value),
    /// None if it did not come, but a later try can bring it.
    Rich((i64, i64), Cut, Option<Option<Box<types::Message>>>),
}

struct Job {
    message: (i64, i64),
    /// The media id of a file. Any other work has its own name here.
    key: String,
    work: Work,
    stop: AbortRegistration,
}

/// Work that runs or waits.
struct Active {
    message: (i64, i64),
    abort: AbortHandle,
}
type Running = Arc<Mutex<HashMap<String, Active>>>;

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Telegram gives this text at no later try either.
fn refused(error: &Error) -> bool {
    match error {
        Error::Invalid(_) => true,
        Error::Rpc { code, name, .. } => (400..420).contains(code) && !name.starts_with("AUTH_KEY"),
        _ => false,
    }
}

/// The listener's end of the queue.
pub(crate) struct Queue<'a> {
    jobs: mpsc::UnboundedSender<Job>,
    active: Running,
    pub done: mpsc::UnboundedReceiver<Done>,
    /// None once somebody runs the downloads.
    pub worker: Option<FileDownloads<'a>>,
}

/// The other end: the files that `drive` and `apply` queue.
pub struct FileDownloads<'a> {
    place: Place<'a>,
    jobs: mpsc::UnboundedReceiver<Job>,
    active: Running,
    done: mpsc::UnboundedSender<Done>,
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
    /// Queue this work, once, if somebody runs the queue. With no place left, it is the backup's: a file's
    /// row waits for the retry pass. A hard deletion of `message` ends the work.
    /// False if nobody will do it.
    pub fn push(&self, message: (i64, i64), key: String, work: Work) -> bool {
        if self.worker.is_some() {
            return false;
        }
        let (abort, stop) = AbortHandle::new_pair();
        let mut active = lock(&self.active);
        if active.contains_key(&key) {
            return true;
        }
        if active.len() >= LIMIT {
            return false;
        }
        active.insert(key.clone(), Active { message, abort });
        let _ = self.jobs.send(Job {
            message,
            key,
            work,
            stop,
        });
        true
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
        let (slots, texts, maps, chats) = (
            &Semaphore::new(SLOTS),
            &Semaphore::new(SLOTS),
            &Gate::new(Previews::listener()),
            // In turn, so that the newest title is written last.
            &Gate::new(()),
        );
        // Telegram's flood wait for texts ends here. None is asked for before.
        let paused = &Mutex::new(None::<Instant>);
        // `LIMIT` bounds the queue, and each kind of work has its own places.
        poll_fn(move |cx| jobs.poll_recv(cx))
            .for_each_concurrent(None, |job| async move {
                let (message, key) = (job.message, &job.key);
                let work = async {
                    match &job.work {
                        Work::File(file) => {
                            let _slot = slots.acquire().await.ok()?;
                            let saved = file
                                .fetch(place, files, message, Some(key.as_str()))
                                .await?;
                            let row = place.record(message, file, key, &saved).await;
                            // The row stays pending for the next backup, unless the
                            // commit worked and only its answer was lost.
                            let row = row.inspect_err(|e| {
                                let (id, why) = (message.1, ta_db::describe_sqlx_error(e));
                                ta_say::say!(
                                    Warn,
                                    "listener",
                                    "Could not confirm recording the downloaded file for message {id}, {why}"
                                );
                            });
                            if let Some(row) = row.ok()? {
                                let _ = done.send(Done::File(key.clone(), row));
                            }
                            file.still(place, files, message, &saved).await;
                        }
                        Work::Map(point) => {
                            let mut maps = maps.lock().await;
                            let (db, config) = (&place.db, &place.config);
                            // It writes only to a message that still shows this place.
                            let saved = maps
                                .capture(db, place.account, config, files.maps(), point.clone())
                                .await;
                            if let Err(e) = saved {
                                ta_say::say!(
                                    Warn,
                                    "listener",
                                    "Could not store a map picture ({})",
                                    ta_db::describe_sqlx_error(&e)
                                );
                            }
                        }
                        Work::Chat(event) => {
                            let _turn = chats.lock().await;
                            let capture = Capture {
                                db: &place.db,
                                account: place.account,
                                owner: place.owner,
                                scope: &place.config,
                            };
                            files.chat(&capture, event).await;
                        }
                        Work::Rich(cut) => {
                            let _slot = texts.acquire().await.ok()?;
                            let whole = |m: Option<types::Message>| {
                                m.filter(|m| cut.completes(m, message)).map(Box::new)
                            };
                            let pause = lock(paused).is_some_and(|end| Instant::now() < end);
                            let full = if pause {
                                None
                            } else {
                                match files.whole(message).await {
                                    Ok(m) => Some(whole(m)),
                                    Err(Error::Flood { seconds, .. }) => {
                                        let wait = Duration::from_secs(seconds.into());
                                        let mut end = lock(paused);
                                        *end = (*end).max(Instant::now().checked_add(wait));
                                        None
                                    }
                                    Err(e) => {
                                        log_partial(&e);
                                        refused(&e).then_some(None)
                                    }
                                }
                            };
                            let _ = done.send(Done::Rich(message, cut.clone(), full));
                        }
                    }
                    Some(())
                };
                let _ = Abortable::new(work, job.stop).await;
                lock(active).remove(key);
            })
            .await;
        std::future::pending().await
    }
}
