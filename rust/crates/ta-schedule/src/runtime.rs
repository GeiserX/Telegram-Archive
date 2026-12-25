//! The embedding service supplies scoped jobs, connection state and a shutdown
//! future. Timers and jobs run on the same Tokio task, with no detached timers.
use crate::cron::Cron;
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use std::{
    future::{Future, pending, poll_fn},
    num::NonZeroUsize,
    pin::Pin,
    sync::OnceLock,
    task::Poll,
    time::Duration,
};
use thiserror::Error;
use tokio::{
    sync::Mutex,
    time::{Instant, sleep},
};

pub const MISFIRE_GRACE: TimeDelta = TimeDelta::hours(1);
/// The reference watchdog pause before a listener restart.
pub const RESTART_PAUSE: Duration = Duration::from_secs(5);
/// Upper bound of the extra wait after repeated listener failures. A restart
/// opens a new connection and rescans dialogs, unlike the reference, so
/// consecutive failures back off instead of retrying every few seconds.
pub const RESTART_BACKOFF_MAX: Duration = Duration::from_secs(15 * 60);
pub const DEFAULT_HEARTBEAT_FILE: &str = "/tmp/telegram-archive.heartbeat";

/// File-backed implementation for [BackupJobs::heartbeat]. Supply the
/// configured path, falling back to [DEFAULT_HEARTBEAT_FILE] when unset.
pub fn write_heartbeat(path: impl AsRef<std::path::Path>, epoch_seconds: i64) -> JobResult {
    std::fs::write(path, epoch_seconds.to_string()).map_err(|_| JobError)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tick {
    Waiting,
    Run(DateTime<Utc>),
    Misfire(DateTime<Utc>),
    Busy(DateTime<Utc>),
}

/// One coalescing cursor for the entire set of accounts.
pub struct Timer<'a> {
    cron: &'a Cron,
    next: Option<DateTime<Utc>>,
}

impl<'a> Timer<'a> {
    pub fn new(cron: &'a Cron, now: DateTime<Utc>) -> Self {
        Self {
            cron,
            next: cron.next_at_or_after(now),
        }
    }
    pub fn next_fire(&self) -> Option<DateTime<Utc>> {
        self.next
    }

    /// Consume every elapsed tick, even on overlap or misfire. Only the most
    /// recent one can launch a sweep. Exactly 3600 seconds late still runs.
    pub fn poll(&mut self, now: DateTime<Utc>, busy: bool) -> Tick {
        let mut latest = None;
        while let Some(fire) = self.next.filter(|&t| t <= now) {
            latest = Some(fire);
            self.next = self.cron.after(fire);
        }
        match latest {
            None => Tick::Waiting,
            Some(t) if busy => Tick::Busy(t),
            Some(t) if now - t > MISFIRE_GRACE => Tick::Misfire(t),
            Some(t) => Tick::Run(t),
        }
    }

    async fn wait(&self, now: DateTime<Utc>) {
        if let Some(t) = self.next {
            // Re-read wall time periodically to notice clock corrections.
            let delay = (t - now)
                .to_std()
                .unwrap_or_default()
                .min(Duration::from_secs(60));
            sleep(delay).await;
        } else {
            pending::<()>().await;
        }
    }
}

/// index selects configuration and the shared client. id is the persisted
/// archive row returned by resolving that client's logged-in identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Account {
    pub index: usize,
    pub id: i64,
}

