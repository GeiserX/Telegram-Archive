// SPDX-License-Identifier: GPL-3.0-or-later
use crate::{
    heartbeat,
    status::zone,
    storage::{db_error, with_db},
};
use async_trait::async_trait;
use chrono::Utc;
use futures_util::FutureExt;
use std::{
    num::NonZeroUsize,
    sync::{Arc, atomic::AtomicBool},
};
use ta_command::{Context, Environment, Failure, HandlerResult};
use ta_config::Config;
use ta_db::Database;
use ta_schedule::{
    cron::{Cron, capture_mode_lines},
    runtime::{
        self, Account, BackupJobs, Connection, DrainStats, Event, JobError, JobResult, Listener,
        Settings, Step,
    },
};
use ta_telegram::{Account as Client, Error, Options};
use tokio::sync::{Mutex as AsyncMutex, Notify, oneshot};

mod handoff;
mod jobs;
pub(crate) mod live;
mod report;
mod slot;

type Slot = slot::Slot<Client>;

fn options(cfg: &Config, index: usize) -> JobResult<Options> {
    let account = cfg.account(index).ok_or(JobError)?;
    let mut opts = Options::new(
        account
            .api_id
            .and_then(|n| i32::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or(JobError)?,
    );
    opts.device_model.clone_from(&cfg.telegram_device_model);
    if let Some(proxy) = &cfg.telegram_proxy {
        opts = opts.with_proxy(proxy).map_err(|_| JobError)?;
    }
    Ok(opts)
}

/// Said when another process holds the account's session store, as 9.x
/// does since #716. A standalone listener and a backup or the scheduler can
/// no longer share a session.
pub(crate) const STORE_HELD: &str = "another Telegram Archive process is using this account's session. Two processes on one Telegram session can lose the login, so this one stops. Stop the other process first. A standalone listener cannot run beside a backup or the schedule command: for backups and live updates together, run the schedule command alone.";

const AUTH_COMMAND: &str = "Run archive-tg auth or docker compose run --rm telegram-backup auth.";

/// Auth refuses to replace an existing store, even after the login expires.
pub(crate) fn signed_out(index: usize) -> String {
    format!(
        "Account {index}: {} Configure only this account with an unused session name. {AUTH_COMMAND}",
        ta_backup::SIGN_IN
    )
}

pub(crate) async fn resume(cfg: &Config, index: usize) -> JobResult<Client> {
    resume_until(cfg, index, std::future::pending()).await
}

/// [`resume`] that `stop` ends early, after every client the start ran has
/// shut down.
async fn resume_until(
    cfg: &Config,
    index: usize,
    stop: impl std::future::Future<Output = ()>,
) -> JobResult<Client> {
    try_resume(cfg, index, stop).await.map_err(|_| JobError)
}

/// Why an account did not resume. Another process holding its session
/// stops a whole run; any other failure is that account's alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unresumed {
    Held,
    Failed,
}

/// Both automatic and explicit imports read a source and need write
/// access to the configured store's parent for locking and staging.
fn session_failure(
    error: &ta_telegram::Error,
    source: &std::path::Path,
    store: &std::path::Path,
) -> String {
    match error {
        ta_telegram::Error::SessionCandidate { path, source } => {
            session_failure(source, path, store)
        }
        ta_telegram::Error::File(cause) => {
            let user = ta_config::process_user();
            format!(
                "Cannot access the session at {} or its store at {}: {cause}.{user} Check that the session file is readable and the session folder is writable.",
                source.display(),
                store.display()
            )
        }
        ta_telegram::Error::SessionInUse(reason) | ta_telegram::Error::InvalidSession(reason) => {
            format!("Cannot import {}: {reason}.", source.display())
        }
        _ => error.to_string(),
    }
}

async fn try_resume(
    cfg: &Config,
    index: usize,
    stop: impl std::future::Future<Output = ()>,
) -> Result<Client, Unresumed> {
    let account = cfg.account(index).ok_or(Unresumed::Failed)?;
    Client::resume_until(
        &account.session_path,
        options(cfg, index).map_err(|_| Unresumed::Failed)?,
        account.phone.as_deref().ok_or(Unresumed::Failed)?,
        stop,
    )
    .await
    .map_err(|e| {
        // Best effort: a closed stderr must not panic a run that still holds
        // other accounts' clients.
        match e {
            ta_telegram::Error::StoreHeld(_) => {
                ta_say::say!(Error, "session_lock", "Account {index}: {STORE_HELD}");
                Unresumed::Held
            }
            // As 9.14.2's connect() says before it gives up on the account.
            ta_telegram::Error::MissingStore => {
                let account_only = if cfg.accounts.len() > 1 {
                    " Configure only this account."
                } else {
                    ""
                };
                ta_say::say!(
                    Error,
                    "connection",
                    "Account {index}: {}{account_only} {AUTH_COMMAND}",
                    ta_backup::SIGN_IN
                );
                Unresumed::Failed
            }
            ta_telegram::Error::Unauthorized | ta_telegram::Error::CodeExpired => {
                ta_say::say!(Error, "connection", "{}", signed_out(index));
                Unresumed::Failed
            }
            e => {
                let store = ta_telegram::telethon::store_dir(&account.session_path);
                let sources = ta_telegram::telethon::telethon_files(&account.session_path);
                let reason = session_failure(&e, &sources[0], &store);
                ta_say::say!(Error, "connection", "Account {index}: {reason}");
                Unresumed::Failed
            }
        }
    })
}

/// Shuts a client down for the start and retire tasks. The old pool has
/// quit either way, so a failed flush is not an error here.
fn shut_down(client: Client) -> futures_util::future::BoxFuture<'static, ()> {
    Box::pin(async move {
        let _ = client.shutdown().await;
    })
}

pub(crate) async fn check_schema(db: &Database) -> HandlerResult {
    if db
        .capabilities()
        .await
        .map_err(db_error)?
        .revision
        .as_deref()
        != Some(ta_db::HEAD)
    {
        return Err(Failure::failed("Run migrate before starting capture."));
    }
    Ok(())
}

