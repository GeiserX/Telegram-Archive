// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    dialogs::Dialog,
    mapping::{self, Attachment, Names},
};
use std::{collections::HashMap, path::Path, sync::OnceLock, time::Duration};
use ta_config::{AccountScopedConfig, MediaConfig};
use ta_telegram::{
    Backup, Download, Error, FileOutcome, Observation, Page, PeerId, PeerRef, Result, TopicCursor,
    tl::enums::{self as e, messages::Messages},
};
use ta_telegram::{DownloadOptions, Options, Parallel, Retry};

pub(crate) struct HistoryPage {
    pub received: chrono::NaiveDateTime,
    pub messages: Vec<e::Message>,
    pub names: Names,
    pub profiles: HashMap<i64, ta_backup::SenderProfile>,
    pub next: Option<i32>,
}

pub(crate) type Topics = Page<Vec<e::ForumTopic>, TopicCursor>;

pub(crate) trait Source: Send + Sync + ta_assets::map::Source {
    fn followed_dialog(
        &self,
        id: PeerId,
        hint: Option<PeerRef>,
    ) -> impl Future<Output = Result<Option<Dialog>>> + Send;
    fn page(&self, peer: PeerRef, after: i32) -> impl Future<Output = Result<HistoryPage>> + Send;
    /// What the account's own session knows these ids as, without a request.
    fn session_names(&self, _ids: &[i64]) -> impl Future<Output = Names> + Send {
        std::future::ready(Names::new())
    }
    fn description(
        &self,
        peer: PeerRef,
    ) -> impl Future<Output = Result<(Option<String>, Option<i32>)>> + Send;
    fn topics(&self, cursor: TopicCursor) -> impl Future<Output = Result<Topics>> + Send;
    fn lookup_message(
        &self,
        _peer: PeerRef,
        _id: i32,
    ) -> impl Future<Output = Result<Option<e::Message>>> + Send {
        std::future::ready(Ok(None))
    }
    fn pins(&self, peer: PeerRef) -> impl Future<Output = Result<Vec<i64>>> + Send;
    fn rich(&self, peer: PeerRef, id: i32) -> impl Future<Output = Result<Vec<e::Message>>> + Send;
    fn icons(&self, ids: &[i64]) -> impl Future<Output = Result<Vec<e::Document>>> + Send;
    fn save(
        &self,
        file: &Download,
        path: &Path,
        options: &DownloadOptions<'_>,
        short_wait: i64,
    ) -> impl Future<Output = Result<FileOutcome>> + Send;
    fn refresh(&self, peer: PeerRef, id: i32) -> impl Future<Output = Result<e::Message>> + Send;
    fn refresh_policy(&self) -> &RefreshPolicy {
        RefreshPolicy::from_env()
    }
}

/// How often a file is tried and how long one message refresh may take.
/// Read the way 9.x's `_get_int_env` reads them (telegram_backup.py:131-139,
/// defaults at :176 and :178).
pub struct RefreshPolicy {
    /// Download attempts in total, the first one included. `0` means none,
    /// like 9.x's empty `range(MEDIA_REFRESH_MAX_ATTEMPTS)`.
    pub max_attempts: u64,
    /// Deadline for fetching the message again.
    pub timeout: Duration,
    /// The first pause after a media location error, doubled per attempt.
    pub backoff_min: f64,
    /// The longest such pause, before the jitter.
    pub backoff_max: f64,
}

