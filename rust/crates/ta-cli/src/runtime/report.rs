// SPDX-License-Identifier: GPL-3.0-or-later
//! The scheduler's log lines, with the words of 9.16.0's scheduler.py.
//!
//! Best effort: the scheduler reports from its teardown too, and a closed
//! stderr must not skip the shutdowns after it.
use std::sync::atomic::{AtomicBool, Ordering};
use ta_config::Config;
use ta_schedule::runtime::{Event, Step, Tick};

pub(super) const OFFLINE: &str = "not connected to Telegram";
pub(super) const UNRESOLVED: &str = "the account row could not be resolved";
pub(super) const DATABASE: &str = "archive database operation failed";

/// Why Telegram may not be asked now.
pub(super) fn waiting(until: tokio::time::Instant) -> String {
    format!(
        "Telegram asked to wait, next attempt in {} seconds",
        until
            .saturating_duration_since(tokio::time::Instant::now())
            .as_secs()
            + 1
    )
}

pub(super) struct Report {
    several: bool,
    /// The `listen` command, whose lines are the listener's own.
    standalone: bool,
    schedule: String,
    /// The startup backup runs, not a scheduled one.
    initial: AtomicBool,
}

impl Report {
    pub(super) fn new(cfg: &Config) -> Self {
        Self {
            several: cfg.accounts.len() > 1,
            standalone: false,
            schedule: cfg.listener.schedule.clone(),
            initial: AtomicBool::new(false),
        }
    }

    pub(super) fn standalone(cfg: &Config) -> Self {
        Self {
            standalone: true,
            ..Self::new(cfg)
        }
    }

    fn prefix(&self, index: usize) -> String {
        if self.several {
            format!("[account {index}] ")
        } else {
            String::new()
        }
    }

    pub(super) fn step(&self, step: Step) {
        macro_rules! info {
            ($($arg:tt)*) => { ta_say::say!(Info, "scheduler", $($arg)*) };
        }
        match step {
            Step::Connecting(i) => {
                info!(
                    "{}Establishing shared Telegram connection...",
                    self.prefix(i)
                )
            }
            Step::Connected(i) => info!("{}Shared connection established", self.prefix(i)),
            Step::Started => {
                info!("Backup scheduled with cron: {}", self.schedule);
                info!("Scheduler started successfully");
            }
            Step::DrainEvery(every) => info!(
                "Transcription drain every {} minutes (TRANSCRIPTION_DRAIN_INTERVAL_MINUTES)",
                every.as_secs() / 60
            ),
            Step::DrainDelayed(wait) => info!(
                "Transcription timer: the drain ended on the server's side; next timer drain in {} minutes",
                wait.as_secs() / 60
            ),
            Step::InitialBackup => {
                self.initial.store(true, Ordering::Relaxed);
                info!("Running initial backup on startup...");
            }
            Step::InitialBackupDone(i) => info!("{}Initial backup completed", self.prefix(i)),
            Step::GapFill { index, initial } => info!(
                "{}Running {} gap-fill...",
                self.prefix(index),
                if initial { "initial" } else { "post-backup" }
            ),
            // The failure of a single account is its own line.
            Step::BackupDone { failed, .. } if failed > 0 => {
                if self.several {
                    ta_say::say!(
                        Warn,
                        "scheduler",
                        "Scheduled backup completed, but {failed} account(s) failed"
                    );
                }
            }
            Step::BackupDone {
                gap_errors: true, ..
            } => ta_say::say!(
                Warn,
                "scheduler",
                "Scheduled backup completed, but gap-fill had errors"
            ),
            Step::BackupDone { .. } => info!("Scheduled backup completed successfully"),
            Step::ListenerRetry(_) => ta_say::say!(
                Warn,
                "scheduler",
                "Listener task not running, attempting restart..."
            ),
            Step::ListenerStarting(i) => {
                info!("{}Starting real-time listener...", self.prefix(i))
            }
            Step::ListenerStarted(i) => {
                info!("{}Real-time listener started successfully", self.prefix(i))
            }
            Step::ListenerStopping(i) => {
                info!("{}Stopping real-time listener...", self.prefix(i))
            }
            Step::ListenerStopped(i) => info!("{}Real-time listener stopped", self.prefix(i)),
            Step::Shutdown => {
                info!("Stopping scheduler...");
                info!("Scheduler stopped");
                info!("Shutdown requested; tearing down gracefully...");
            }
        }
    }