/// Run the same maintenance and reconciliation passes for an authorized
/// library caller as for a manual backup. The caller owns the connection.
/// Transcript delivery is best effort, matching the reference library.
pub async fn backup_account(
    db: &Database,
    client: &Client,
    scope: ta_config::AccountScopedConfig<'_>,
) -> Result<(), ta_capture::CaptureError> {
    let config = scope.base;
    let mut report =
        crate::media::sweep(db.clone(), client, scope, &mut Default::default()).await?;
    if jobs::after_backup(
        db,
        config,
        &Environment::process(),
        i64::from(report.account_id),
    )
    .await
    .is_err()
    {
        ta_say::say!(Warn, "telegram_backup", "Transcription drain failed.");
    }
    report.end().await;
    Ok(())
}

pub async fn backup(ctx: Context<'_>) -> HandlerResult {
    sweep_accounts(ctx, None).await.map(drop)
}

/// Hold every account's store, then reset the chat's cursor and sweep with
/// the same clients. A store another process holds refuses the run before
/// the reset, as 9.x does since #716.
pub async fn backfill_topics(ctx: Context<'_>, chat_id: i64) -> HandlerResult<bool> {
    sweep_accounts(ctx, Some(chat_id)).await
}

/// [`with_db`] for a sweep. After Ctrl+C it ends the process only when the
/// database is closed, and returns nothing to report.
async fn with_sweep<T>(
    env: &Environment,
    f: impl AsyncFnOnce(&Database) -> HandlerResult<T>,
) -> HandlerResult<T> {
    let mut sweep = None;
    let result = with_db(env, async |db| {
        sweep = Some(crate::SWEEP.lock().await);
        f(db).await
    })
    .await;
    drop(sweep);
    if crate::STOP.initialized() {
        std::future::pending().await
    }
    result
}

async fn sweep_accounts(ctx: Context<'_>, topic: Option<i64>) -> HandlerResult<bool> {
    with_sweep(ctx.env, async |db| {
        check_schema(db).await?;
        if let Some(id) = topic
            && !crate::storage::chat_exists(db, id, crate::storage::ChatScope::Metadata).await?
        {
            return Ok(false);
        }
        if topic.is_none()
            && db
                .record_backup_database(&ctx.config.backup_path)
                .await
                .is_err()
        {
            ta_say::say_to!(
                ctx.err,
                Warn,
                "telegram_backup",
                "Cannot record the backup database identity for the viewer."
            )?;
        }
        let live = Live {
            db,
            cfg: ctx.config,
            env: ctx.env,
        };
        let indexes: Vec<usize> = ctx.config.accounts.iter().map(|a| a.index).collect();
        sweep_with(&live, &indexes, topic, ctx.out, ctx.err).await
    })
    .await
}

/// What a sweep over the configured accounts needs from Telegram, the
/// archive and the media folder.
#[async_trait(?Send)]
trait Sweeps {
    type Client;
    async fn resume(&self, index: usize) -> Result<Self::Client, Unresumed>;
    async fn reset(&self, chat_id: i64) -> Result<u64, ()>;
    async fn maintain(&self, err: &mut dyn std::io::Write) -> HandlerResult;
    async fn sweep(
        &self,
        client: &Self::Client,
        index: usize,
    ) -> Result<ta_capture::Report, ta_capture::CaptureError>;
    async fn after_backup(&self, account_id: i64) -> JobResult;
    async fn shutdown(&self, client: Self::Client) -> JobResult;
}

struct Live<'a> {
    db: &'a Database,
    cfg: &'a Config,
    env: &'a Environment,
}

#[async_trait(?Send)]
impl Sweeps for Live<'_> {
    type Client = Client;

    async fn resume(&self, index: usize) -> Result<Client, Unresumed> {
        try_resume(self.cfg, index, std::future::pending()).await
    }

    async fn reset(&self, chat_id: i64) -> Result<u64, ()> {
        ta_import_store::reset_chat_sync_cursor(self.db, chat_id)
            .await
            .map_err(drop)
    }

    async fn maintain(&self, err: &mut dyn std::io::Write) -> HandlerResult {
        crate::media::maintain(self.db, &self.cfg.media_path, err).await
    }

    async fn sweep(
        &self,
        client: &Client,
        index: usize,
    ) -> Result<ta_capture::Report, ta_capture::CaptureError> {
        let scope = self.cfg.for_account(index).expect("configured index");
        crate::media::sweep(self.db.clone(), client, scope, &mut Default::default()).await
    }

    async fn after_backup(&self, account_id: i64) -> JobResult {
        jobs::after_backup(self.db, self.cfg, self.env, account_id).await
    }

    async fn shutdown(&self, client: Client) -> JobResult {
        client.shutdown().await.map_err(|_| JobError)
    }
}