impl RefreshPolicy {
    pub fn from_env() -> &'static RefreshPolicy {
        static POLICY: OnceLock<RefreshPolicy> = OnceLock::new();
        POLICY.get_or_init(|| Self::from_lookup(|key| ta_config::environment::var(key).ok()))
    }

    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let integer = |key: &str, default: u64| {
            let Some(raw) = lookup(key) else {
                return default;
            };
            match raw.trim().parse::<i64>() {
                Ok(value) => value.max(0) as u64,
                Err(_) => {
                    // Never print the raw value.
                    ta_say::say!(
                        Warn,
                        "telegram_backup",
                        "Invalid {key}, using default={default}"
                    );
                    default
                }
            }
        };
        // As 9.x's `_get_float_env` (telegram_backup.py:142-150, defaults
        // at :155-156).
        let float = |key: &str, default: f64| {
            let Some(raw) = lookup(key) else {
                return default;
            };
            match raw.trim().parse::<f64>() {
                Ok(value) if !value.is_nan() => value,
                _ => {
                    ta_say::say!(
                        Warn,
                        "telegram_backup",
                        "Invalid {key}, using default={default:.1}"
                    );
                    default
                }
            }
        };
        Self {
            max_attempts: integer("MEDIA_REFRESH_MAX_ATTEMPTS", 3),
            timeout: Duration::from_secs(integer("MEDIA_REFRESH_TIMEOUT_SECONDS", 120)),
            backoff_min: float("BACKOFF_MIN_SECONDS", 2.0),
            backoff_max: float("BACKOFF_MAX_SECONDS", 300.0),
        }
    }

    /// The pause before the next attempt after a media location error, as
    /// 9.x's `_media_retry_backoff_seconds` (telegram_backup.py:197-204):
    /// the doubled pause up to its cap, plus 0.5 to 1.5 s. `attempt` counts
    /// from 0, as there.
    pub fn location_wait(&self, attempt: u64) -> Duration {
        use std::hash::{BuildHasher, Hasher};
        let exponent = attempt.min(1024) as i32;
        let base = (self.backoff_min * 2.0_f64.powi(exponent)).min(self.backoff_max);
        let random = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        let jitter = 0.5 + random as f64 / u64::MAX as f64;
        Duration::try_from_secs_f64((base.max(0.0) + jitter).min(1e9)).unwrap_or(Duration::ZERO)
    }
}

/// A download error that a fresh message can fix: an expired reference, or
/// a media location Telegram reports unavailable or invalid
/// (telegram_backup.py:5039-5041).
pub fn refreshable(error: &Error) -> bool {
    matches!(error, Error::RefreshFile) || error.is_media_location()
}

// The lines about one attempt of a download, at the levels of 9.16.2
// (telegram_backup.py:5132-5187). The last attempt has its own line, and then
// the one of a failed file, as in 9.16.2.

/// The file was not downloaded. A FloodWait has its line already, and the
/// errors that end the run are reported there.
pub fn download_failed(error: &Error) {
    if !matches!(
        error,
        Error::Flood { .. }
            | Error::Stopped
            | Error::Cancelled
            | Error::WrongAccount
            | Error::Unauthorized
            | Error::CodeExpired
            | Error::Store
    ) {
        ta_backup::download_failed(crate::reason(error));
    }
}

/// The download stopped early.
pub fn stopped_early(attempt: u64, tries: u64) {
    if attempt < tries {
        ta_say::say!(
            Warn,
            "telegram_backup",
            "Media download stopped early (attempt {attempt}/{tries}); retrying"
        );
    } else {
        ta_say::say!(
            Warn,
            "telegram_backup",
            "Media download stopped early on all {tries} attempt(s); leaving it for a future backup run"
        );
        download_failed(&Error::Short);
    }
}

/// The download ran out of DOWNLOAD_TIMEOUT_SECONDS.
pub fn timed_out(seconds: i64, attempt: u64, tries: u64) {
    if attempt < tries {
        ta_say::say!(
            Warn,
            "telegram_backup",
            "Media download timed out after {seconds}s (attempt {attempt}/{tries}); retrying"
        );
    } else {
        ta_say::say!(
            Error,
            "telegram_backup",
            "Media download timed out after {seconds}s on attempt {attempt}/{tries}; giving up for this run (absorbed FloodWait sleeps count toward DOWNLOAD_TIMEOUT_SECONDS \u{2014} consider raising it on flood-heavy accounts)"
        );
        download_failed(&Error::File(std::io::ErrorKind::TimedOut.into()));
    }
}

/// The file was fetched with a new reference, or with the old one again.
pub fn refreshed(found: bool, attempt: u64, tries: u64) {
    if found {
        ta_say::say!(
            Info,
            "telegram_backup",
            "Refreshed media reference after a transient error (attempt {attempt}/{tries}); retrying"
        );
    } else {
        ta_say::say!(
            Info,
            "telegram_backup",
            "Could not refresh media reference (attempt {attempt}/{tries}); retrying anyway"
        );
    }
}

/// The last attempt met an error that a new reference did not fix.
pub fn unavailable(error: &Error, tries: u64) {
    ta_say::say!(
        Warn,
        "telegram_backup",
        "Media still unavailable after {tries} attempt(s) ({}); leaving it for a future backup run",
        crate::reason(error)
    );
    download_failed(error);
}

pub(crate) fn inaccessible(error: &Error) -> bool {
    matches!(error,Error::Rpc{name,..} if matches!(name.as_str(),"CHANNEL_PRIVATE"|"CHAT_FORBIDDEN"|"USER_BANNED_IN_CHANNEL"|"CHAT_ADMIN_REQUIRED"))
}

