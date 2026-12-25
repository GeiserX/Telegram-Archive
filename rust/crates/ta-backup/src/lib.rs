// SPDX-License-Identifier: GPL-3.0-or-later
//! Incremental dialog capture. The caller supplies the transport,
//! an initialized database, the media directory and UTC observation times.
mod formatting;
mod media;
pub use formatting::{Formatting, archive_json};
pub use media::{DatabaseFile, archive_size};
mod store;

use chrono::NaiveDateTime;
use indexmap::IndexMap;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};
use store::Tx;
use ta_db::{Database, clean};

/// Match the entire account and chat components, including the final delimiter.
pub fn reaction_prefix(account: i32, chat: i64) -> String {
    format!("reaction_observed_us:{account}:{chat}:")
}

/// The listener journals a pending reaction snapshot under this prefix,
/// followed by `{chat}:{message}`.
pub fn listener_reaction_prefix(account: i32) -> String {
    format!("listener:reaction:{account}:")
}

/// Execute inside the chat purge transaction, after deleting its messages.
/// Bind [reaction_prefix], or [listener_reaction_prefix] followed by
/// `{chat}:`, as the sole parameter. Literal comparison avoids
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
    /// A value the database cannot hold, with its error code. Only the row
    /// that carries it fails: a repeat fails too, and other rows can go on.
    #[error("the archive database refused a value ({0})")]
    Refused(String),
    #[error("connection to the archive database lost")]
    Disconnected,
    /// SQLite: another program held the write lock for the whole wait.
    #[error("the archive database is locked by another program")]
    Locked,
    #[error("media storage operation failed")]
    Storage,
    /// Only the kind: the text of the system can hold a path.
    #[error("I/O error ({0:?})")]
    Io(std::io::ErrorKind),
    /// The folder that refused access, without a file name or a chat.
    #[error(transparent)]
    Denied(ta_files::Denied),
    #[error("incomplete document")]
    ShortDownload,
    /// The client keeps the cause. For a file it has logged it.
    #[error("client request failed")]
    Client,
    /// Telegram asks for a wait that is too long, or asked too often.
    #[error("a wait of {0} seconds is required")]
    Flood(u32),
    /// Telegram rejected the session. No file attempt can fix it, so the
    /// caller ends its pass and reports a sign-in problem.
    #[error("{SIGN_IN}")]
    Unauthorized,
}

/// What a rejected session tells the user: 9.14.2's sentence
/// (telegram_backup.py:1272), then the login page it names
/// (telegram_archive/__init__.py:25).
pub const SIGN_IN: &str = "Session not authorized. Please run authentication setup. \
    https://geiserx.github.io/Telegram-Archive/getting-started/telegram-login/";

impl Error {
    /// A stop and a rejected session. As in 9.x, any other error costs only
    /// its chat or its step.
    pub fn ends_the_run(&self) -> bool {
        matches!(self, Self::Interrupted | Self::Unauthorized)
    }
}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        // SQLITE_BUSY and SQLITE_LOCKED. The connection still works.
        if ta_db::sqlite_code(&e).is_some_and(|code| matches!(code & 0xff, 5 | 6)) {
            Self::Locked
        } else if ta_db::is_unavailable_sqlx_error(&e) {
            Self::Disconnected
        } else if let Some(code) = clean::refusal(&e) {
            Self::Refused(code)
        } else {
            Self::Database
        }
    }
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        ta_files::Denied::of(&e).map_or(Self::Io(e.kind()), Self::Denied)
    }
}

/// 9.16.2's line for a file that was not downloaded (telegram_backup.py:5707).
/// The cause holds no name, and no path but a folder that refused access.
pub fn download_failed(cause: impl std::fmt::Display) {
    ta_say::say!(Error, "telegram_backup", "Error downloading media: {cause}");
}

pub type Result<T> = std::result::Result<T, Error>;

/// The only trace of a value the database refused: no text, no name, no chat.
pub fn set_aside(target: &'static str, what: &str, message: i64, code: &str) {
    ta_say::log_line(
        ta_say::Level::Warn,
        target,
        format_args!("The database refused a {what}, set aside: message {message}, {code}"),
    );
}

/// False when the database refused the details of a chat. Its messages point at
/// the row and must not wait for them.
pub fn details_stored(result: Result<()>) -> Result<bool> {
    let Err(Error::Refused(code)) = result else {
        return result.map(|()| true);
    };
    ta_say::say!(
        Warn,
        "telegram_backup",
        "The database refused a chat's details ({code}); its messages continue"
    );
    Ok(false)
}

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