/// Run the sweep until it ends or Ctrl+C stops it, then shut down every client
/// still held, whichever way the sweep ended. A client that is only dropped
/// neither waits for its runner nor drains its update relay.
async fn sweep_with<S: Sweeps>(
    sweeps: &S,
    indexes: &[usize],
    topic: Option<i64>,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> HandlerResult<bool> {
    let mut held = Vec::new();
    let result = tokio::select! {
        biased;
        _ = crate::STOP.wait() => Err(Failure::Reported),
        result = sweep_held(sweeps, indexes, topic, &mut held, out, err) => result,
    };
    shutdown_all(sweeps, &mut held).await;
    result
}

/// The sweep itself. Clients left in `held` are the caller's to shut down.
async fn sweep_held<S: Sweeps>(
    sweeps: &S,
    indexes: &[usize],
    topic: Option<i64>,
    held: &mut Vec<Option<S::Client>>,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> HandlerResult<bool> {
    // Accounts that already failed to resume, reported once.
    let mut unresumed = vec![false; indexes.len()];
    if let Some(chat_id) = topic {
        for (n, &i) in indexes.iter().enumerate() {
            match sweeps.resume(i).await {
                Ok(client) => held.push(Some(client)),
                // Another process holds this session: the run stops, as 9.x
                // refuses to run beside another process.
                Err(Unresumed::Held) => {
                    // Shut the held clients down before reporting.
                    shutdown_all(sweeps, held).await;
                    // Best effort: a closed stderr must not change the outcome.
                    let _ = ta_say::say_to!(
                        err,
                        Error,
                        "telegram_backup",
                        "Account {i}: could not resume an authorized Telegram account."
                    );
                    return Err(Failure::Reported);
                }
                // As 9.14.2's run_backup: this account fails, the others run.
                Err(Unresumed::Failed) => {
                    let _ = ta_say::say_to!(
                        err,
                        Error,
                        "telegram_backup",
                        "Account {i}: could not resume an authorized Telegram account."
                    );
                    unresumed[n] = true;
                    held.push(None);
                }
            }
        }
        if !unresumed.is_empty() && unresumed.iter().all(|&u| u) {
            return Err(Failure::Reported);
        }
        match sweeps.reset(chat_id).await {
            Ok(rows) if rows > 0 => {}
            Ok(_) => return Ok(false),
            Err(()) => return Err(Failure::failed("Could not reset the chat cursor.")),
        }
        // As 9.x does inside its backup: only now that every store is held
        // and the chat is known may the run move media files.
        sweeps.maintain(err).await?;
    }
    // As 9.14.2's run_backup: with several accounts the run fails only when
    // every account failed. Each failure is still reported by its index.
    let mut failed = 0;
    for (n, &i) in indexes.iter().enumerate() {
        let client = match held.get_mut(n).and_then(Option::take) {
            Some(client) => client,
            None if unresumed[n] => {
                failed += 1;
                continue;
            }
            None => match sweeps.resume(i).await {
                Ok(client) => client,
                Err(_) => {
                    // Best effort: a closed stderr must not change the outcome.
                    let _ = ta_say::say_to!(
                        err,
                        Error,
                        "telegram_backup",
                        "Account {i}: could not resume an authorized Telegram account."
                    );
                    failed += 1;
                    continue;
                }
            },
        };
        // A stopped sweep leaves its client in `held`.
        held.resize_with(held.len().max(n + 1), || None);
        let result = sweeps.sweep(held[n].insert(client), i).await;
        let client = held[n].take().expect("inserted above");
        let mut account_failed = false;
        if sweeps.shutdown(client).await.is_err() {
            let _ = ta_say::say_to!(
                err,
                Warn,
                "telegram_backup",
                "Account {i}: shutdown failed."
            );
            account_failed = true;
        }
        match result {
            Ok(mut r) => {
                if sweeps.after_backup(i64::from(r.account_id)).await.is_err() {
                    let _ = ta_say::say_to!(
                        err,
                        Warn,
                        "telegram_backup",
                        "Account {i}: transcription drain failed."
                    );
                }
                r.end().await;
                writeln!(
                    out,
                    "Account {i}: {} dialogs, {} new messages ({} read), {} downloads, {} topics, {} unresolved, {} inaccessible.",
                    r.dialogs,
                    r.messages,
                    r.messages_read,
                    r.downloads,
                    r.topics,
                    r.unresolved,
                    r.inaccessible
                )?;
            }
            Err(ta_capture::CaptureError::Unauthorized) => {
                let _ = ta_say::say_to!(err, Error, "connection", "{}", signed_out(i));
                account_failed = true;
            }
            Err(e) => {
                let _ = ta_say::say_to!(
                    err,
                    Error,
                    "telegram_backup",
                    "Account {i}: backup failed: {e}."
                );
                account_failed = true;
            }
        }
        failed += usize::from(account_failed);
    }
    if failed > 0 && failed == indexes.len() {
        Err(Failure::Reported)
    } else {
        Ok(true)
    }
}

async fn shutdown_all<S: Sweeps>(sweeps: &S, clients: &mut Vec<Option<S::Client>>) {
    for client in clients.drain(..).flatten() {
        let _ = sweeps.shutdown(client).await;
    }
}

pub async fn schedule(ctx: Context<'_>) -> HandlerResult {
    let cfg = ctx.config;
    let zone = zone(ctx.env)?;
    let cron = Cron::parse(&cfg.listener.schedule, zone.clone())
        .map_err(|e| Failure::Failed(format!("Invalid SCHEDULE: {e}")))?;
    let settings = Settings {
        cron,
        accounts: NonZeroUsize::new(cfg.accounts.len())
            .ok_or_else(|| Failure::failed("No configured accounts."))?,
        listener: cfg.listener.enable_listener,
        fill_gaps: cfg.fill_gaps,
        drain: runtime::drain_interval(
            cfg.transcription.enabled,
            !cfg.transcription.url.is_empty(),
            cfg.transcription.drain_interval_minutes,
        ),
    };
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let shutdown = async {
        #[cfg(unix)]
        tokio::select! {
            _=tokio::signal::ctrl_c()=>signalled(2),
            _=terminate.recv()=>signalled(15),
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            signalled(2);
        }
        ta_db::STOPPING.store(true, std::sync::atomic::Ordering::Relaxed);
    };
    with_db(ctx.env, async |db| {
        check_schema(db).await?;
        if db
            .record_backup_database(&ctx.config.backup_path)
            .await
            .is_err()
        {
            ta_say::say_to!(
                ctx.err,
                Warn,
                "scheduler",
                "Cannot record the backup database identity for the viewer."
            )?;
        }
        for line in report::start_lines(cfg) {
            ta_say::say_to!(ctx.err, Info, "scheduler", "{line}")?;
        }
        ta_say::say_to!(ctx.err, Info, "scheduler", "SCHEDULE uses {zone}.")?;
        for line in capture_mode_lines(
            &cfg.listener.schedule,
            cfg.listener.enable_listener,
            Utc::now(),
            zone,
        ) {
            ta_say::say_to!(ctx.err, Info, "scheduler", "{line}")?;
        }
        ta_say::say_to!(ctx.err, Info, "scheduler", "{}", "=".repeat(60))?;
        let jobs = Jobs {
            db,
            report: report::Report::new(cfg),
            cfg: Arc::new(cfg.clone()),
            path: heartbeat(ctx.env),
            env: ctx.env,
            drain: AsyncMutex::new(None),
            slots: cfg.accounts.iter().map(|_| Slot::default()).collect(),
            starting: cfg.accounts.iter().map(|_| Default::default()).collect(),
            retiring: cfg.accounts.iter().map(|_| Default::default()).collect(),
        };
        runtime::run_forever(&jobs, &settings, Utc::now, shutdown)
            .await
            .map_err(|_| {
                Failure::failed(
                    "Scheduler startup failed. Check the authorized account and archive.",
                )
            })
    })
    .await
}

/// Say that a lost connection comes back. An account without a client had no
/// connection to lose.
async fn reconnecting(lost: bool, reopen: impl Future<Output = JobResult>) -> JobResult {
    if lost {
        ta_say::say!(Warn, "connection", "Connection lost, reconnecting...");
    }
    reopen.await?;
    ta_say::say!(Info, "connection", "Reconnected");
    Ok(())
}

/// As 9.16.0 names the signal: by its number.
fn signalled(signal: i32) {
    ta_say::say!(
        Info,
        "scheduler",
        "Received signal {signal}, shutting down gracefully..."
    );
}

struct Jobs<'a> {
    db: &'a Database,
    report: report::Report,
    cfg: Arc<Config>,
    path: &'a str,
    env: &'a Environment,
    drain: AsyncMutex<Option<jobs::Drain>>,
    slots: Vec<Slot>,
    starting: Vec<std::sync::Mutex<Option<handoff::Starting<Client>>>>,
    /// Shutdowns of replaced clients, joined by `disconnect`.
    retiring: Vec<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl Jobs<'_> {
    fn slot(&self, i: usize) -> &Slot {
        &self.slots[i - 1]
    }

    /// Resume account `i` on a task this account keeps. A caller interrupted
    /// mid-start, as by a stop during startup, abandons nothing: `disconnect`
    /// stops that task and joins it, and a client it finishes with nobody
    /// waiting is shut down there.
    async fn start(&self, i: usize) -> JobResult<Client> {
        let cfg = self.cfg.clone();
        let resume = move |stopped: oneshot::Receiver<()>| async move {
            resume_until(&cfg, i, async {
                let _ = stopped.await;
            })
            .await
        };
        handoff::start(&self.starting[i - 1], resume, shut_down).await
    }

    /// Replace a spent or stopped client under its lock. Join this account's
    /// listener first: it holds the only other reference, and two clients
    /// must never run on one session. Never reconnect during a flood wait.
    async fn reopen(&self, i: usize, client: &mut Option<Arc<Client>>) -> JobResult {
        let slot = self.slot(i);
        if let Some(until) = slot.retry_at() {
            return Err(slot.fail(report::waiting(until)));
        }
        if slot.close().await.is_err() {
            self.event(Event::CloseListenerFailed(i));
        }
        if let Some(old) = slot.release(client)? {
            // The old pool has quit either way; a failed flush must not keep
            // the account offline.
            handoff::retire(&self.retiring[i - 1], old, shut_down).await;
        }
        let fresh = self
            .start(i)
            .await
            .map_err(|_| slot.fail(report::OFFLINE))?;
        slot.install(client, fresh);
        Ok(())
    }

    /// Say why the backup of account `i` failed, as 9.16.0's backup does,
    /// and keep the cause for the scheduler's own line.
    fn backup_failed(&self, i: usize, reason: impl std::fmt::Display) -> JobError {
        ta_say::say!(Error, "telegram_backup", "Backup failed: {reason}");
        self.slot(i).fail(reason)
    }

    async fn gaps(&self, account: Account) -> Result<(u64, u64), String> {
        let client = self.slot(account.index).client.lock().await;
        let scope = self
            .cfg
            .for_account(account.index)
            .ok_or(report::UNRESOLVED)?;
        let client = client.as_ref().ok_or(report::OFFLINE)?;
        let summary = crate::gaps::scan_account(self.db, client, scope, None)
            .await
            .map_err(|e| {
                if matches!(e, ta_backup::Error::Unauthorized) {
                    ta_say::say!(Error, "connection", "{}", signed_out(account.index));
                }
                e.to_string()
            })?;
        Ok((summary.errors as u64, summary.total_recovered as u64))
    }
}

#[async_trait]
impl BackupJobs for Jobs<'_> {
    fn event(&self, event: Event) {
        let reason = match event {
            // The backup or listener that needs the row fails with it too.
            Event::ResolutionFailed(i) => self.slot(i).reason(),
            Event::SweepFailed(i) | Event::ListenerFailed(i) | Event::CloseListenerFailed(i) => {
                self.slot(i).take_reason()
            }
            _ => None,
        };
        self.report.event(&event, reason);
    }

    fn step(&self, step: Step) {
        self.report.step(step);
    }

    async fn heartbeat(&self, seconds: i64) -> JobResult {
        runtime::write_heartbeat(self.path, seconds)
    }

    fn connection(&self, i: usize) -> Connection {
        self.slot(i).connection()
    }

    async fn connect(&self, i: usize) -> JobResult {
        let slot = self.slot(i);
        let mut client = slot.client.lock().await;
        if client.is_none() {
            let fresh = self.start(i).await?;
            slot.install(&mut client, fresh);
        }
        Ok(())
    }

    /// Heal before each sweep and listener restart, like the reference
    /// scheduler. Only a stopped sender pool is replaced: a transient
    /// disconnect heals inside the pool, and other errors are not retried.
    async fn ensure_connected(&self, i: usize) -> JobResult {
        let slot = self.slot(i);
        let mut client = slot.client.lock().await;
        let dead = match client.as_deref() {
            None => true,
            Some(_) if slot.flooded() => false,
            Some(c) => stopped(slot, c).await,
        };
        if dead {
            let lost = client.is_some();
            reconnecting(lost, self.reopen(i, &mut client)).await?;
        }
        // A flood the probe met: no sweep or restart until the wait ends.
        if let Some(until) = slot.retry_at() {
            return Err(slot.fail(report::waiting(until)));
        }
        Ok(())
    }

    async fn resolve_row(&self, i: usize) -> JobResult<i64> {
        let slot = self.slot(i);
        let client = slot.client.lock().await;
        slot.take_reason();
        let owner = client
            .as_ref()
            .ok_or_else(|| slot.fail(report::OFFLINE))?
            .me()
            .id();
        let cfg = self.cfg.account(i).ok_or(JobError)?;
        ta_import_store::ensure_account(self.db, owner, i, &cfg.label)
            .await
            .map_err(|_| slot.fail(report::DATABASE))
    }

    async fn backup(&self, account: Account) -> JobResult {
        let i = account.index;
        let slot = self.slot(i);
        let mut client = slot.client.lock().await;
        if let Some(until) = slot.retry_at() {
            return Err(self.backup_failed(i, report::waiting(until)));
        }
        let tries = Tries {
            jobs: self,
            index: i,
            client: &mut client,
        };
        let mut report = match twice(tries).await {
            Ok(report) => report,
            Err(e @ ta_capture::CaptureError::Flood { seconds }) => {
                slot.defer(seconds);
                return Err(self.backup_failed(i, e));
            }
            Err(ta_capture::CaptureError::Unauthorized) => {
                ta_say::say!(Error, "connection", "{}", signed_out(i));
                return Err(self.backup_failed(i, "authorization required"));
            }
            Err(e) => return Err(self.backup_failed(i, e)),
        };
        drop(client);
        let same = i64::from(report.account_id) == account.id;
        if same
            && jobs::after_backup(self.db, &self.cfg, self.env, account.id)
                .await
                .is_err()
        {
            self.event(Event::DrainFailed(i));
        }
        report.end().await;
        if !same {
            return Err(self.backup_failed(i, "account identity did not match"));
        }
        Ok(())
    }

    fn listener(&self, i: usize) -> Listener {
        self.slot(i).listener()
    }

    fn listener_retry_at(&self, i: usize) -> Option<tokio::time::Instant> {
        self.slot(i).retry_at()
    }

    async fn attach(&self, account: Account) -> JobResult {
        let i = account.index;
        let slot = self.slot(i);
        let mut guard = slot.client.lock().await;
        if guard.is_none() {
            return Err(slot.fail(report::OFFLINE));
        }
        if let Some(until) = slot.retry_at() {
            return Err(slot.fail(report::waiting(until)));
        }
        if slot.listener() != Listener::Absent {
            return Err(slot.fail("the previous listener still runs"));
        }
        // The previous listener took this client's only update receiver.
        // Replace it here, before the watchdog pause, so a restart costs one
        // connection and a sweep that heals afterwards finds it current.
        if slot.spent() {
            self.reopen(i, &mut guard).await?;
        }
        let client = guard.as_ref().ok_or(JobError)?.clone();
        let viewer = match self.db {
            Database::Postgres(_) => ta_listener::RealtimeConfig::default(),
            // An unparsable VIEWER_PORT turns off only the viewer push: the
            // empty host makes `with_delivery` report it, and capture starts.
            Database::Sqlite(_) => {
                jobs::viewer(&self.cfg, self.env).unwrap_or_else(|_| ta_listener::RealtimeConfig {
                    viewer_host: String::new(),
                    ..Default::default()
                })
            }
        };
        let (stop, rx) = oneshot::channel();
        let (tx, ready) = oneshot::channel();
        let listened = Arc::new(AtomicBool::new(false));
        let reload = Arc::<Notify>::default();
        let task = live::run(
            self.db.clone(),
            self.cfg.clone(),
            client,
            account,
            viewer,
            tx,
            rx,
            listened.clone(),
            reload.clone(),
        );
        slot.spawn(task, stop, ready, reload, listened)
    }

    async fn start_listener(&self, account: Account) -> JobResult {
        let slot = self.slot(account.index);
        let ready = slot.take_ready().ok_or(JobError)?;
        if ready.await.is_err() {
            return Err(slot.ended().await);
        }
        Ok(())
    }

    async fn reload_tracked_chats(&self, account: Account) -> JobResult {
        self.slot(account.index).reload();
        Ok(())
    }

    /// Join the listener only. The client stays for any sweep still using
    /// it, and the next attach replaces it once that sweep is done.
    async fn close_listener(&self, i: usize) -> JobResult {
        self.slot(i).close().await
    }

    async fn disconnect(&self, i: usize) -> JobResult {
        handoff::stop_start(&self.starting[i - 1], shut_down).await;
        handoff::join_retired(&self.retiring[i - 1]).await;
        let slot = self.slot(i);
        let mut client = slot.client.lock().await;
        if let Some(client) = slot.release(&mut client)? {
            client.shutdown().await.map_err(|_| JobError)?;
        }
        Ok(())
    }

    async fn fill_gaps(&self, account: Account) -> JobResult<u64> {
        let result = self.gaps(account).await;
        self.report.gaps(account.index, &result);
        result.map(|(errors, _)| errors).map_err(|_| JobError)
    }

    async fn open_drain(&self) -> JobResult {
        let mut drain = self.drain.lock().await;
        if drain.is_none() {
            *drain = Some(jobs::Drain::open(self.db, &self.cfg, self.env)?);
        }
        Ok(())
    }

    async fn drain_if_waiting(&self, account: Account) -> JobResult<DrainStats> {
        let Ok(mut drain) = self.drain.try_lock() else {
            return Ok(DrainStats::default());
        };
        drain.as_mut().ok_or(JobError)?.tick(account.id).await
    }

    async fn close_drain(&self) -> JobResult {
        // The archive pool is shared with capture and closed by with_db.
        self.drain.lock().await.take();
        Ok(())
    }
}

