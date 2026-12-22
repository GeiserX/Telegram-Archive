// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{Error, Listener, Result, Stats};
use chrono::{Local, Utc};
use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    time::Duration,
};
use ta_backup::Client;
use ta_db::Database;
use ta_telegram::{Account, ChannelState, UpdateAndPeers, tl::Serializable};
use tokio::{
    sync::watch,
    time::{sleep, timeout},
};

/// A source must retain the entire current envelope until ack succeeds,
/// including after cancellation. An empty envelope can advance update state.
pub trait Source {
    /// Opt into live reaction windows. A checkpoint then means that a full
    /// snapshot is durable in the archive, possibly awaiting reconciliation.
    /// Replay sources retain their synchronous history-at-ack contract.
    const TIMED_REACTIONS: bool = false;

    fn batch(&mut self) -> impl Future<Output = ta_telegram::Result<&UpdateAndPeers>> + Send;
    /// The identity of the envelope that `batch` returned. Every repeat of it
    /// keeps the identity until ack; no other envelope in the process shares it.
    fn pending_id(&self) -> u64;
    fn ack(&mut self) -> impl Future<Output = ta_telegram::Result<()>> + Send;
}

impl Source for ta_telegram::Listener<'_> {
    const TIMED_REACTIONS: bool = true;

    async fn batch(&mut self) -> ta_telegram::Result<&UpdateAndPeers> {
        self.batch().await
    }
    fn pending_id(&self) -> u64 {
        self.pending_id()
    }
    async fn ack(&mut self) -> ta_telegram::Result<()> {
        self.ack().await
    }
}

impl<'a> Listener<'a> {
    /// Verify the shared account before taking its sole receiver. Grammers
    /// resumes stored checkpoints and recovers gaps via differences.
    pub async fn run(
        &mut self,
        account: &'a Account,
        channels: &[ChannelState],
        client: &mut impl Client,
        shutdown: impl Future<Output = ()>,
    ) -> Result<()> {
        self.run_when_ready(account, channels, client, shutdown, || Ok(()))
            .await
    }

    /// Signal readiness only once the transport owns a usable receiver.
    /// Shutdown may interrupt setup, but never an active archive write.
    pub async fn run_when_ready(
        &mut self,
        account: &'a Account,
        channels: &[ChannelState],
        client: &mut impl Client,
        shutdown: impl Future<Output = ()>,
        ready: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        if account.me().id() != self.owner {
            return Err(Error::Invalid);
        }
        tokio::pin!(shutdown);
        let mut source = tokio::select! {
            biased;
            _ = &mut shutdown => return Ok(()),
            source = account.listen(channels) => source?,
        };
        ready()?;
        source.log_titles(self.config.base.log_chat_titles);
        self.telegram = Some(account.backup().with_retry(ta_telegram::Retry::ONCE));
        let db = self.db.clone();
        let root = self.config.base.media_path.clone();
        let enabled = self.config.base.listener.enable_listener;
        let lookup = self.lookup.take();
        // Beside the updates, so a slow request here delays no message.
        let names = async {
            match lookup {
                Some(lookup) => lookup.run(&account.backup()).await,
                None => std::future::pending().await,
            }
        };
        let result = tokio::select! {
            result = self.drive(&mut source, client, shutdown) => result,
            () = ta_assets::emoji::listen(&db, &root, account.backup()), if enabled => unreachable!(),
            () = names => unreachable!(),
        };
        self.telegram = None;
        result
    }