#[derive(Default, Clone, Copy, Debug)]
pub struct Connection {
    /// Stable while healing a client in place. Change on replacement.
    pub generation: Option<u64>,
    pub connected: bool,
    pub identified: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Listener {
    Absent,
    Running,
    Dead,
}

#[derive(Default, Clone, Copy, Debug)]
pub struct DrainStats {
    pub done: u64,
    pub submitted: u64,
    pub stalled: u64,
    pub unreachable: u64,
    pub refused: u64,
    pub failed: u64,
    pub file_refusals: u64,
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DrainOutcome {
    #[default]
    Idle,
    Trouble,
    Progress,
}

impl DrainStats {
    pub fn outcome(self) -> DrainOutcome {
        if self.done > 0 || self.submitted > 0 {
            DrainOutcome::Progress
        } else if self.stalled > 0
            || self.unreachable > 0
            || self.refused > 0
            || (self.failed > 0 && self.file_refusals > 0)
        {
            DrainOutcome::Trouble
        } else {
            DrainOutcome::Idle
        }
    }
}

pub fn drain_interval(enabled: bool, has_url: bool, minutes: i64) -> Option<Duration> {
    (enabled && has_url && minutes > 0)
        .then(|| Duration::from_secs((minutes as u64).saturating_mul(60)))
}

pub fn drain_wait(base: Duration, current: Duration, outcome: DrainOutcome) -> Duration {
    match outcome {
        DrainOutcome::Progress => base,
        DrainOutcome::Trouble => current
            .saturating_mul(2)
            .min(base.max(Duration::from_secs(86400))),
        DrainOutcome::Idle => current,
    }
}

#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
#[error("scheduler operation failed")]
pub struct JobError;
pub type JobResult<T = ()> = Result<T, JobError>;

/// Safe diagnostic surface. Never forward raw adapter errors or account labels.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Event {
    Tick(Tick),
    ConnectFailed(usize),
    ResolutionFailed(usize),
    SweepFailed(usize),
    GapErrors(usize),
    ListenerFailed(usize),
    OpenDrainFailed,
    DrainFailed(usize),
    HeartbeatFailed,
    CloseListenerFailed(usize),
    CloseDrainFailed,
    DisconnectFailed(usize),
}

/// The steps of a normal run, for the log. Failures are an [Event].
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Step {
    Connecting(usize),
    Connected(usize),
    /// Every account had its connection attempt and the timer starts.
    Started,
    DrainEvery(Duration),
    /// The last drain ended on the server's side; the next one waits this long.
    DrainDelayed(Duration),
    InitialBackup,
    InitialBackupDone(usize),
    GapFill {
        index: usize,
        initial: bool,
    },
    /// A scheduled backup went over every account.
    BackupDone {
        failed: usize,
        gap_errors: bool,
    },
    /// The listener of this account ended or did not start, and is tried again.
    ListenerRetry(usize),
    ListenerStarting(usize),
    ListenerStarted(usize),
    ListenerStopping(usize),
    ListenerStopped(usize),
    Shutdown,
}

/// The adapter owns one shared client and at most one listener per index.
/// Connection healing must serialize on that client. Resolution uses the
/// authenticated identity, never an index as a fallback archive id.
///
/// Methods may be interrupted by shutdown at any await. Keep partial resources
/// reachable by the idempotent close methods, including attached handlers before
/// a listener starts. Cleanup cancels and joins background work before returning.
#[async_trait]
pub trait BackupJobs: Sync {
    fn event(&self, event: Event);
    fn step(&self, _step: Step) {}
    /// Rewrite the configured heartbeat file with epoch seconds.
    async fn heartbeat(&self, epoch_seconds: i64) -> JobResult;
    fn connection(&self, index: usize) -> Connection;
    async fn connect(&self, index: usize) -> JobResult;
    async fn ensure_connected(&self, index: usize) -> JobResult;
    async fn resolve_row(&self, index: usize) -> JobResult<i64>;
    async fn backup(&self, account: Account) -> JobResult;
    /// Return the number of gap-fill errors.
    async fn fill_gaps(&self, account: Account) -> JobResult<u64>;
    fn listener(&self, index: usize) -> Listener;
    /// The earliest instant a listener restart may contact Telegram again,
    /// such as the end of a flood wait. The watchdog skips the index until then.
    fn listener_retry_at(&self, _index: usize) -> Option<Instant> {
        None
    }
    /// Attach may replace a client that can no longer host a listener. The
    /// runtime compares generations after attach, so that costs no reattach.
    async fn attach(&self, account: Account) -> JobResult;
    /// Catch up and launch the background listener on the attached client.
    async fn start_listener(&self, account: Account) -> JobResult;
    async fn reload_tracked_chats(&self, account: Account) -> JobResult;
    async fn close_listener(&self, index: usize) -> JobResult;
    /// Open one adapter and notifier on the first tick. Clean up partial
    /// initialization on error so the next tick can retry.
    async fn open_drain(&self) -> JobResult;
    /// Use the timer's adapter and notifier. Skip busy or idle queues.
    async fn drain_if_waiting(&self, account: Account) -> JobResult<DrainStats>;
    async fn close_drain(&self) -> JobResult;
    async fn disconnect(&self, index: usize) -> JobResult;
}

pub struct Settings {
    pub cron: Cron,
    pub accounts: NonZeroUsize,
    pub listener: bool,
    pub fill_gaps: bool,
    pub drain: Option<Duration>,
}

struct Entry {
    index: usize,
    row: OnceLock<i64>,
    // Per account, so resolving one never waits on another account's client.
    resolving: Mutex<()>,
    restart: std::sync::Mutex<Restart>,
}

/// Consecutive listener failures of one account.
#[derive(Default)]
struct Restart {
    failures: u32,
    not_before: Option<Instant>,
    started: Option<Instant>,
}

impl Restart {
    fn failed(&mut self, now: Instant) {
        // A listener that ran for a whole backoff period starts a new series.
        if self
            .started
            .take()
            .is_some_and(|t| now.duration_since(t) >= RESTART_BACKOFF_MAX)
        {
            self.failures = 0;
        }
        self.failures = self.failures.saturating_add(1);
        // The first retry keeps the reference cadence. Later ones double.
        let delay = match self.failures {
            0 | 1 => Duration::ZERO,
            n => RESTART_PAUSE
                .saturating_mul(1 << (n - 1).min(16))
                .min(RESTART_BACKOFF_MAX),
        };
        self.not_before = Some(now + delay);
    }