/// A stopped pool fails every request at once with `Stopped`, so one cheap
/// read tells it apart from a transient disconnect without waiting.
async fn stopped(slot: &Slot, client: &Client) -> bool {
    let probe = client
        .backup()
        .with_retry(ta_telegram::Retry::ONCE)
        .dialog_filters()
        .await;
    probed(slot, probe)
}

/// One scheduled backup of an account: its sweep, and the fresh client for a
/// second one.
#[async_trait]
trait Repeat: Send {
    type Report: Send;
    async fn sweep(
        &mut self,
        held: &mut ta_capture::Held,
    ) -> Result<Self::Report, ta_capture::CaptureError>;
    async fn heal(&mut self) -> JobResult;
}

struct Tries<'a> {
    jobs: &'a Jobs<'a>,
    index: usize,
    client: &'a mut Option<Arc<Client>>,
}

#[async_trait]
impl Repeat for Tries<'_> {
    type Report = ta_capture::Report;

    async fn sweep(
        &mut self,
        held: &mut ta_capture::Held,
    ) -> Result<ta_capture::Report, ta_capture::CaptureError> {
        let scope = self.jobs.cfg.for_account(self.index);
        let (Some(client), Some(scope)) = (self.client.as_deref(), scope) else {
            return Err(ta_capture::CaptureError::Telegram(report::OFFLINE.into()));
        };
        crate::media::sweep(self.jobs.db.clone(), client, scope, held).await
    }

    async fn heal(&mut self) -> JobResult {
        let client = self.client.as_deref().ok_or(JobError)?;
        if !stopped(self.jobs.slot(self.index), client).await {
            return Err(JobError);
        }
        reconnecting(true, self.jobs.reopen(self.index, self.client)).await
    }
}