pub use ta_db::SenderProfile;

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
    /// The icon chosen for the folder, an emoji.
    pub emoticon: Option<String>,
    pub chat_ids: Vec<i64>,
}

/// History yields one message at a time in strictly ascending order. Report
/// cooperative cancellation with Error::Interrupted from next_message.
pub trait Client {
    /// Available for both sweep and listener upserts. None means private.
    fn shared_dialog(&self, _peer: i64) -> Option<SharedDialog<'_>> {
        None
    }
    /// How many times a history sweep asks for a file that came back
    /// short. 9.x tries a file in one loop of MEDIA_REFRESH_MAX_ATTEMPTS, 3
    /// by default (telegram_backup.py:4964-4966). A client whose transport
    /// runs that loop itself returns 1, so the setting is the whole budget.
    fn download_tries(&self) -> usize {
        media::HISTORY_TRIES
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
    /// Number of full history batches between sync cursor updates.
    fn checkpoint_interval(&self) -> i64 {
        1
    }
    /// Cap durable progress while still committing later rows. The cap must
    /// be the last safe ID before a retryable failure, never a page offset.
    /// Message order is checked independently of this limit.
    fn history_cursor_limit(&self) -> Option<i64> {
        None
    }
    /// Highest deliberately filtered message at the end of a successful read.
    fn filtered_through(&self) -> Option<i64> {
        None
    }
    fn dialogs(&mut self, archived: bool) -> impl Future<Output = Result<Vec<User>>> + Send;
    fn history(&mut self, peer: i64, after: i64) -> impl Future<Output = Result<()>> + Send;
    fn next_message(&mut self) -> impl Future<Output = Result<Option<Message>>> + Send;
    /// Called only after a history batch commits. Excludes rows already present.
    fn messages_inserted(&mut self, _count: usize) {}
    /// Called only after the topics of the last listing commit.
    fn topics_stored(&mut self) {}
    /// UTC receipt time of the current history result, sampled before any
    /// enrichment or download. Return the original page stamp for every
    /// buffered row, or the result's receipt time for an unbuffered read.
    /// Sampling the clock here would misdate delayed deliveries.
    fn history_observed_at(&self) -> NaiveDateTime;
    /// Return the complete declared contents. Report a short read with
    /// Error::ShortDownload, an exhausted request with Error::Client, and
    /// cooperative cancellation with Error::Interrupted.
    fn download(
        &mut self,
        peer: i64,
        message: i64,
        document: &Document,
    ) -> impl Future<Output = Result<Vec<u8>>> + Send;
    /// Save into a fresh, absent path owned by the writer. Leave a closed
    /// regular file and relinquish it on success. The writer cleans up on
    /// failure or cancellation. File transports can bypass the byte buffer.
    fn download_to(
        &mut self,
        peer: i64,
        message: i64,
        document: &Document,
        path: &Path,
    ) -> impl Future<Output = Result<()>> + Send {
        let download = self.download(peer, message, document);
        async move {
            let bytes = download.await?;
            if bytes.len() as u64 != document.size {
                return Err(Error::ShortDownload);
            }
            media::save_bytes(path, bytes).await
        }
    }
    /// Telegram's own thumbnail for the current message's video, animation
    /// or round video, when it has a usable one. It is asked for only when
    /// the file has no 320 px still yet. None skips it, and any failure is
    /// None: the still then comes from the file itself.
    fn video_thumb(
        &mut self,
        _peer: i64,
        _message: i64,
        _document: &Document,
    ) -> impl Future<Output = Option<Vec<u8>>> + Send {
        std::future::ready(None)
    }
    fn pinned(&mut self, peer: i64, limit: usize) -> impl Future<Output = Result<Vec<i64>>> + Send;
    fn folders(&mut self) -> impl Future<Output = Result<Vec<Folder>>> + Send;
}

pub struct Archive {
    db: Database,
    media: PathBuf,
    /// The folder whose size the statistics give.
    storage: PathBuf,
    account: i32,
    owner: i64,
    deduplicate: bool,
    thumbnail_cache: Option<PathBuf>,
    /// The messages of this run whose stored file sits behind a broken link.
    broken_links: Mutex<std::collections::HashSet<(i64, i64)>>,
    /// Turns true when the flag reset of a sweep that panicked or was
    /// dropped has finished. A receiver can be cloned, so a dropped wait
    /// leaves it for the next one.
    cut: Cut,
}