    /// `reason` is what the failed job left for this line. It holds fixed
    /// words, counts and Telegram's error codes only.
    pub(super) fn event(&self, event: &Event, reason: Option<String>) {
        macro_rules! warn {
            ($($arg:tt)*) => { ta_say::say!(Warn, "scheduler", $($arg)*) };
        }
        macro_rules! error {
            ($($arg:tt)*) => { ta_say::say!(Error, "scheduler", $($arg)*) };
        }
        match *event {
            // Without a reason, the connection's own line gave it.
            Event::ListenerFailed(i) if self.standalone => {
                if let Some(reason) = reason {
                    ta_say::say!(Error, "listener", "account {i} failed: {reason}");
                }
            }
            Event::CloseListenerFailed(i) if self.standalone => {
                if let Some(reason) = reason {
                    ta_say::say!(Error, "listener", "account {i}: Listener error: {reason}");
                }
            }
            Event::Tick(Tick::Run(_)) => {
                self.initial.store(false, Ordering::Relaxed);
                ta_say::say!(Info, "scheduler", "Scheduled backup starting...");
            }
            Event::Tick(Tick::Busy(_)) => {
                warn!("Skipping scheduled backup because another backup is already running")
            }
            Event::Tick(Tick::Misfire(due)) => {
                warn!("Scheduled backup of {due} was missed and is not run now")
            }
            Event::Tick(Tick::Waiting) => {}
            Event::ConnectFailed(i) => error!("Scheduler could not connect account {i}."),
            Event::ResolutionFailed(i) => warn!(
                "{}Could not resolve account rows yet: {}",
                self.prefix(i),
                reason.as_deref().unwrap_or(UNRESOLVED)
            ),
            Event::SweepFailed(i) => {
                let reason = reason.as_deref().unwrap_or(OFFLINE);
                if self.several {
                    error!("account {i} failed: {reason}");
                } else if self.initial.load(Ordering::Relaxed) {
                    error!("Initial backup failed: {reason}");
                } else {
                    error!("Scheduled backup failed: {reason}");
                }
            }
            // `Jobs::fill_gaps` gave the count or the cause.
            Event::GapErrors(_) => {}
            Event::ListenerFailed(i) => {
                let prefix = self.prefix(i);
                match reason.as_deref() {
                    None | Some(OFFLINE) => {
                        error!("{prefix}Cannot start listener: {OFFLINE}")
                    }
                    Some(reason) => error!("{prefix}Failed to start listener: {reason}"),
                }
            }
            Event::CloseListenerFailed(i) => {
                // Without a reason, `ListenerFailed` already gave it.
                if let Some(reason) = reason {
                    error!("{}Listener task died with error: {reason}", self.prefix(i));
                }
            }
            Event::OpenDrainFailed => {
                warn!("Transcription drain: the transcription settings are not usable")
            }
            Event::DrainFailed(i) => warn!("{}Transcription drain failed", self.prefix(i)),
            Event::HeartbeatFailed => warn!("Could not write heartbeat"),
            Event::CloseDrainFailed => warn!("Transcription drain teardown failed"),
            Event::DisconnectFailed(i) => warn!("{}Disconnect failed", self.prefix(i)),
        }
    }

    pub(super) fn gaps(&self, index: usize, result: &Result<(u64, u64), String>) {
        let prefix = self.prefix(index);
        let initial = self.initial.load(Ordering::Relaxed);
        match result {
            Ok((0, _)) => {}
            Ok((errors, _)) if initial => ta_say::say!(
                Warn,
                "scheduler",
                "{prefix}Initial gap-fill completed with {errors} error(s)"
            ),
            Ok((errors, recovered)) => ta_say::say!(
                Warn,
                "scheduler",
                "{prefix}Gap-fill completed with {errors} error(s) ({recovered} messages recovered)"
            ),
            Err(reason) if initial => ta_say::say!(
                Error,
                "scheduler",
                "{prefix}Initial gap-fill failed: {reason}"
            ),
            Err(reason) => {
                ta_say::say!(Error, "scheduler", "{prefix}Gap-fill failed: {reason}")
            }
        }
    }
}

/// What the scheduler will do, before it does it. The backup path is the
/// setting itself, which 9.16.0 prints too.
pub(super) fn start_lines(cfg: &Config) -> Vec<String> {
    let kinds = |types: &[ta_config::ChatType]| {
        types
            .iter()
            .map(|kind| match kind {
                ta_config::ChatType::Private => "private",
                ta_config::ChatType::Groups => "groups",
                ta_config::ChatType::Channels => "channels",
                ta_config::ChatType::Bots => "bots",
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let rule = "=".repeat(60);
    let types = kinds(&cfg.filters.chat_types);
    let mut lines = vec![
        rule.clone(),
        "Telegram Backup Automation".into(),
        rule,
        format!("Schedule: {}", cfg.listener.schedule),
        format!("Backup path: {}", cfg.backup_path.display()),
        format!(
            "Download media: {}",
            if cfg.media.download_media {
                "True"
            } else {
                "False"
            }
        ),
        format!(
            "Chat types: {}",
            if types.is_empty() {
                "(whitelist-only mode)"
            } else {
                &types
            }
        ),
    ];
    for account in &cfg.accounts {
        let f = &account.filters;
        let scope = if f.whitelist_mode() {
            format!("whitelist, {} chat(s)", f.chat_ids.len())
        } else {
            let scopes = [&f.global, &f.private, &f.groups, &f.channels];
            let types = kinds(&f.chat_types);
            format!(
                "type-based ({}), +{} include / -{} exclude",
                if types.is_empty() { "no types" } else { &types },
                scopes.iter().map(|s| s.include_ids.len()).sum::<usize>(),
                scopes.iter().map(|s| s.exclude_ids.len()).sum::<usize>(),
            )
        };
        lines.push(format!(
            "Capture scope [account {}]: {scope}",
            account.index
        ));
    }
    lines
}