/// Repeat a sweep once, on a fresh client, only when the sender pool itself
/// stopped mid-sweep: `heal` fails for any other reason, and that waits for a
/// tick. Both tries are one run for the messages that failed in it.
async fn twice<R: Repeat>(mut tries: R) -> Result<R::Report, ta_capture::CaptureError> {
    use ta_capture::CaptureError::{Archive, Telegram};
    let mut held = ta_capture::Held::new();
    let first = tries.sweep(&mut held).await;
    if let Err(Telegram(_) | Archive(ta_backup::Error::Interrupted)) = first
        && tries.heal().await.is_ok()
    {
        return tries.sweep(&mut held).await;
    }
    first
}

/// A flood from the probe holds the slot until the wait ends.
fn probed<C, T>(slot: &slot::Slot<C>, probe: Result<T, ta_telegram::Error>) -> bool {
    match probe {
        Err(ta_telegram::Error::Stopped) => true,
        Err(ta_telegram::Error::Flood { seconds, .. }) => {
            slot.defer(seconds);
            false
        }
        _ => false,
    }
}

fn show_qr(uri: &str) -> bool {
    use std::io::{IsTerminal, Write};
    let mut terminal = std::io::stdout().lock();
    if !terminal.is_terminal() {
        return false;
    }
    let Ok(code) = qrcode::QrCode::new(uri.as_bytes()) else {
        return false;
    };
    // A fixed light background keeps the quiet zone visible on dark terminals.
    let image = code
        .render::<qrcode::render::unicode::Dense1x2>()
        .quiet_zone(true)
        .module_dimensions(1, 1)
        .build();
    for row in image.lines() {
        if writeln!(terminal, "\x1b[30;47m{row}\x1b[0m").is_err() {
            return false;
        }
    }
    terminal.flush().is_ok()
}