    fn due(&self, now: Instant) -> bool {
        self.not_before.is_none_or(|t| now >= t)
    }
}

/// Poll every future on this task until all finish, without detaching any.
async fn join_all<F: Future<Output = ()>>(futures: impl IntoIterator<Item = F>) {
    let mut futures: Vec<Option<Pin<Box<F>>>> =
        futures.into_iter().map(|f| Some(Box::pin(f))).collect();
    poll_fn(|cx| {
        let mut pending = false;
        for slot in &mut futures {
            if let Some(f) = slot {
                if f.as_mut().poll(cx).is_ready() {
                    *slot = None;
                } else {
                    pending = true;
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await
}
impl Entry {
    fn account(&self) -> Option<Account> {
        self.row.get().map(|&id| Account {
            index: self.index,
            id,
        })
    }
}

struct Runtime<'a, J> {
    jobs: &'a J,
    entries: Vec<Entry>,
    settings: &'a Settings,
    sweeping: Mutex<()>,
}

impl<J: BackupJobs> Runtime<'_, J> {
    async fn resolve_one(&self, entry: &Entry) {
        let _guard = entry.resolving.lock().await;
        if entry.row.get().is_none() && self.jobs.connection(entry.index).identified {
            match self.jobs.resolve_row(entry.index).await {
                Ok(id) => {
                    entry.row.get_or_init(|| id);
                }
                Err(_) => self.jobs.event(Event::ResolutionFailed(entry.index)),
            }
        }
    }

    async fn resolve(&self) {
        for entry in &self.entries {
            self.resolve_one(entry).await;
        }
    }

    async fn resolved(&self, entry: &Entry) -> JobResult<Account> {
        if entry.row.get().is_none() {
            self.resolve_one(entry).await;
        }
        entry.account().ok_or(JobError)
    }

    /// Whether the gap-fill, if any, ended without errors.
    async fn sweep_account(&self, entry: &Entry, initial: bool) -> JobResult<bool> {
        let i = entry.index;
        let connection = self.jobs.connection(i);
        if !initial || connection.generation.is_none() || !connection.connected {
            self.jobs.ensure_connected(i).await?;
        }
        let account = self.resolved(entry).await?;
        self.jobs.backup(account).await?;
        if initial {
            self.jobs.step(Step::InitialBackupDone(i));
        }
        let mut filled = true;
        if self.settings.fill_gaps {
            self.jobs.step(Step::GapFill { index: i, initial });
            filled = matches!(self.jobs.fill_gaps(account).await, Ok(0));
            if !filled {
                self.jobs.event(Event::GapErrors(i));
            }
        }
        if self.settings.listener && self.jobs.listener(i) != Listener::Absent {
            self.jobs.reload_tracked_chats(account).await?;
        }
        Ok(filled)
    }

    async fn sweep(&self, initial: bool) {
        let _guard = self.sweeping.lock().await;
        if initial {
            self.jobs.step(Step::InitialBackup);
        }
        let mut failed = 0;
        let mut gap_errors = false;
        for entry in &self.entries {
            match self.sweep_account(entry, initial).await {
                Ok(filled) => gap_errors |= !filled,
                Err(_) => {
                    failed += 1;
                    self.jobs.event(Event::SweepFailed(entry.index));
                }
            }
        }
        if !initial {
            self.jobs.step(Step::BackupDone { failed, gap_errors });
        }
    }

    async fn start_listener(&self, entry: &Entry, restart: bool) -> JobResult {
        let i = entry.index;
        let existing = self.jobs.connection(i).generation.is_some() && entry.row.get().is_some();
        // Attach first whenever a client and resolved row are already
        // available, so events during the watchdog delay are kept. Take the
        // baseline after attach: it may have replaced a spent client.
        let mut attached = None;
        if existing {
            self.jobs.attach(self.resolved(entry).await?).await?;
            attached = self.jobs.connection(i).generation;
        }
        if restart {
            sleep(RESTART_PAUSE).await;
        }
        let _ = self.jobs.ensure_connected(i).await;
        let after = self.jobs.connection(i);
        if !after.connected || after.generation.is_none() {
            return Err(JobError);
        }
        let account = self.resolved(entry).await?;
        // A sweep healed the client during the delay. Move to the new one.
        if attached.is_some() && attached != after.generation {
            self.jobs.close_listener(i).await?;
        }
        if attached != after.generation {
            self.jobs.attach(account).await?;
        }
        self.jobs.start_listener(account).await
    }

    async fn close_listener(&self, i: usize) {
        if self.jobs.close_listener(i).await.is_err() {
            self.jobs.event(Event::CloseListenerFailed(i));
        }
    }

    /// Close a dead listener and start an absent one, unless this account is
    /// backing off or waiting out a flood. Awaits only this account's jobs.
    async fn revive(&self, e: &Entry, restart: bool) {
        let i = e.index;
        if self.jobs.listener(i) == Listener::Dead && self.jobs.close_listener(i).await.is_err() {
            self.jobs.event(Event::CloseListenerFailed(i));
            e.restart.lock().unwrap().failed(Instant::now());
        }
        let now = Instant::now();
        if self.jobs.listener(i) != Listener::Absent
            || !e.restart.lock().unwrap().due(now)
            || self.jobs.listener_retry_at(i).is_some_and(|t| t > now)
        {
            return;
        }
        // Set only after a failure. A listener that was asked to stop, to
        // read its chats again, is not one.
        if e.restart.lock().unwrap().not_before.take().is_some() {
            self.jobs.step(Step::ListenerRetry(i));
        }
        self.jobs.step(Step::ListenerStarting(i));
        if self.start_listener(e, restart).await.is_ok() {
            e.restart.lock().unwrap().started = Some(Instant::now());
            self.jobs.step(Step::ListenerStarted(i));
        } else {
            self.jobs.event(Event::ListenerFailed(i));
            self.close_listener(i).await;
            e.restart.lock().unwrap().failed(Instant::now());
        }
    }

    /// One loop per account, running alongside the initial sweep. A long
    /// sweep, or a reconnect waiting for one account's client, never delays
    /// another account's listener, or this one's after its own sweep step.
    async fn watchdog(&self) {
        let guards = async {
            if !self.settings.listener {
                return;
            }
            join_all(self.entries.iter().map(|e| async move {
                // Keep startup and restarts in the same per-account loop.
                // A pending start must never trigger a second attach.
                self.revive(e, false).await;
                loop {
                    sleep(Duration::from_secs(1)).await;
                    self.revive(e, true).await;
                }
            }))
            .await;
        };
        let timer = async {
            if let Some(base) = self.settings.drain.filter(|d| !d.is_zero()) {
                self.jobs.step(Step::DrainEvery(base));
            }
        };
        // Give each listener a chance to attach before the first sweep
        // without waiting for every account to finish catching up. The line
        // of the drain timer comes between them, as in 9.16.0.
        tokio::join!(biased; guards, timer, self.sweep(true));
    }

    async fn drains(&self) {
        let Some(base) = self.settings.drain.filter(|d| !d.is_zero()) else {
            return pending().await;
        };
        let mut wait = base;
        let mut opened = false;
        loop {
            sleep(wait).await;
            if !opened {
                if self.jobs.open_drain().await.is_err() {
                    self.jobs.event(Event::OpenDrainFailed);
                    continue;
                }
                opened = true;
            }
            let mut outcome = DrainOutcome::Idle;
            for account in self.entries.iter().filter_map(Entry::account) {
                match self.jobs.drain_if_waiting(account).await {
                    Ok(stats) => outcome = outcome.max(stats.outcome()),
                    Err(_) => self.jobs.event(Event::DrainFailed(account.index)),
                }
            }
            wait = drain_wait(base, wait, outcome);
            if outcome == DrainOutcome::Trouble {
                self.jobs.step(Step::DrainDelayed(wait));
            }
        }
    }

    async fn scheduled(&self, now: &impl Fn() -> DateTime<Utc>) {
        let mut timer = Timer::new(&self.settings.cron, now());
        loop {
            timer.wait(now()).await;
            let tick = timer.poll(now(), self.sweeping.try_lock().is_err());
            if tick == Tick::Waiting {
                continue;
            }
            self.jobs.event(Event::Tick(tick));
            if matches!(tick, Tick::Run(_)) {
                let sweep = self.sweep(false);
                tokio::pin!(sweep);
                // Consume overlapping ticks while the sweep is suspended.
                loop {
                    tokio::select! {
                        () = timer.wait(now()) => {
                            let tick = timer.poll(now(), true);
                            if tick != Tick::Waiting {
                                self.jobs.event(Event::Tick(tick));
                            }
                        }
                        () = &mut sweep => break,
                    }
                }
            }
        }
    }

    async fn serve(&self, now: &impl Fn() -> DateTime<Utc>) -> JobResult {
        for entry in &self.entries {
            self.jobs.step(Step::Connecting(entry.index));
            if self.jobs.connect(entry.index).await.is_ok() {
                self.jobs.step(Step::Connected(entry.index));
            } else {
                self.jobs.event(Event::ConnectFailed(entry.index));
                if self.entries.len() == 1 {
                    return Err(JobError);
                }
            }
        }
        // Startup database failure is retried at each unresolved use.
        self.resolve().await;
        self.jobs.step(Step::Started);
        tokio::join!(biased; self.scheduled(now), self.drains(), self.watchdog());
        Ok(())
    }

    async fn heartbeat(&self, now: &impl Fn() -> DateTime<Utc>) {
        loop {
            if self.jobs.heartbeat(now().timestamp()).await.is_err() {
                self.jobs.event(Event::HeartbeatFailed);
            }
            sleep(Duration::from_secs(30)).await;
        }
    }

    async fn teardown(&self) {
        if self.settings.drain.is_some() && self.jobs.close_drain().await.is_err() {
            self.jobs.event(Event::CloseDrainFailed);
        }
        if self.settings.listener {
            for entry in &self.entries {
                let running = self.jobs.listener(entry.index) != Listener::Absent;
                if running {
                    self.jobs.step(Step::ListenerStopping(entry.index));
                }
                self.close_listener(entry.index).await;
                if running {
                    self.jobs.step(Step::ListenerStopped(entry.index));
                }
            }
        }
        for entry in &self.entries {
            if self.jobs.disconnect(entry.index).await.is_err() {
                self.jobs.event(Event::DisconnectFailed(entry.index));
            }
        }
    }
}

/// Pass Utc::now and the application's termination signal, or an injected
/// clock and shutdown future. Signal shutdown and await this function instead
/// of aborting its task. Only the first signal can interrupt an in-flight job.
pub async fn run_forever<J: BackupJobs>(
    jobs: &J,
    settings: &Settings,
    now: impl Fn() -> DateTime<Utc> + Sync,
    shutdown: impl Future<Output = ()>,
) -> JobResult {
    let runtime = Runtime {
        jobs,
        settings,
        entries: (1..=settings.accounts.get())
            .map(|index| Entry {
                index,
                row: OnceLock::new(),
                resolving: Mutex::new(()),
                restart: Default::default(),
            })
            .collect(),
        sweeping: Mutex::new(()),
    };
    let result = tokio::select! {
        biased;
        () = shutdown => {
            jobs.step(Step::Shutdown);
            Ok(())
        }
        () = runtime.heartbeat(&now) => Ok(()),
        result = runtime.serve(&now) => result,
    };
    runtime.teardown().await;
    result
}