    /// Finish a started batch even if shutdown is requested during a write.
    /// On failure leave the source with its pending batch for a later retry.
    pub async fn drive<S: Source>(
        &mut self,
        source: &mut S,
        client: &mut impl Client,
        shutdown: impl Future<Output = ()>,
    ) -> Result<()> {
        let mut status = Status::new(self.db.clone(), self.account_id());
        status
            .write(
                "listener_active_since",
                Local::now().naive_local().format("%FT%T%.6f").to_string(),
            )
            .await;
        status.flush(&self.stats, true).await;
        status.away = None;
        if let Some(reason) = status.failed.take() {
            ta_say::say!(
                Warn,
                "listener",
                "Could not write listener status to DB: {reason}"
            );
        }
        let (tx, mut rx) = watch::channel(self.stats.clone());
        let process = async {
            let mut window = if S::TIMED_REACTIONS {
                self.restore_reactions().await?
            } else {
                Default::default()
            };
            // Finish any previously checkpointed work before taking new input,
            // even if the operator has since disabled new observations.
            self.drain_reactions(client, &mut window).await?;
            let cfg = &self.config.base.listener;
            let timed = S::TIMED_REACTIONS && cfg.listen_reactions;
            let period =
                Duration::try_from_secs_f64(cfg.reaction_debounce_seconds).unwrap_or(Duration::MAX);
            let tick = sleep(period);
            let scope = self.scope.clone();
            tokio::pin!(shutdown, tick);
            let result: Result<()> = async {
                loop {
                    // Keep the same receive future across ticks. Restarting a
                    // transport difference request could starve the receiver.
                    {
                        let receive = source.batch();
                        tokio::pin!(receive);
                        loop {
                            tokio::select! {
                                biased;
                                _ = &mut shutdown => return Ok(()),
                                _ = &mut tick, if timed => {
                                    // Failed entries remain durable for the next tick.
                                    let _ = self.drain_reactions(client, &mut window).await;
                                    tick.set(sleep(period));
                                }
                                () = scope.notified() => {
                                    // A sweep changed the archived chats. Apply
                                    // them between envelopes, keeping the windows.
                                    reload(self, &scope).await?;
                                }
                                batch = &mut receive => break batch.map(|_| ())?,
                            }
                        }
                    }
                    // A reload requested while the envelope arrived applies
                    // to it: the request leaves a permit.
                    tokio::select! {
                        biased;
                        () = scope.notified() => reload(self, &scope).await?,
                        () = std::future::ready(()) => {}
                    }
                    // The source repeats the envelope until its checkpoint.
                    let id = source.pending_id();
                    let batch = source.batch().await?;
                    if !batch.0.is_empty() {
                        self.stats.last_update = Some(Utc::now());
                        tx.send_replace(self.stats.clone());
                    }
                    // A retry keeps the first receipt time and replacements. Any
                    // other envelope, also one with the same updates, starts fresh.
                    // Deletion decisions are stored with the deletion itself.
                    if self.receipt.is_none_or(|(held, _)| held != id) {
                        self.receipt = Some((id, Utc::now().naive_utc()));
                        self.replacing.clear();
                    }
                    let at = self
                        .receipt
                        .map_or_else(|| Utc::now().naive_utc(), |(_, at)| at);
                    self.apply_envelope(client, batch, at, timed.then_some(&mut window), None)
                        .await?;
                    tx.send_replace(self.stats.clone());
                    source.ack().await?;
                    self.receipt = None;
                    self.replacing.clear();
                }
            }
            .await;
            // Shutdown, failed checkpoint, transport stop or dispatch error.
            // Keep that first error. The drain counts its own failures.
            let drained = self.drain_reactions(client, &mut window).await;
            result.and(drained)
        };
        // This future runs concurrently even while the transport is waiting
        // for differences or a file. Dropping it cannot orphan a timer task.
        let result = tokio::select! {
            r=process=>r,
            ()=status.beats(&mut rx)=>unreachable!(),
        };
        let _ = timeout(WRITE_TIMEOUT, status.flush(&self.stats, false)).await;
        status.write("listener_active_since", String::new()).await;
        status.log_failed();
        self.close_delivery().await;
        if self.stats.errors > 0 {
            ta_say::say!(Warn, "listener", "   ⚠️ Errors: {}", self.stats.errors);
        }
        self.log_blocked_chats();
        result
    }
}

pub(crate) fn key(name: &str, account: i32) -> String {
    if account == 1 {
        name.to_owned()
    } else {
        format!("{name}_account_{account}")
    }
}

const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
struct Status {
    db: Database,
    account: i32,
    written: HashMap<&'static str, String>,
    /// Why the first failed write failed.
    failed: Option<String>,
    /// Why the first write failed that found the database locked or away.
    away: Option<String>,
}