/// Build the native session of one account from a 9.x Telethon file, which
/// stays untouched. A v10 import holds the 9.x session lock (.tg-archive.lock)
/// only while it imports, and v10 processes first queue on
/// .tg-archive.import.lock in the same folder. So a v10 process on the same
/// data directory is waited for, and only a running 9.x refuses the import.
pub async fn import_telethon(
    ctx: Context<'_>,
    from: String,
    account: Option<usize>,
) -> HandlerResult {
    let accounts = &ctx.config.accounts;
    let target = match account {
        Some(n) => accounts.iter().find(|a| a.index == n),
        None if accounts.len() == 1 => accounts.first(),
        None => {
            return Err(Failure::failed(
                "Several accounts are configured. Choose one with --account N.",
            ));
        }
    };
    let Some(target) = target else {
        return Err(Failure::failed("No configured account has that number."));
    };
    let index = target.index;
    match ta_telegram::telethon::import(std::path::Path::new(&from), &target.session_path).await {
        Ok(imported) => {
            let state = if imported.update_state {
                "with its update state"
            } else {
                "without an update state"
            };
            writeln!(
                ctx.out,
                "Account {index}: imported the Telethon session (data center {}) {state}.",
                imported.dc_id
            )?;
            Ok(())
        }
        Err(ta_telegram::Error::File(e)) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(Failure::Failed(format!(
                "Account {index}: a native session already exists. It was not replaced."
            )))
        }
        Err(ta_telegram::Error::Unauthorized) => Err(Failure::Failed(format!(
            "Account {index}: the Telethon session holds no authorization key. Log in with auth instead."
        ))),
        Err(error) => {
            let store = ta_telegram::telethon::store_dir(&target.session_path);
            let reason = session_failure(&error, std::path::Path::new(&from), &store);
            Err(Failure::Failed(format!("Account {index}: {reason}")))
        }
    }
}

/// The setting that holds the phone number of account `index`.
fn phone_setting(env: &Environment, index: usize) -> String {
    let indexed = format!("TG_ACCOUNT_{index}_PHONE_NUMBER");
    // As in ta-config, an empty value is no setting.
    match env.get(&indexed) {
        Some(phone) if !phone.trim().is_empty() => indexed,
        _ => "TELEGRAM_PHONE".into(),
    }
}