type Reset = tokio::sync::watch::Receiver<bool>;
type Cut = Arc<Mutex<Option<Reset>>>;

/// Set by the first one that reports a reset as failed or late.
type Reported = Arc<AtomicBool>;

/// Every reset that a drop started. See [resets].
static RESETS: Mutex<Vec<(Reset, Reported)>> = Mutex::new(Vec::new());

/// Docker kills a container 10 seconds after a stop. A lost database must not
/// use up that time.
const RESET_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Wait for the flag resets of all backups that panicked or were dropped, for
/// at most 3 seconds. Call it before the process exits. False if one still
/// runs: it holds its connection, so a close of the database would wait for it.
/// It goes on, but no later call waits for it.
pub async fn resets() -> bool {
    let list = || RESETS.lock().unwrap_or_else(PoisonError::into_inner);
    let runs = |reset: &Reset| reset.has_changed().is_ok() && !*reset.borrow();
    let started = list().clone();
    let _ = tokio::time::timeout(RESET_LIMIT, async {
        for (mut reset, _) in started.clone() {
            // An error means the runtime stopped and dropped the reset.
            let _ = reset.wait_for(|done| *done).await;
        }
    })
    .await;
    let mut ended = true;
    for (_, reported) in started.iter().filter(|(reset, _)| runs(reset)) {
        ended = false;
        if !reported.swap(true, Relaxed) {
            still_busy("the database did not answer in time");
        }
    }
    list().retain(|(reset, reported)| runs(reset) && !reported.load(Relaxed));
    ended
}

/// The flag stays until the next backup clears it.
fn still_busy(why: impl std::fmt::Display) {
    ta_say::say!(
        Warn,
        "telegram_backup",
        "Failed to clear backup_in_progress flag: {why}"
    );
}

/// A backup that has set the in-progress flag. As 9.x clears the flag in
/// `finally`, it stays set until [Running::end], after the last step of the
/// backup, and a backup that fails, panics or is dropped still clears it.
/// Drop cannot wait, so the runtime that ran the sweep runs the reset, even
/// when the sweep is dropped outside it. The reset clears only the flag this
/// sweep set, so a late one never clears a newer sweep's flag.
#[derive(Debug)]
pub struct Running {
    db: Database,
    media: PathBuf,
    storage: PathBuf,
    account: i32,
    runtime: Option<tokio::runtime::Handle>,
    stamp: Option<String>,
    cut: Cut,
    /// The sweep had chats to back up.
    walked: bool,
}

impl Running {
    /// Count the archive for the viewer. Like 9.x, not for a sweep that found
    /// no chat to back up.
    pub async fn statistics(&self, clock: impl FnOnce() -> NaiveDateTime) -> Result<()> {
        if !self.walked {
            return Ok(());
        }
        Archive::statistics(&self.db, self.account, &self.storage, &self.media, clock).await
    }

    /// The backup is over. A flag that cannot be cleared never fails it.
    pub async fn end(mut self) {
        if let Some(stamp) = &self.stamp
            && let Err(e) = Archive::clear_own(&self.db, self.account, stamp).await
        {
            still_busy(e);
        }
        self.stamp = None;
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let (Some(runtime), Some(stamp)) = (self.runtime.take(), self.stamp.take()) else {
            return;
        };
        let (db, account) = (self.db.clone(), self.account);
        let (done, cut) = tokio::sync::watch::channel(false);
        let reported = Reported::default();
        let late = reported.clone();
        runtime.spawn(async move {
            if let Err(e) = Archive::clear_own(&db, account, &stamp).await
                && !late.swap(true, Relaxed)
            {
                still_busy(e);
            }
            let _ = done.send(true);
        });
        RESETS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((cut.clone(), reported));
        *self.cut.lock().unwrap_or_else(PoisonError::into_inner) = Some(cut);
    }
}

/// Bound to the account and chat that prepared its file.
pub struct Prepared {
    account: i32,
    chat: i64,
    message: Message,
    observed_at: NaiveDateTime,
    raw: serde_json::Value,
    metadata: Option<HistoryMetadata>,
    media: Option<MediaMetadata>,
    download: media::Download,
}