trait Scope {
    async fn reload_scope(&mut self) -> Result<()>;
}

impl Scope for Listener<'_> {
    async fn reload_scope(&mut self) -> Result<()> {
        Listener::reload_scope(self).await
    }
}

/// Apply a requested scope reload, and then every request made while it
/// ran, so the next envelope sees the newest scope. A reload that fails is
/// requested again, so a retry of the driver on the same listener still
/// applies it.
async fn reload(listener: &mut impl Scope, scope: &tokio::sync::Notify) -> Result<()> {
    loop {
        if let Err(error) = listener.reload_scope().await {
            scope.notify_one();
            return Err(error);
        }
        tokio::select! {
            biased;
            () = scope.notified() => {}
            () = std::future::ready(()) => return Ok(()),
        }
    }
}

impl Status {
    fn new(db: Database, account: i32) -> Self {
        Self {
            db,
            account,
            written: HashMap::new(),
            failed: None,
            away: None,
        }
    }
    async fn write(&mut self, name: &'static str, value: String) {
        if name != "listener_heartbeat" && self.written.get(name) == Some(&value) {
            return;
        }
        let k = key(name, self.account);
        let save = async {
            const UPSERT: &str = "INSERT INTO metadata(key,value) VALUES($1,$2) ON CONFLICT(key) DO UPDATE SET value=excluded.value";
            match &self.db {
                Database::Sqlite(p) => {
                    sqlx::query(UPSERT).bind(&k).bind(&value).execute(p).await?;
                }
                Database::Postgres(p) => {
                    sqlx::query(UPSERT).bind(&k).bind(&value).execute(p).await?;
                }
            }
            Ok::<_, sqlx::Error>(())
        };
        let (reason, away) = match timeout(WRITE_TIMEOUT, save).await {
            Ok(Ok(())) => {
                self.written.insert(name, value);
                return;
            }
            Ok(Err(e)) => (
                ta_db::describe_sqlx_error(&e),
                ta_db::is_unavailable_sqlx_error(&e),
            ),
            Err(_) => (
                format!("no answer within {}s", WRITE_TIMEOUT.as_secs()),
                true,
            ),
        };
        if away {
            self.away.get_or_insert_with(|| reason.clone());
        }
        self.failed.get_or_insert(reason);
    }
    async fn flush(&mut self, stats: &Stats, beat: bool) {
        if let Some(t) = stats.last_update {
            self.write("listener_last_update", t.to_rfc3339()).await
        }
        self.write(
            "listener_deletions_blocked",
            stats.operations_discarded.to_string(),
        )
        .await;
        if let Some(t) = stats.last_rate_limit {
            self.write("listener_last_rate_limit", t.to_rfc3339()).await
        }
        if beat {
            self.write("listener_heartbeat", Utc::now().to_rfc3339())
                .await
        }
    }
    async fn beats(&mut self, rx: &mut watch::Receiver<Stats>) {
        loop {
            sleep(Duration::from_secs(30)).await;
            let stats = rx.borrow_and_update().clone();
            self.flush(&stats, true).await;
            self.log_failed();
        }
    }
    /// One line for the writes that failed since the last one. 9.x logs here
    /// only a database that is locked or away.
    fn log_failed(&mut self) {
        if let Some(reason) = self.away.take() {
            ta_say::say!(
                Error,
                "db.adapter",
                "Database error on set_metadata. Giving up. {reason}"
            );
        }
    }
}

use crate::wire::{Message, Peers, marked};
use ta_telegram::{
    Observation, PeerId, PeerRef,
    tl::{
        enums::{self, messages::Messages},
        types,
    },
};