/// The real cause and what to do next. No phone number, code or password.
fn login_failure(
    index: usize,
    error: &Error,
    store: &dyn std::fmt::Display,
    phone: &str,
    kept: bool,
) -> String {
    let cause = match error {
        Error::File(e) if e.kind() == std::io::ErrorKind::AlreadyExists => format!(
            "{store} already exists and was not changed. Set SESSION_NAME (TG_ACCOUNT_<N>_SESSION_NAME with several accounts) to an unused name, or delete that folder if its login never worked."
        ),
        Error::File(e) => format!(
            "the session folder cannot be used (I/O error ({:?})). Check that it is writable.",
            e.kind()
        ),
        // This account has no other store, and its path is no secret here.
        Error::StoreUnusable { .. } => error.to_string(),
        Error::Disconnected | Error::Stopped => "no connection to Telegram.".into(),
        Error::Attempts => "three wrong codes or passwords.".into(),
        Error::WrongAccount => format!(
            "this login does not have the configured phone number. Check {phone}. To go on with the same session name, delete {store} and run auth again."
        ),
        error => format!("{}.", ta_capture::reason(error)),
    };
    let kept = if kept && !matches!(error, Error::WrongAccount) {
        kept_store(store)
    } else {
        String::new()
    };
    format!("Authorization failed for account {index}: {cause}{kept}")
}

fn kept_store(store: &dyn std::fmt::Display) -> String {
    format!(
        " Telegram may have accepted this login, so {store} was kept. Try backup. If it asks for a login, delete that folder and run auth again."
    )
}

pub async fn auth(ctx: Context<'_>, qr: bool) -> HandlerResult {
    let stop = crate::ctrl_c().shared();
    // Listen before the first store is created.
    let _ = stop.clone().now_or_never();
    for account in &ctx.config.accounts {
        let index = account.index;
        let failed = || Failure::Failed(format!("Check the settings of account {index}."));
        let opts = options(ctx.config, index).map_err(|_| failed())?;
        let phone = account.phone.as_deref().ok_or_else(failed)?;
        let hash = account.api_hash.as_deref().ok_or_else(failed)?;
        writeln!(ctx.err, "Authorizing account {index}.")?;
        let prompt = |prompt| async move {
            let label = match prompt {
                ta_telegram::Prompt::Code => "Login code: ",
                ta_telegram::Prompt::Password => "Two-step password: ",
            };
            let answer = tokio::task::spawn_blocking(move || rpassword::prompt_password(label))
                .await
                .ok()?;
            // A prompt turns Ctrl+C into the signal that ends the login below.
            if matches!(&answer, Err(e) if e.kind() == std::io::ErrorKind::Interrupted) {
                std::future::pending::<()>().await;
            }
            answer.ok().filter(|v| !v.is_empty())
        };
        if qr {
            writeln!(
                ctx.err,
                "Scan the QR code in Telegram under Settings > Devices."
            )?;
        }
        let dir = &account.session_path;
        let store = ta_telegram::telethon::store_dir(dir);
        let existed = store.exists();
        let login = async {
            let end = stop.clone();
            let client = if qr {
                Client::authorize_new_qr(dir, opts, phone, hash, end, show_qr, prompt).await
            } else {
                Client::authorize_new(dir, opts, phone, hash, end, prompt).await
            }?;
            tokio::select! {
                biased;
                () = stop.clone() => Err(Error::Cancelled),
                closed = client.shutdown() => Ok(closed),
            }
        };
        let result = login.await;
        // Leaving the login above has deleted a store that cannot be signed in.
        let kept = !existed && store.exists();
        let phone = phone_setting(ctx.env, index);
        let reason = |error: &_| login_failure(index, error, &store.display(), &phone, kept);
        if stop.peek().is_some() {
            if kept {
                ta_say::err!("{}", reason(&Error::Cancelled));
            }
            std::process::exit(130);
        }
        result
            .map_err(|e| Failure::Failed(reason(&e)))?
            .map_err(|_| {
                let kept = kept_store(&store.display());
                Failure::Failed(format!("Telegram shutdown failed.{kept}"))
            })?;
        writeln!(ctx.out, "Account {index} authorized.")?;
    }
    Ok(())
}

/// Run one listener per configured account, without scheduling a history sweep.
pub async fn standalone(ctx: Context<'_>) -> HandlerResult {
    ta_say::say_to!(
        ctx.err,
        Info,
        "listener",
        "The listener holds the account sessions, so no other process can use them while it runs. For backups and live updates together, run the schedule command instead."
    )?;
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let stop = async {
        #[cfg(unix)]
        tokio::select! { _=tokio::signal::ctrl_c()=>(), _=term.recv()=>() }
        #[cfg(not(unix))]
        let _ = tokio::signal::ctrl_c().await;
        ta_db::STOPPING.store(true, std::sync::atomic::Ordering::Relaxed);
    };
    with_db(ctx.env, async |db| {
        check_schema(db).await?;
        if db
            .record_backup_database(&ctx.config.backup_path)
            .await
            .is_err()
        {
            ta_say::say_to!(
                ctx.err,
                Warn,
                "listener",
                "Cannot record the backup database identity for the viewer."
            )?;
        }
        let jobs = Jobs {
            db,
            report: report::Report::standalone(ctx.config),
            env: ctx.env,
            drain: AsyncMutex::new(None),
            cfg: Arc::new(ctx.config.clone()),
            path: heartbeat(ctx.env),
            slots: ctx
                .config
                .accounts
                .iter()
                .map(|_| Slot::default())
                .collect(),
            starting: ctx
                .config
                .accounts
                .iter()
                .map(|_| Default::default())
                .collect(),
            retiring: ctx
                .config
                .accounts
                .iter()
                .map(|_| Default::default())
                .collect(),
        };
        let indexes = ctx.config.accounts.iter().map(|cfg| cfg.index);
        listen(&jobs, indexes, stop, ctx.err).await
    })
    .await
}