impl Prepared {
    fn observe(
        archive: &Archive,
        chat: i64,
        client: &mut impl Client,
        mut message: Message,
        observed_at: NaiveDateTime,
    ) -> Result<Self> {
        let mut metadata = client.take_metadata();
        let (mut raw, mut media) = match &mut metadata {
            Some(fields) => (fields.raw.take(), fields.media.take()),
            None => (client.formatting(&message).raw(), None),
        };
        // Older clients only supply a Document. Keep its identity even if
        // the transfer fails or the message was already seen by a listener.
        if let Some(doc) = &message.document {
            let info = media.get_or_insert_default();
            if info.kind.is_empty() {
                info.kind = "document";
            }
            if *info.file_id.get_or_insert(doc.id) != doc.id {
                return Err(Error::Invalid);
            }
            info.size = info.size.or_else(|| i64::try_from(doc.size).ok());
            // An empty type is no type, as in 9.x: a photo has none.
            if info.mime.as_deref() == Some("") {
                info.mime = None;
            }
            if info.mime.is_none() && !doc.mime_type.is_empty() {
                info.mime = Some(doc.mime_type.clone());
            }
        }
        // Cleaned before anything compares it with the archive.
        let pg = archive.db.is_postgres();
        clean::json(pg, &mut raw);
        clean::fix(pg, &mut message.text, usize::MAX);
        clean::fix(pg, &mut message.sender.first_name, usize::MAX);
        for quote in metadata.iter_mut().flat_map(|f| &mut f.quote) {
            clean::fix(pg, quote, usize::MAX);
        }
        if let Some(file) = &mut media {
            file.name.iter_mut().for_each(|s| clean::fix(pg, s, 255));
            file.mime.iter_mut().for_each(|s| clean::fix(pg, s, 100));
        }
        Ok(Self {
            account: archive.account,
            chat,
            message,
            observed_at,
            raw,
            metadata,
            media,
            download: media::Download::Deferred,
        })
    }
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
            storage: media.clone(),
            media,
            owner,
            account,
            deduplicate: true,
            thumbnail_cache: None,
            broken_links: Mutex::default(),
            cut: Default::default(),
        })
    }

    /// DEDUPLICATE_MEDIA: share identical files through `_shared`, or keep
    /// each file at its chat path. On by default.
    pub fn deduplicate_media(mut self, on: bool) -> Self {
        self.deduplicate = on;
        self
    }

    /// How many downloaded media rows this run met whose link into
    /// `_shared` points at nothing.
    pub fn broken_links(&self) -> usize {
        self.broken_links.lock().unwrap().len()
    }

    /// THUMBNAIL_CACHE_DIR as the viewer reads it, where a stored file's
    /// 320 px still is saved. None means `<media>/.thumbs`.
    pub fn thumbnail_cache(mut self, dir: Option<PathBuf>) -> Self {
        self.thumbnail_cache = dir;
        self
    }

    /// BACKUP_PATH. The statistics give the size of everything in it, as
    /// [archive_size] does. Without it they give the size of the media folder.
    pub fn backup_path(mut self, dir: PathBuf) -> Self {
        self.storage = std::path::absolute(&dir).unwrap_or(dir);
        self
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
        self.sweep_with_clock(client, now, batch_size, || ta_clock::now().naive_utc())
            .await
    }

    /// Replay uses a frozen step clock. Read the clock after counting, just
    /// as in a live sweep, independently of the backup start stamp.
    pub async fn sweep_with_clock(
        &self,
        client: &mut impl Client,
        now: NaiveDateTime,
        batch_size: NonZeroUsize,
        clock: impl FnOnce() -> NaiveDateTime,
    ) -> Result<()> {
        let mut running = self.begin(now).await?;
        let mut outcome = self.run(&mut running, client, now, batch_size).await;
        if outcome.is_ok() {
            outcome = running.statistics(clock).await;
        }
        running.end().await;
        outcome
    }

    /// Mark the backup as running before it lists the chats, as in 9.x. The
    /// mark of a killed backup ends with this one.
    pub async fn begin(&self, now: NaiveDateTime) -> Result<Running> {
        self.settle().await;
        let mut running = Running {
            db: self.db.clone(),
            media: self.media.clone(),
            storage: self.storage.clone(),
            account: self.account,
            runtime: tokio::runtime::Handle::try_current().ok(),
            stamp: None,
            cut: self.cut.clone(),
            walked: false,
        };
        if let Err(e) = self.start(now, &mut running.stamp).await {
            running.end().await;
            return Err(e);
        }
        Ok(running)
    }

    /// Back up the chats and folders of the account. The caller then runs the
    /// later steps, [Running::statistics] among them, and calls [Running::end].
    pub async fn run(
        &self,
        running: &mut Running,
        client: &mut impl Client,
        now: NaiveDateTime,
        batch_size: NonZeroUsize,
    ) -> Result<()> {
        running.walked |= self.capture(client, now, batch_size.get()).await?;
        Ok(())
    }

    /// Wait for the flag reset of a sweep that panicked or was dropped. A new
    /// sweep waits for it first. Call it before the process exits.
    /// A dropped wait leaves the reset for the next one.
    pub async fn settle(&self) {
        let cut = self
            .cut
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(mut cut) = cut {
            // An error means the runtime stopped and dropped the reset.
            let _ = cut.wait_for(|done| *done).await;
        }
    }

    async fn capture(
        &self,
        client: &mut impl Client,
        now: NaiveDateTime,
        batch_size: usize,
    ) -> Result<bool> {
        let regular = client.dialogs(false).await?;
        let archived = client.dialogs(true).await?;
        if regular.is_empty() && archived.is_empty() {
            return Ok(false);
        }
        let mut seen = HashSet::new();
        let mut senders = HashMap::new();
        let mut chats: VecDeque<_> = regular
            .into_iter()
            .map(|p| (p, false, true))
            .chain(archived.into_iter().map(|p| (p, true, true)))
            .filter(|(peer, ..)| seen.insert(peer.id))
            .collect();
        while let Some((peer, archived, first)) = chats.pop_front() {
            // As 9.x (telegram_backup.py:1846), an error costs only its chat,
            // whose cursor stays at its last stored page. As there, no log
            // line names the chat: its ID can be a person. A stop and a
            // rejected session still end the sweep.
            match self
                .chat(client, &peer, archived, &mut senders, now, batch_size)
                .await
            {
                Err(e) if !e.ends_the_run() => {
                    let again = first && matches!(e, Error::Disconnected);
                    let next = if again {
                        " It runs once more after the other chats."
                    } else {
                        ""
                    };
                    ta_say::say!(
                        Error,
                        "telegram_backup",
                        "Error backing up chat: {e}.{next}"
                    );
                    // A lost database fails every other chat too, each after
                    // the full wait for a connection.
                    if matches!(e, Error::Database | Error::Disconnected) {
                        self.reachable().await?;
                    }
                    // 9.x repeats the write in place, so one short cut costs
                    // no chat there. The second try goes on at the cursor.
                    if again {
                        chats.push_back((peer, archived, false));
                    }
                }
                result => result?,
            }
        }
        let folders = match client.folders().await {
            Ok(folders) => self.folders(&folders, now).await.map(|()| folders.len()),
            Err(error) => Err(error),
        };
        match folders {
            Ok(0) => {}
            Ok(count) => ta_say::say!(Info, "telegram_backup", "Backed up {count} chat folders"),
            Err(e) if !e.ends_the_run() => {
                ta_say::say!(
                    Warn,
                    "telegram_backup",
                    "Failed to backup chat folders: {e}. Keeping the previous list."
                )
            }
            Err(error) => return Err(error),
        }
        Ok(true)
    }

    async fn chat(
        &self,
        client: &mut impl Client,
        peer: &User,
        archived: bool,
        senders: &mut HashMap<i64, User>,
        now: NaiveDateTime,
        batch_size: usize,
    ) -> Result<()> {
        let chat = peer.id;
        let shared = client.shared_dialog(chat);
        let forum = shared.is_some_and(|d| d.forum);
        let mut tx = self.writer().await?;
        let details = tx.chat(self.account, peer, shared, Some(archived), now);
        if !details_stored(details.await)? {
            tx = self.writer().await?;
            tx.bare_chat(self.account, chat, shared, now).await?;
        }
        let mut cursor = tx.cursor(self.account, chat).await?;
        tx.commit().await?;
        let avatars = if shared.is_some() {
            "avatars/chats"
        } else {
            "avatars/users"
        };
        // 9.x makes the avatar folder for every chat. A folder that
        // cannot be made costs only the avatars, never the history.
        if let Err(e) = tokio::fs::create_dir_all(self.media.join(avatars)).await {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Could not create the avatar folder: {e}"
            );
        }
        if forum {
            self.refresh_topics(client, chat, now).await?;
        }
        client.history(chat, cursor).await?;
        let mut batch = Vec::new();
        let mut batches = 0;
        let mut pending = 0_i32;
        while let Some(message) = client.next_message().await? {
            if message.id <= cursor {
                return Err(Error::Invalid);
            }
            cursor = message.id;
            let observed_at = client.history_observed_at();
            let mut item = Prepared::observe(self, chat, client, message, observed_at)?;
            let message = &item.message;
            // Preserve the legacy client's eager sender behavior.
            if item.metadata.is_none()
                && message.sender.id > 0
                && senders.get(&message.sender.id) != Some(&message.sender)
            {
                let mut tx = self.writer().await?;
                tx.sender(&message.sender, now).await?;
                tx.commit().await?;
                senders.insert(message.sender.id, message.sender.clone());
            }
            let tries = client.download_tries();
            item.download = self.document(client, chat, &item, tries).await?;
            batch.push(item);
            pending = pending.checked_add(1).ok_or(Error::Invalid)?;
            if batch.len() == batch_size {
                batches += 1;
                if batches >= client.checkpoint_interval() {
                    let inserted = self
                        .checkpoint(chat, &batch, client.history_cursor_limit(), pending, now)
                        .await?;
                    client.messages_inserted(inserted);
                    batches = 0;
                    pending = 0;
                } else {
                    let (inserted, refused) =
                        self.store(chat, &batch, &[], now, false, None).await?;
                    pending -= refused as i32;
                    client.messages_inserted(inserted);
                }
                batch.clear();
            }
        }
        if !batch.is_empty() {
            let inserted = self
                .checkpoint(chat, &batch, client.history_cursor_limit(), pending, now)
                .await?;
            client.messages_inserted(inserted);
            batches = 0;
            pending = 0;
        }
        // Only after all preceding rows are durable. Never use a page offset
        // here, since it may include placeholders or unread rows.
        let last = client.filtered_through().unwrap_or(cursor).max(cursor);
        let last = last.min(client.history_cursor_limit().unwrap_or(last));
        if batches > 0 || last > cursor {
            let mut tx = self.writer().await?;
            tx.advance(self.account, chat, last, pending, now).await?;
            tx.commit().await?;
        }
        let pins = match client.pinned(chat, 100).await {
            Ok(pins) => self.pins(chat, &pins).await,
            Err(err) => Err(err),
        };
        // 9.x never fails a chat for its pins, its topics or the folders. A lost
        // connection gives the chat its second try, for the pins and the maps.
        match pins {
            Ok(()) => {}
            Err(e) if !e.ends_the_run() && !matches!(e, Error::Disconnected) => {
                ta_say::say!(
                    Debug,
                    "telegram_backup",
                    "Could not sync pinned messages: {e}. Keeping the previous list."
                )
            }
            Err(err) => return Err(err),
        }
        if forum {
            self.refresh_topics(client, chat, now).await?;
        }
        Ok(())
    }

    async fn refresh_topics(
        &self,
        client: &mut impl Client,
        chat: i64,
        now: NaiveDateTime,
    ) -> Result<()> {
        let saved = match client.topics(chat).await {
            Ok(topics) => self.topics(chat, topics, now).await,
            Err(err) => Err(err),
        };
        match saved {
            Err(e) if !e.ends_the_run() => {
                ta_say::say!(
                    Warn,
                    "telegram_backup",
                    "Could not refresh forum topics: {e}. Continuing history capture."
                );
                Ok(())
            }
            Ok(()) => {
                client.topics_stored();
                Ok(())
            }
            result => result,
        }
    }

    async fn topics(&self, chat: i64, topics: Vec<ForumTopic>, now: NaiveDateTime) -> Result<()> {
        if topics.is_empty() {
            return Ok(());
        }
        let mut tx = self.writer().await?;
        for topic in topics {
            tx.topic(self.account, chat, &topic, now).await?;
        }
        tx.commit().await
    }

    async fn checkpoint(
        &self,
        chat: i64,
        batch: &[Prepared],
        limit: Option<i64>,
        pending: i32,
        now: NaiveDateTime,
    ) -> Result<usize> {
        let last = batch.last().ok_or(Error::Invalid)?.message.id;
        // A buffered client may already know about a failure beyond this batch.
        let through = last.min(limit.unwrap_or(last));
        if through < 0 {
            return Err(Error::Invalid);
        }
        let cursor = Some((through, pending));
        let (inserted, _) = self.store(chat, batch, &[], now, false, cursor).await?;
        Ok(inserted)
    }

    /// Prepare media before opening a transaction or taking any account lock.
    pub async fn prepare_recovery(
        &self,
        chat: i64,
        message: Message,
        client: &mut impl Client,
    ) -> Result<Prepared> {
        let observed_at = client.history_observed_at();
        let mut item = Prepared::observe(self, chat, client, message, observed_at)?;
        let tries = client.download_tries();
        item.download = self.document(client, chat, &item, tries).await?;
        Ok(item)
    }

    /// Commit one batch without updating the incremental sweep cursor.
    /// Reject the whole batch if any row was prepared for another account or chat.
    /// Returns how many messages the database refused.
    pub async fn recover(
        &self,
        chat: i64,
        batch: &[Prepared],
        now: NaiveDateTime,
    ) -> Result<usize> {
        self.recover_enriched(chat, batch, &[], now).await
    }

    /// Commit a recovered batch and its legacy topic, quote, edit and media
    /// fields, so a failed enrichment leaves the rows eligible for recovery.
    pub async fn recover_enriched(
        &self,
        chat: i64,
        batch: &[Prepared],
        extras: &[Extra],
        now: NaiveDateTime,
    ) -> Result<usize> {
        let (_, refused) = self.store(chat, batch, extras, now, true, None).await?;
        Ok(refused)
    }

    /// Commit a batch with its cursor. When the database refuses a value, write
    /// each message in its own transaction instead, then without its details,
    /// set aside what cannot be stored even so, and move the cursor past it. Any
    /// other error ends the batch before the cursor. Counts the new messages and
    /// the refused ones.
    async fn store(
        &self,
        chat: i64,
        batch: &[Prepared],
        extras: &[Extra],
        now: NaiveDateTime,
        recovery: bool,
        cursor: Option<(i64, i32)>,
    ) -> Result<(usize, usize)> {
        let write = async |batch: &[Prepared], cursor: Option<(i64, i32)>, bare: bool| {
            let (mut tx, inserted) = self.write_batch(chat, batch, now, recovery, bare).await?;
            let own = |e: &&Extra| batch.iter().any(|m| m.message.id == e.id);
            tx.enrich(self.account, chat, extras.iter().filter(own))
                .await?;
            if let Some((last, count)) = cursor {
                tx.advance(self.account, chat, last, count, now).await?;
            }
            tx.commit().await?;
            Ok::<_, Error>(inserted)
        };
        match write(batch, cursor, false).await {
            Err(Error::Refused(_)) => {}
            result => return result.map(|inserted| (inserted, 0)),
        }
        let (mut inserted, mut refused) = (0, 0_i32);
        for item in batch {
            let id = item.message.id;
            let one = std::slice::from_ref(item);
            let code = match write(one, None, false).await {
                Err(Error::Refused(code)) => code,
                result => {
                    inserted += result?;
                    continue;
                }
            };
            match write(one, None, true).await {
                Err(Error::Refused(code)) => {
                    refused += 1;
                    set_aside("telegram_archive.telegram_backup", "message", id, &code);
                }
                result => {
                    inserted += result?;
                    ta_say::say!(
                        Warn,
                        "telegram_backup",
                        "The database refused a detail ({code}). Retried message {id} without the sender profile, file download details or reaction counts."
                    );
                }
            }
        }
        if let Some((last, count)) = cursor {
            write(&[], Some((last, count - refused)), false).await?;
        }
        Ok((inserted, refused as usize))
    }

    /// `bare`: without the sender's details, the file row and the reactions.
    async fn write_batch(
        &self,
        chat: i64,
        batch: &[Prepared],
        now: NaiveDateTime,
        recovery: bool,
        bare: bool,
    ) -> Result<(Tx, usize)> {
        if batch
            .iter()
            .any(|item| item.account != self.account || item.chat != chat)
        {
            return Err(Error::Invalid);
        }
        let mut tx = self.writer().await?;
        tx.lock_chats(self.account, std::iter::once(chat)).await?;
        let mut count = 0;
        for item in batch {
            let profile = item.metadata.as_ref().and_then(|f| f.sender.as_ref());
            if let Some(profile) = profile.filter(|_| !bare) {
                tx.profile(item.message.sender.id, profile, now).await?;
            } else if !bare && recovery && item.metadata.is_none() && item.message.sender.id > 0 {
                tx.sender(&item.message.sender, now).await?;
            }
            let inserted = tx
                .insert(self.account, chat, item, self.owner, now, "backup")
                .await?;
            count += usize::from(inserted);
            if bare {
                continue;
            }
            tx.save_media(self.account, chat, item, now).await?;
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
        Ok((tx, count))
    }

    pub fn listener(&self) -> Listener<'_> {
        Listener {
            archive: self,
            pending: IndexMap::new(),
        }
    }
}