impl Listener<'_> {
    pub(super) async fn complete(&mut self, msg: Message<'_>) -> Option<types::Message> {
        let tg = self.telegram?;
        let peer = PeerId::from_bot_api_dialog_id(msg.chat())?;
        let id = msg.id().try_into().ok()?;
        let fetch = async || match tg.peer(peer).await? {
            Some(peer) => tg.rich_message(peer, id).await,
            None => Err(ta_telegram::Error::Invalid("unknown peer")),
        };
        let messages = match self.unless_paused(fetch).await? {
            Messages::Messages(v) => v.messages,
            Messages::Slice(v) => v.messages,
            Messages::ChannelMessages(v) => v.messages,
            _ => return None,
        };
        messages.into_iter().find_map(|m| {
            let enums::Message::Message(m) = m else {
                return None;
            };
            whole(&m, msg).then_some(m)
        })
    }

    /// The rest of a rich message, or `None` without a request while Telegram
    /// makes this listener wait (telegram_backup.py:812-829).
    async fn unless_paused<T>(
        &mut self,
        fetch: impl AsyncFnOnce() -> ta_telegram::Result<T>,
    ) -> Option<T> {
        let paused = |end| tokio::time::Instant::now() < end;
        if self.partial_until.is_some_and(paused) {
            return None;
        }
        let result = fetch().await;
        result.inspect_err(|e| self.log_partial(e)).ok()
    }

    fn log_partial(&mut self, error: &ta_telegram::Error) {
        let ta_telegram::Error::Flood { seconds, .. } = *error else {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Could not fetch the rest of a partial rich message: {}",
                error.describe()
            );
            return;
        };
        let wait = Duration::from_secs(seconds.into());
        // No request runs during a wait, so this end is later than the last one.
        self.partial_until = tokio::time::Instant::now().checked_add(wait);
        ta_say::say!(
            Warn,
            "telegram_backup",
            "Partial rich messages stay partial for {seconds}s after a FloodWait"
        );
    }

    /// Recheck a bounded set of IDs after a gap. Only a verified, aligned
    /// tombstone from the transport is deletion evidence. Missing peers,
    /// incomplete results and unrelated messages cannot remove archive rows.
    /// Recovery is no envelope: it keeps no replacements of its own and
    /// leaves those of the envelope that a source holds.
    pub async fn recover(
        &mut self,
        account: &Account,
        client: &mut impl Client,
        peer: PeerRef,
        ids: &[i32],
    ) -> Result<()> {
        self.recheck(account, client, peer, ids).await
    }

    async fn recheck(
        &mut self,
        account: &Account,
        client: &mut impl Client,
        peer: PeerRef,
        ids: &[i32],
    ) -> Result<()> {
        if account.me().id() != self.owner {
            return Err(Error::Invalid);
        }
        let chat = peer.id.bot_api_dialog_id().ok_or(Error::Invalid)?;
        if !self.allows(chat, None) {
            return Ok(());
        }
        let lookup = account.backup().lookup(peer, ids).await?;
        let peers = match lookup.raw() {
            Messages::Messages(r) => Peers::new(&r.users, &r.chats),
            Messages::Slice(r) => Peers::new(&r.users, &r.chats),
            Messages::ChannelMessages(r) => Peers::new(&r.users, &r.chats),
            Messages::NotModified(_) => return Ok(()),
        };
        let mut pending = indexmap::IndexMap::new();
        let mut own = HashSet::new();
        for (id, observation) in lookup.observations() {
            match observation {
                Observation::Present(enums::Message::Message(m)) => {
                    let at = Utc::now().naive_utc();
                    self.message(
                        client,
                        Message::Regular(m),
                        true,
                        &peers,
                        crate::Envelope {
                            pending: &mut pending,
                            own: Some(&mut own),
                            batch: None,
                        },
                        at,
                    )
                    .await?
                }
                Observation::Deleted => {
                    for key in self.delete(Some(chat), &[id]).await? {
                        pending.shift_remove(&key);
                    }
                }
                _ => {}
            }
        }
        self.flush(client, pending.iter()).await
    }
}

/// The complete tree of the same message at the same edit, whose text starts
/// with the text that arrived, as 9.x requires (telegram_backup.py:816-826).
/// A later edit's text must not take this event's edit date.
fn whole(m: &types::Message, event: Message<'_>) -> bool {
    let Message::Regular(arrived) = event else {
        return false;
    };
    i64::from(m.id) == event.id()
        && marked(&m.peer_id) == event.chat()
        && Message::Regular(m).edit_date() == event.edit_date()
        && matches!(&m.rich_message, Some(enums::RichMessage::Message(r)) if !r.part)
        && plain(m).starts_with(&plain(arrived))
}

