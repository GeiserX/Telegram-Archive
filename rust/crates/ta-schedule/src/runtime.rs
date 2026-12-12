//! The embedding service supplies scoped jobs, connection state and a shutdown
//! future. Timers and jobs run on the same Tokio task, with no detached timers.
use crate::cron::Cron;
use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use std::{
    future::{Future, pending},
    num::NonZeroUsize,
    sync::OnceLock,
    time::Duration,
};
use thiserror::Error;
use tokio::{sync::Mutex, time::sleep};

pub const MISFIRE_GRACE: TimeDelta = TimeDelta::hours(1);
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
    resolving: Mutex<()>,
    sweeping: Mutex<()>,
}

impl<J: BackupJobs> Runtime<'_, J> {
    async fn resolve(&self) -> JobResult {
        let _guard = self.resolving.lock().await;
        for entry in &self.entries {
            if entry.row.get().is_none() && self.jobs.connection(entry.index).identified {
                let id = self
                    .jobs
                    .resolve_row(entry.index)
                    .await
                    .inspect_err(|_| self.jobs.event(Event::ResolutionFailed(entry.index)))?;
                entry.row.get_or_init(|| id);
            }
        }
        Ok(())
    }

    async fn resolved(&self, entry: &Entry) -> JobResult<Account> {
        if entry.row.get().is_none() {
            self.resolve().await?;
        }
        entry.account().ok_or(JobError)
    }

    async fn sweep_account(&self, entry: &Entry, initial: bool) -> JobResult {
        let i = entry.index;
        let connection = self.jobs.connection(i);
        if !initial || connection.generation.is_none() || !connection.connected {
            self.jobs.ensure_connected(i).await?;
        }
        let account = self.resolved(entry).await?;
        self.jobs.backup(account).await?;
        if self.settings.fill_gaps && !matches!(self.jobs.fill_gaps(account).await, Ok(0)) {
            self.jobs.event(Event::GapErrors(i));
        }
        if self.settings.listener && self.jobs.listener(i) != Listener::Absent {
            self.jobs.reload_tracked_chats(account).await?;
        }
        Ok(())
    }

    async fn sweep(&self, initial: bool) {
        let _guard = self.sweeping.lock().await;
        for entry in &self.entries {
            if self.sweep_account(entry, initial).await.is_err() {
                self.jobs.event(Event::SweepFailed(entry.index));
            }
        }
    }

    async fn start_listener(&self, entry: &Entry, restart: bool) -> JobResult {
        let i = entry.index;
        let before = self.jobs.connection(i).generation;
        let existing = before.is_some() && entry.row.get().is_some();
        if existing {
            self.jobs.attach(self.resolved(entry).await?).await?;
        }
        // A sweep could reconnect during the watchdog delay. Attach first
        // whenever a client and resolved row are already available.
        if restart {
            sleep(Duration::from_secs(5)).await;
        }
        let _ = self.jobs.ensure_connected(i).await;
        let after = self.jobs.connection(i);
        if !after.connected || after.generation.is_none() {
            return Err(JobError);
        }
        let account = self.resolved(entry).await?;
        if existing && before != after.generation {
            self.jobs.close_listener(i).await?;
        }
        if !existing || before != after.generation {
            self.jobs.attach(account).await?;
        }
        self.jobs.start_listener(account).await
    }

    async fn close_listener(&self, i: usize) {
        if self.jobs.close_listener(i).await.is_err() {
            self.jobs.event(Event::CloseListenerFailed(i));
        }
    }

    async fn listeners(&self, restart: bool) {
        if !self.settings.listener {
            return;
        }
        for e in &self.entries {
            if self.jobs.listener(e.index) == Listener::Dead {
                self.close_listener(e.index).await;
            }
        }
        for e in &self.entries {
            if self.jobs.listener(e.index) == Listener::Absent
                && self.start_listener(e, restart).await.is_err()
            {
                self.jobs.event(Event::ListenerFailed(e.index));
                self.close_listener(e.index).await;
            }
        }
    }

    async fn watchdog(&self) {
        self.sweep(true).await;
        loop {
            sleep(Duration::from_secs(1)).await;
            self.listeners(true).await;
        }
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
            if self.jobs.connect(entry.index).await.is_err() {
                self.jobs.event(Event::ConnectFailed(entry.index));
                if self.entries.len() == 1 {
                    return Err(JobError);
                }
            }
        }
        // Startup database failure is retried at each unresolved use.
        let _ = self.resolve().await;
        tokio::join!(biased; self.scheduled(now), async {
            self.listeners(false).await;
            tokio::join!(biased; self.drains(), self.watchdog());
        });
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
                self.close_listener(entry.index).await;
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
            })
            .collect(),
        resolving: Mutex::new(()),
        sweeping: Mutex::new(()),
    };
    let result = tokio::select! {
        biased;
        () = shutdown => Ok(()),
        () = runtime.heartbeat(&now) => Ok(()),
        result = runtime.serve(&now) => result,
    };
    runtime.teardown().await;
    result
}