/// Fields the legacy capture stored beside a recovered message.
pub struct Extra {
    pub id: i64,
    pub top: Option<i64>,
    pub quote: Option<String>,
    pub hidden: bool,
    pub media: Option<(&'static str, i64)>,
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

    /// Apply one live event. True when it added a new message.
    pub async fn dispatch(
        &mut self,
        client: &mut impl Client,
        peer: &User,
        event: Update,
        now: NaiveDateTime,
    ) -> Result<bool> {
        let db = self.archive;
        let chat = peer.id;
        let edit = matches!(event, Update::Edit(_));
        let mut message = match event {
            Update::Reactions(id, counts) => {
                self.observe(chat, id, counts, false, now);
                return Ok(false);
            }
            Update::Delete(id) => {
                db.delete(chat, id, now).await?;
                return Ok(false);
            }
            Update::Edit(message) | Update::New(message) => message,
        };
        let counts = message.reactions.take();
        let mut item = Prepared::observe(db, chat, client, message, now)?;
        self.observe_message(chat, item.message.id, counts, item.metadata.as_ref(), now);
        if edit {
            let mut tx = db.writer().await?;
            let outcome = tx
                .edit(db.account, chat, &item, now, store::Origin::Live)
                .await?;
            if matches!(outcome, store::Edit::Attachment) {
                // Commit the replacement identity and any filter decision
                // before starting transport. A late completion rechecks it.
                tx.save_media(db.account, chat, &item, now).await?;
            }
            tx.commit().await?;
            match outcome {
                store::Edit::Missing => {}
                store::Edit::Existing => return Ok(false),
                store::Edit::Attachment => {
                    item.download = db.document(client, chat, &item, 1).await?;
                    if !matches!(item.download, media::Download::Deferred) {
                        let mut tx = db.writer().await?;
                        tx.save_media(db.account, chat, &item, now).await?;
                        tx.commit().await?;
                    }
                    return Ok(false);
                }
            }
        }
        item.download = db.document(client, chat, &item, 1).await?;
        // The live listener inserts a new attachment only after publication.
        // History retries an incomplete transfer at its own observation time.
        // Replacements above already have an identity and retain it on error.
        if matches!(item.download, media::Download::Pending(_)) {
            item.media = None;
        }
        let mut tx = db.writer().await?;
        tx.chat(db.account, peer, client.shared_dialog(chat), None, now)
            .await?;
        if let Some(profile) = item.metadata.as_ref().and_then(|f| f.sender.as_ref()) {
            tx.profile(item.message.sender.id, profile, now).await?;
        } else if item.metadata.is_none() && item.message.sender.id > 0 {
            tx.sender(&item.message.sender, now).await?;
        }
        let inserted = tx
            .insert(db.account, chat, &item, db.owner, now, "listener")
            .await?;
        tx.save_media(db.account, chat, &item, now).await?;
        tx.commit().await?;
        Ok(inserted)
    }

    /// Preserve first arrival order while retaining only the newest snapshot.
    /// Leave the queue intact if the transaction fails. Return the messages
    /// whose aggregate the commit changed, decided under the write lock.
    pub async fn flush(&mut self, _now: NaiveDateTime) -> Result<Vec<(i64, i64)>> {
        let mut changed = vec![];
        if self.pending.is_empty() {
            return Ok(changed);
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
            if tx
                .reconcile(
                    self.archive.account,
                    chat,
                    id,
                    &snapshot.counts,
                    snapshot.at,
                    "listener",
                )
                .await?
            {
                changed.push((chat, id));
            }
        }
        tx.commit().await?;
        self.pending.clear();
        Ok(changed)
    }
}