/// The wire text, or the rendered tree when that is empty, as 9.x's
/// `message_plain_text` reads a message (message_utils.py:2022-2044).
fn plain(m: &types::Message) -> String {
    if !m.message.is_empty() {
        return m.message.clone();
    }
    m.rich_message.as_ref().map_or_else(String::new, |tree| {
        ta_messages::render_rich_message(&ta_capture::rich_message(tree)).0
    })
}

/// Identify a standalone envelope by its updates. A driven one has its
/// source's identity, because two sources can deliver the same updates.
pub(crate) fn digest(batch: &UpdateAndPeers) -> u64 {
    let mut hash = DefaultHasher::new();
    for (update, _) in &batch.0 {
        update.to_bytes().hash(&mut hash);
    }
    hash.finish()
}

#[cfg(test)]
mod tests {
    // A request made during a reload applies before the reload returns.
    #[tokio::test]
    async fn a_reload_requested_during_a_reload_applies_before_the_envelope() {
        struct Sweep<'a> {
            scope: &'a tokio::sync::Notify,
            reloads: usize,
        }
        impl super::Scope for Sweep<'_> {
            async fn reload_scope(&mut self) -> crate::Result<()> {
                self.reloads += 1;
                if self.reloads == 1 {
                    // A sweep archives another chat while this one runs.
                    self.scope.notify_one();
                }
                Ok(())
            }
        }
        let scope = tokio::sync::Notify::new();
        let mut sweep = Sweep {
            scope: &scope,
            reloads: 0,
        };
        super::reload(&mut sweep, &scope).await.unwrap();
        assert_eq!(sweep.reloads, 2);
    }

    use super::*;
    use ta_telegram::tl::{Deserializable, Serializable};

    /// db/adapter.py:1120, for the writes after the start.
    #[tokio::test]
    async fn each_beat_without_a_database_is_one_line() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        pool.close().await;
        let mut status = Status::new(db.clone(), 1);
        let (_stats, mut rx) = watch::channel(Stats::default());
        let log = ta_say::capture();
        tokio::time::pause();
        let _ = timeout(Duration::from_secs(65), status.beats(&mut rx)).await;
        let line = "ERROR - telegram_archive.db.adapter - Database error on set_metadata. Giving up. PoolClosed";
        assert_eq!(log.take(), [line, line]);
    }

    /// listener.py:2482-2493 handles each write of a beat by itself.
    #[tokio::test]
    async fn an_outage_after_a_refused_write_of_the_same_beat_is_logged() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let refuse = "CREATE TRIGGER refuse BEFORE INSERT ON metadata BEGIN SELECT RAISE(ABORT,'secret'); END";
        sqlx::raw_sql(refuse).execute(pool).await.unwrap();
        let mut status = Status::new(db.clone(), 1);
        let log = ta_say::capture();
        status.write("listener_deletions_blocked", "1".into()).await;
        status.log_failed();
        assert_eq!(log.take(), Vec::<String>::new());
        status.write("listener_deletions_blocked", "1".into()).await;
        pool.close().await;
        status.write("listener_heartbeat", "now".into()).await;
        status.log_failed();
        let line = "ERROR - telegram_archive.db.adapter - Database error on set_metadata. Giving up. PoolClosed";
        assert_eq!(log.take(), [line]);
        status.log_failed();
        assert_eq!(log.take(), Vec::<String>::new());
    }

    fn message(edit: i32, part: bool) -> types::Message {
        text_message(edit, part, "", "")
    }

    // `wire` is the message's wire text, `words` a paragraph in its tree.
    fn text_message(edit: i32, part: bool, wire: &str, words: &str) -> types::Message {
        let mut raw = vec![0; 8];
        raw.extend(2_i32.to_bytes());
        raw.extend(enums::Peer::from(PeerId::user(7).unwrap()).to_bytes());
        raw.extend(10_i32.to_bytes());
        raw.extend(wire.to_string().to_bytes());
        let mut m = types::Message::from_bytes(&raw).unwrap();
        m.edit_date = Some(edit);
        m.rich_message = Some(
            types::RichMessage {
                rtl: false,
                part,
                photos: vec![],
                documents: vec![],
                blocks: if words.is_empty() {
                    vec![]
                } else {
                    vec![
                        types::PageBlockParagraph {
                            text: types::TextPlain { text: words.into() }.into(),
                        }
                        .into(),
                    ]
                },
            }
            .into(),
        );
        m
    }

    #[test]
    fn partial_edit_expands_only_from_the_same_edit() {
        let queued = message(50, true);
        let event = Message::Regular(&queued);
        assert!(whole(&message(50, false), event));
        assert!(!whole(&message(51, false), event));
        assert!(!whole(&message(50, true), event));
    }

    // 9.x takes the fetched copy only when its plain text starts with the text
    // that arrived (telegram_backup.py:816-826, `complete_rich_message` at
    // :775, called by listener.py:1628 and :1926). The plain text is the wire
    // text, or the rendered tree when that is empty (message_utils.py:2022).
    #[test]
    fn a_completed_rich_message_must_start_with_the_text_that_arrived() {
        let queued = text_message(50, true, "", "The north");
        let event = Message::Regular(&queued);
        assert!(whole(&text_message(50, false, "", "The north lot."), event));
        assert!(!whole(
            &text_message(50, false, "", "The south lot."),
            event
        ));
    }

    #[test]
    fn a_completed_message_with_wire_text_must_start_with_that_text() {
        let queued = text_message(50, true, "The north", "");
        let event = Message::Regular(&queued);
        assert!(whole(&text_message(50, false, "The north lot.", ""), event));
        assert!(!whole(&text_message(50, false, "A north lot.", ""), event));
    }

    /// telegram_backup.py:812-829. No request runs during a wait.
    #[tokio::test]
    async fn a_partial_rich_message_asks_telegram_nothing_during_a_wait() {
        let db = ta_db::Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let cfg = ta_config::Config::from_map(std::iter::empty::<(&str, &str)>()).unwrap();
        let scope = cfg.for_account(1).unwrap();
        let mut listener = super::Listener::open(db, scope, 100).await.unwrap();
        tokio::time::pause();
        let log = ta_say::capture();
        let asked = std::cell::Cell::new(0);
        let mut ask = async |answer: ta_telegram::Result<()>| {
            let fetch = async || {
                asked.set(asked.get() + 1);
                answer
            };
            listener.unless_paused(fetch).await
        };
        let flood = |seconds| {
            Err(ta_telegram::Error::Flood {
                seconds,
                premium: false,
            })
        };
        let line = |seconds| {
            format!(
                "WARNING - telegram_archive.telegram_backup - Partial rich messages stay partial for {seconds}s after a FloodWait"
            )
        };
        assert_eq!(ask(flood(60)).await, None);
        assert_eq!(ask(Ok(())).await, None);
        tokio::time::advance(Duration::from_secs(59)).await;
        assert_eq!(ask(flood(600)).await, None);
        assert_eq!((asked.get(), log.take()), (1, vec![line(60)]));
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(ask(flood(90)).await, None);
        tokio::time::advance(Duration::from_secs(61)).await;
        assert_eq!(ask(Ok(())).await, None);
        assert_eq!((asked.get(), log.take()), (2, vec![line(90)]));
        tokio::time::advance(Duration::from_secs(29)).await;
        assert_eq!(ask(Ok(())).await, Some(()));
        let unknown = ta_telegram::Error::Invalid("unknown peer");
        assert_eq!(ask(Err(unknown)).await, None);
        assert_eq!(asked.get(), 4);
        let lines = log.take();
        let start = "WARNING - telegram_archive.telegram_backup - Could not fetch the rest of a partial rich message: ";
        assert!(lines.len() == 1 && lines[0].starts_with(start), "{lines:?}");
    }
}