impl Source for Backup<'_> {
    async fn followed_dialog(&self, id: PeerId, hint: Option<PeerRef>) -> Result<Option<Dialog>> {
        let peer = match hint {
            Some(peer) => peer,
            None => match self.peer(id).await? {
                Some(peer) => peer,
                None => return Ok(None),
            },
        };
        let e::messages::PeerDialogs::Dialogs(page) = self.peer_dialogs(&[peer]).await?;
        let origin = e::Peer::from(id);
        let row = page.dialogs.iter().find_map(|d| match d {
            e::Dialog::Dialog(d) if d.peer == origin => Some(d),
            _ => None,
        });
        let mut dialog = Dialog::entity(&origin, &page.users, &page.chats);
        if dialog.is_none() {
            // An accessible supergroup can be absent from both dialog folders.
            let e::messages::ChatFull::Full(full) = self.full_chat(peer).await?;
            if Some(full.full_chat.id()) == id.bare_id() {
                dialog = Dialog::entity(&origin, &full.users, &full.chats);
            }
        }
        if let Some(d) = &mut dialog {
            d.archived = row.is_some_and(|r| r.folder_id == Some(1));
        }
        Ok(dialog)
    }

    async fn page(&self, peer: PeerRef, after: i32) -> Result<HistoryPage> {
        let history = self.history(peer, after, None, 100).await?;
        let received = chrono::Utc::now().naive_utc();
        let (users, chats) = match history.raw() {
            Messages::Messages(p) => (&p.users, &p.chats),
            Messages::Slice(p) => (&p.users, &p.chats),
            Messages::ChannelMessages(p) => (&p.users, &p.chats),
            Messages::NotModified(_) => return Err(Error::Reply("uncached history")),
        };
        Ok(HistoryPage {
            received,
            messages: history.messages().cloned().collect(),
            names: mapping::names(users, chats),
            profiles: mapping::profiles(users),
            next: history.next_after,
        })
    }

    async fn session_names(&self, ids: &[i64]) -> Names {
        crate::session_names(self, ids).await
    }

    async fn description(&self, peer: PeerRef) -> Result<(Option<String>, Option<i32>)> {
        let source = self.with_retry(Retry::ONCE);
        if peer.id.bot_api_dialog_id().is_some_and(|id| id > 0) {
            let e::users::UserFull::Full(r) = source.full_user(peer).await?;
            let e::UserFull::Full(u) = r.full_user;
            if Some(u.id) != peer.id.bare_id() {
                return Err(Error::Reply("wrong description peer"));
            }
            return Ok((u.about.filter(|s| !s.is_empty()), None));
        }
        let e::messages::ChatFull::Full(r) = source.full_chat(peer).await?;
        if Some(r.full_chat.id()) != peer.id.bare_id() {
            return Err(Error::Reply("wrong description peer"));
        }
        let about = r.full_chat.about();
        let participants = match r.full_chat {
            e::ChatFull::ChannelFull(c) => c.participants_count,
            _ => None,
        };
        Ok(((!about.is_empty()).then_some(about), participants))
    }

    async fn topics(&self, cursor: TopicCursor) -> Result<Topics> {
        let page = self.topics(cursor).await?;
        let e::messages::ForumTopics::Topics(t) = page.raw;
        Ok(Page {
            raw: t.topics,
            next: page.next,
        })
    }

    async fn pins(&self, peer: PeerRef) -> Result<Vec<i64>> {
        let messages = match self.pinned(peer, 0).await? {
            Messages::Messages(p) => p.messages,
            Messages::Slice(p) => p.messages,
            Messages::ChannelMessages(p) => p.messages,
            Messages::NotModified(_) => return Err(Error::Reply("uncached pins")),
        };
        messages
            .into_iter()
            .map(|m| {
                let origin = match &m {
                    e::Message::Message(m) => &m.peer_id,
                    e::Message::Service(m) => &m.peer_id,
                    e::Message::Empty(_) => return Err(Error::Reply("missing pin")),
                };
                if PeerId::from(origin) != peer.id || m.id() <= 0 {
                    return Err(Error::Reply("invalid pin"));
                }
                Ok(i64::from(m.id()))
            })
            .collect()
    }

    async fn rich(&self, peer: PeerRef, id: i32) -> Result<Vec<e::Message>> {
        Ok(
            match self.with_retry(Retry::ONCE).rich_message(peer, id).await? {
                Messages::Messages(p) => p.messages,
                Messages::Slice(p) => p.messages,
                Messages::ChannelMessages(p) => p.messages,
                Messages::NotModified(_) => vec![],
            },
        )
    }

    async fn icons(&self, ids: &[i64]) -> Result<Vec<e::Document>> {
        self.custom_emoji(ids).await
    }

    async fn save(
        &self,
        file: &Download,
        path: &Path,
        options: &DownloadOptions<'_>,
        short_wait: i64,
    ) -> Result<FileOutcome> {
        self.with_short_floods(short_wait)
            .download_with(file, path, options)
            .await
    }

    async fn lookup_message(&self, peer: PeerRef, id: i32) -> Result<Option<e::Message>> {
        let lookup = self.lookup(peer, &[id]).await?;
        Ok(match lookup.observations().next() {
            Some((_, Observation::Present(m))) => Some(m.clone()),
            _ => None,
        })
    }

    async fn refresh(&self, peer: PeerRef, id: i32) -> Result<e::Message> {
        self.lookup_message(peer, id)
            .await?
            .ok_or(Error::RefreshFile)
    }
}