/// Start a listener on every account, wait for a stop signal or for any
/// listener to end, then tear down every account that started. The signal
/// also ends a start in progress, as it does for the schedule. Reporting is
/// best effort and always comes after the teardown it reports, so a closed
/// stderr can never skip a shutdown.
async fn listen<J: BackupJobs>(
    jobs: &J,
    indexes: impl IntoIterator<Item = usize>,
    stop: impl std::future::Future<Output = ()>,
    err: &mut dyn std::io::Write,
) -> HandlerResult {
    let mut stop = std::pin::pin!(stop);
    let mut running = Vec::new();
    let mut unclean = false;
    for index in indexes {
        let opened = async {
            jobs.connect(index).await?;
            let account = Account {
                index,
                id: jobs.resolve_row(index).await?,
            };
            jobs.attach(account).await?;
            jobs.start_listener(account).await
        };
        // A start that is already done wins over the signal; either way every
        // started account is torn down below.
        let opened = tokio::select! {
            biased;
            opened = opened => opened,
            () = &mut stop => {
                unclean |= !shut(jobs, index, None, err).await;
                return finish(jobs, running, unclean).await;
            }
        };
        if opened.is_ok() {
            running.push(index);
        } else {
            unclean |= !shut(jobs, index, Some("listener failed to start"), err).await;
            jobs.event(Event::ListenerFailed(index));
        }
    }
    if running.is_empty() {
        return Err(Failure::failed("No configured listener started."));
    }
    let ended = async {
        while running
            .iter()
            .all(|&i| jobs.listener(i) == Listener::Running)
        {
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    };
    tokio::select! {() = stop => (), () = ended => ()}
    finish(jobs, running, unclean).await
}

/// Tear down every running account. A listener that ended or failed to close
/// fails the run, and so does an earlier shutdown that failed.
async fn finish<J: BackupJobs>(jobs: &J, running: Vec<usize>, unclean: bool) -> HandlerResult {
    let mut failed = false;
    for index in running {
        failed |= !teardown(jobs, index).await;
    }
    if failed {
        Err(Failure::failed("A listener stopped unexpectedly."))
    } else if unclean {
        Err(Failure::Reported)
    } else {
        Ok(())
    }
}

/// Tear down an account that is not running, then report why it stopped and
/// whether the teardown failed.
async fn shut<J: BackupJobs>(
    jobs: &J,
    index: usize,
    why: Option<&str>,
    err: &mut dyn std::io::Write,
) -> bool {
    let clean = teardown(jobs, index).await;
    if let Some(why) = why {
        let _ = ta_say::say_to!(err, Error, "listener", "Account {index}: {why}.");
    }
    if !clean {
        let _ = ta_say::say_to!(err, Warn, "listener", "Account {index}: shutdown failed.");
    }
    clean
}

/// Join the listener, then shut the client down so its update relay drains,
/// the same order the schedule uses. Returns false if either step failed.
async fn teardown<J: BackupJobs>(jobs: &J, index: usize) -> bool {
    let closed = jobs.close_listener(index).await.is_ok();
    let disconnected = jobs.disconnect(index).await.is_ok();
    if !closed {
        jobs.event(Event::CloseListenerFailed(index));
    }
    disconnected && closed
}

#[cfg(all(test, unix))]
mod report_tests;
#[cfg(all(test, unix))]
mod resume_tests;
#[cfg(test)]
mod standalone_tests;
#[cfg(test)]
mod sweep_tests;
#[cfg(test)]
mod probe_tests {
    use super::*;

    #[test]
    fn an_empty_indexed_phone_is_not_the_setting_of_the_login() {
        for (value, name) in [
            ("", "TELEGRAM_PHONE"),
            (" ", "TELEGRAM_PHONE"),
            ("+10000000001", "TG_ACCOUNT_1_PHONE_NUMBER"),
        ] {
            let env = Environment::from_map([("TG_ACCOUNT_1_PHONE_NUMBER", value)]);
            assert_eq!(phone_setting(&env, 1), name, "{value:?}");
        }
    }

    /// Fails on the first client, and notes the client and the messages held.
    struct Fake<'a> {
        client: usize,
        error: fn() -> ta_capture::CaptureError,
        healed: bool,
        seen: &'a mut Vec<(usize, usize)>,
    }

    #[async_trait]
    impl Repeat for Fake<'_> {
        type Report = ();

        async fn sweep(
            &mut self,
            held: &mut ta_capture::Held,
        ) -> Result<(), ta_capture::CaptureError> {
            self.seen.push((self.client, held.len()));
            held.insert((7, 2));
            if self.client == 0 {
                return Err((self.error)());
            }
            Ok(())
        }

        async fn heal(&mut self) -> JobResult {
            self.client += 1;
            if self.healed { Ok(()) } else { Err(JobError) }
        }
    }

    /// A stopped sender pool costs a scheduled backup one repeat, and both
    /// tries know the same failed messages. Any other error waits for a tick.
    #[tokio::test]
    async fn a_repeat_after_a_stopped_pool_belongs_to_the_same_run() {
        use ta_capture::CaptureError::{self, Archive, Telegram};
        type Case = (fn() -> CaptureError, bool, usize);
        let cases: [Case; 5] = [
            (|| Telegram("synthetic".into()), true, 2),
            (|| Archive(ta_backup::Error::Interrupted), true, 2),
            (|| Telegram("synthetic".into()), false, 1),
            (|| CaptureError::Unauthorized, true, 1),
            (|| CaptureError::Flood { seconds: 9 }, true, 1),
        ];
        for (error, healed, expected) in cases {
            let mut seen = Vec::new();
            let result = twice(Fake {
                client: 0,
                error,
                healed,
                seen: &mut seen,
            })
            .await;
            assert_eq!(result.is_ok(), expected == 2, "{result:?}");
            assert_eq!(seen, [(0, 0), (1, 1)][..expected]);
        }
    }

    /// A flood from the connection probe holds the slot until the wait ends,
    /// so no sweep or listener restart contacts Telegram before then.
    #[tokio::test]
    async fn a_flooded_probe_records_its_wait() {
        let held = slot::Slot::<()>::default();
        let flood = Error::Flood {
            seconds: 300,
            premium: false,
        };
        assert!(!probed(&held, Err::<(), _>(flood)));
        assert!(held.flooded());
        let fresh = slot::Slot::<()>::default();
        assert!(probed(&fresh, Err::<(), _>(Error::Stopped)));
        assert!(!probed(&fresh, Ok(())));
        assert!(!fresh.flooded());
    }
}