/// Match the application's account settings. A route we cannot represent
/// must never silently become a direct CDN connection.
pub(crate) fn cdn_options(config: &AccountScopedConfig<'_>) -> Option<Options> {
    let id = i32::try_from(config.account.api_id?)
        .ok()
        .filter(|&n| n > 0)?;
    let mut opts = Options::new(id);
    opts.device_model
        .clone_from(&config.base.telegram_device_model);
    if let Some(proxy) = &config.base.telegram_proxy {
        opts = opts.with_proxy(proxy).ok()?;
    }
    Some(opts)
}

/// Tests only.
#[cfg(test)]
pub(crate) async fn transfer(
    source: &impl Source,
    peer: PeerRef,
    message: i64,
    original: &Attachment,
    path: &Path,
    config: &MediaConfig,
    cdn: Option<&Options>,
) -> Result<()> {
    transfer_with_stop(
        source, peer, message, original, path, config, cdn, &mut false,
    )
    .await
}

/// Transfer one attachment, and set `stop` when it ends on a FloodWait from
/// the message refresh. Gap fill then ends the range, as a FloodWait on a
/// history page does there (9x-port-ledger row 16). In the sweep it costs
/// only the file, as a FloodWait from the download itself does everywhere and
/// as 9.x records any failed download (telegram_backup.py:5604-5606).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn transfer_with_stop(
    source: &impl Source,
    peer: PeerRef,
    message: i64,
    original: &Attachment,
    path: &Path,
    config: &MediaConfig,
    cdn: Option<&Options>,
    stop: &mut bool,
) -> Result<()> {
    let mut said = false;
    let done = attempts(
        source, peer, message, original, path, config, cdn, stop, &mut said,
    )
    .await;
    done.inspect_err(|e| {
        if !said {
            download_failed(e);
        }
    })
}

/// `said`: the last attempt has its lines.
#[allow(clippy::too_many_arguments)]
async fn attempts(
    source: &impl Source,
    peer: PeerRef,
    message: i64,
    original: &Attachment,
    path: &Path,
    config: &MediaConfig,
    cdn: Option<&Options>,
    stop: &mut bool,
    said: &mut bool,
) -> Result<()> {
    let id = i32::try_from(message).map_err(|_| Error::Invalid("message"))?;
    let size = original.download.expected_bytes.ok_or(Error::Size)?;
    let options = DownloadOptions {
        cdn,
        parallel: config.parallel_download_enabled.then(|| Parallel {
            min_bytes: config.get_parallel_download_min_size_bytes() as u64,
            requests: config.parallel_download_connections as usize,
            part_bytes: config.get_parallel_download_part_size_bytes() as i32,
        }),
    };
    let mut renewed;
    let mut current = original;
    let mut late = false;
    let policy = source.refresh_policy();
    // A refreshed reference must still identify the original attachment.
    for attempt in 1..=policy.max_attempts {
        let more = attempt < policy.max_attempts;
        let save = source.save(
            &current.download,
            path,
            &options,
            config.media_flood_sleep_threshold,
        );
        // None is a download that ran out of DOWNLOAD_TIMEOUT_SECONDS. The
        // backup has that limit and 0 or less turns it off
        // (telegram_backup.py:5006-5007); the live listener has none.
        let result = if config.download_timeout_seconds > 0 {
            tokio::time::timeout(
                Duration::from_secs(config.download_timeout_seconds as u64),
                save,
            )
            .await
            .ok()
        } else {
            Some(save.await)
        };
        match result {
            // 9.x checks each attempt's file inside its one loop
            // (telegram_backup.py:4964-4985). A file shorter on disk than the
            // size this attempt reported is short, and uses the same attempts.
            Some(Ok(FileOutcome::Saved { bytes })) if bytes == size => {
                if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == size) {
                    return Ok(());
                }
                match std::fs::remove_file(path) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                }
                stopped_early(attempt, policy.max_attempts);
                if !more {
                    *said = true;
                    return Err(Error::Short);
                }
            }
            Some(Ok(FileOutcome::Saved { bytes })) if bytes < size => return Err(Error::Short),
            // A timeout can stop an attempt after it published the file. The
            // destination did not exist before the first attempt, so a whole
            // file there now is complete. Any other file is refused.
            Some(Ok(FileOutcome::Exists))
                if late
                    && std::fs::symlink_metadata(path)
                        .is_ok_and(|m| m.is_file() && m.len() == size) =>
            {
                return Ok(());
            }
            Some(Ok(_)) => return Err(Error::Size),
            // A download that timed out or stopped short of the declared
            // size is tried again at once with the same reference: no
            // refresh and no wait (telegram_backup.py:4981-4992 and
            // :5020-5036). Its staging file is already gone, so the next
            // attempt starts clean (:4966-4967).
            None => {
                late = true;
                timed_out(
                    config.download_timeout_seconds,
                    attempt,
                    policy.max_attempts,
                );
                if !more {
                    *said = true;
                    return Err(Error::Disconnected);
                }
            }
            Some(Err(Error::Short)) => {
                stopped_early(attempt, policy.max_attempts);
                if !more {
                    *said = true;
                    return Err(Error::Short);
                }
            }
            Some(Err(error)) if more && refreshable(&error) => {
                // A refresh that misses its deadline, or fails on Telegram's
                // side, keeps the current reference and tries the file again,
                // as 9.x does (telegram_backup.py:4913-4915 and :5004-5018).
                let fresh = 'refresh: {
                    let Ok(fresh) =
                        tokio::time::timeout(policy.timeout, source.refresh(peer, id)).await
                    else {
                        break 'refresh None;
                    };
                    // A refresh that finds no message keeps the current
                    // reference too: 9.x's refresh returns None and the file
                    // is tried again (telegram_backup.py:4916-4917 and
                    // :5004-5018).
                    let fresh = match fresh {
                        Ok(fresh) => fresh,
                        Err(Error::RefreshFile) => break 'refresh None,
                        // A FloodWait ends the transfer and sets `stop` on
                        // every path. The sweep leaves the file pending. The
                        // retry pass and verification (ta-cli media.rs
                        // refresh_passes) stop the account. Gap fill ends
                        // the range.
                        // Swallowing it here would let the location wait
                        // start another download.
                        Err(e @ Error::Flood { .. }) => {
                            *stop = true;
                            return Err(e);
                        }
                        Err(e) if passing(&e) => break 'refresh None,
                        Err(e) => return Err(e),
                    };
                    let m = match fresh {
                        e::Message::Message(m) => m,
                        e::Message::Empty(_) => break 'refresh None,
                        e::Message::Service(_) => return Err(Error::RefreshFile),
                    };
                    if m.id != id || PeerId::from(&m.peer_id) != peer.id {
                        return Err(Error::RefreshFile);
                    }
                    let (_, file) =
                        mapping::attachment(m.media.as_ref(), config).ok_or(Error::RefreshFile)?;
                    if file.id != original.id
                        || file.kind != original.kind
                        || file.download.expected_bytes != Some(size)
                    {
                        return Err(Error::RefreshFile);
                    }
                    Some(file)
                };
                refreshed(fresh.is_some(), attempt, policy.max_attempts);
                if let Some(file) = fresh {
                    renewed = file;
                    current = &renewed;
                }
                // A location error is Telegram's own state, so 9.x waits
                // before the next attempt. An expired reference is retried
                // at once (telegram_backup.py:5064-5065).
                if error.is_media_location() {
                    tokio::time::sleep(policy.location_wait(attempt - 1)).await;
                }
            }
            Some(Err(e)) => {
                if refreshable(&e) {
                    *said = true;
                    unavailable(&e, policy.max_attempts);
                }
                return Err(e);
            }
        }
    }
    Err(Error::RefreshFile)
}

/// The refresh failures that 9.x swallows: RPC, connection and I/O errors
/// (telegram_backup.py:4913). Any other failure ends the transfer. A
/// protocol failure is not in that list: Telethon raises it as
/// TypeNotFoundError, InvalidBufferError or SecurityError.
pub fn passing(error: &Error) -> bool {
    matches!(
        error,
        Error::Rpc { .. } | Error::Flood { .. } | Error::Disconnected | Error::File(_)
    )
}
