// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::{sync::Mutex, time::Duration};
use ta_schedule::runtime::Tick;

fn config(values: &[(&str, &str)]) -> Config {
    Config::from_map(values.iter().copied()).unwrap()
}

fn one_account() -> Config {
    config(&[
        ("TELEGRAM_API_ID", "1"),
        ("TELEGRAM_API_HASH", "example"),
        ("TELEGRAM_PHONE", "+10000000001"),
        ("SCHEDULE", "0 */6 * * *"),
        ("BACKUP_PATH", "/data/backups"),
        ("CHAT_TYPES", "private,groups"),
        ("GROUPS_INCLUDE_CHAT_IDS", "-7,-8"),
        ("GROUPS_EXCLUDE_CHAT_IDS", "-9"),
    ])
}

fn two_accounts() -> Config {
    config(&[
        ("TG_ACCOUNT_1_API_ID", "1"),
        ("TG_ACCOUNT_1_API_HASH", "example"),
        ("TG_ACCOUNT_1_PHONE_NUMBER", "+10000000001"),
        ("TG_ACCOUNT_2_API_ID", "2"),
        ("TG_ACCOUNT_2_API_HASH", "example"),
        ("TG_ACCOUNT_2_PHONE_NUMBER", "+10000000002"),
    ])
}

/// The lines of one call.
fn said(call: impl FnOnce()) -> Vec<String> {
    let log = ta_say::capture();
    call();
    log.take()
}

/// The scheduler's teardown as the jobs see it. Disconnecting account 1
/// fails, so the scheduler reports that before account 2's disconnect.
struct Recorder {
    report: report::Report,
    calls: Mutex<Vec<String>>,
}

impl Recorder {
    fn log(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
}

#[async_trait]
impl BackupJobs for Recorder {
    fn event(&self, event: Event) {
        self.report.event(&event, None);
        self.log(format!("{event:?}"));
    }
    async fn heartbeat(&self, _: i64) -> JobResult {
        Ok(())
    }
    fn connection(&self, _: usize) -> Connection {
        unreachable!()
    }
    async fn connect(&self, _: usize) -> JobResult {
        unreachable!()
    }
    async fn ensure_connected(&self, _: usize) -> JobResult {
        unreachable!()
    }
    async fn resolve_row(&self, _: usize) -> JobResult<i64> {
        unreachable!()
    }
    async fn backup(&self, _: Account) -> JobResult {
        unreachable!()
    }
    async fn fill_gaps(&self, _: Account) -> JobResult<u64> {
        unreachable!()
    }
    fn listener(&self, _: usize) -> Listener {
        unreachable!()
    }
    async fn attach(&self, _: Account) -> JobResult {
        unreachable!()
    }
    async fn start_listener(&self, _: Account) -> JobResult {
        unreachable!()
    }
    async fn reload_tracked_chats(&self, _: Account) -> JobResult {
        unreachable!()
    }
    async fn close_listener(&self, _: usize) -> JobResult {
        unreachable!()
    }
    async fn open_drain(&self) -> JobResult {
        unreachable!()
    }
    async fn drain_if_waiting(&self, _: Account) -> JobResult<DrainStats> {
        unreachable!()
    }
    async fn close_drain(&self) -> JobResult {
        unreachable!()
    }
    async fn disconnect(&self, index: usize) -> JobResult {
        self.log(format!("disconnect {index}"));
        if index == 1 { Err(JobError) } else { Ok(()) }
    }
}

const CHILD: &str = "TA_SCHEDULER_CLOSED_STDERR_CHILD";
const NAME: &str = "runtime::report_tests::a_closed_stderr_still_disconnects_every_account";

/// The scheduler stops at once, and its teardown reports a failed disconnect
/// to a stderr nobody reads. Every account must still be disconnected.
#[cfg(unix)]
#[test]
fn a_closed_stderr_still_disconnects_every_account() {
    use std::process::{Command, Stdio};
    if std::env::var_os(CHILD).is_some() {
        let jobs = Recorder {
            report: report::Report::new(&two_accounts()),
            calls: Mutex::default(),
        };
        let settings = Settings {
            cron: Cron::parse("0 0 1 1 *", "UTC".parse().unwrap()).unwrap(),
            accounts: NonZeroUsize::new(2).unwrap(),
            listener: false,
            fill_gaps: false,
            drain: None,
        };
        let run = std::panic::AssertUnwindSafe(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(runtime::run_forever(&jobs, &settings, Utc::now, async {}))
        });
        let _ = std::panic::catch_unwind(run);
        ta_say::out!("calls {:?}", jobs.calls.lock().unwrap()).unwrap();
        return;
    }
    let child = |stderr: Stdio| {
        Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .stdin(Stdio::null())
            .stderr(stderr)
            .output()
            .unwrap()
    };
    let torn_down = r#"calls ["disconnect 1", "DisconnectFailed(1)", "disconnect 2"]"#;
    // Control: with stderr open, the report is there.
    let open = child(Stdio::piped());
    assert!(
        String::from_utf8_lossy(&open.stderr).contains("[account 1] Disconnect failed"),
        "{open:?}"
    );
    assert!(
        String::from_utf8_lossy(&open.stdout).contains(torn_down),
        "{open:?}"
    );
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let closed = child(writer.into());
    assert!(
        String::from_utf8_lossy(&closed.stdout).contains(torn_down),
        "{closed:?}"
    );
}

/// The lines of a normal run, in the words of 9.16.0's scheduler.py.
#[test]
fn the_scheduler_logs_the_steps_of_a_run() {
    let report = report::Report::new(&one_account());
    for (step, expected) in [
        (
            Step::Connecting(1),
            &["INFO - telegram_archive.scheduler - Establishing shared Telegram connection..."][..],
        ),
        (
            Step::Connected(1),
            &["INFO - telegram_archive.scheduler - Shared connection established"],
        ),
        (
            Step::Started,
            &[
                "INFO - telegram_archive.scheduler - Backup scheduled with cron: 0 */6 * * *",
                "INFO - telegram_archive.scheduler - Scheduler started successfully",
            ],
        ),
        (
            Step::DrainEvery(Duration::from_secs(900)),
            &[
                "INFO - telegram_archive.scheduler - Transcription drain every 15 minutes (TRANSCRIPTION_DRAIN_INTERVAL_MINUTES)",
            ],
        ),
        (
            Step::DrainDelayed(Duration::from_secs(1800)),
            &[
                "INFO - telegram_archive.scheduler - Transcription timer: the drain ended on the server's side; next timer drain in 30 minutes",
            ],
        ),
        (
            Step::InitialBackup,
            &["INFO - telegram_archive.scheduler - Running initial backup on startup..."],
        ),
        (
            Step::InitialBackupDone(1),
            &["INFO - telegram_archive.scheduler - Initial backup completed"],
        ),
        (
            Step::GapFill {
                index: 1,
                initial: true,
            },
            &["INFO - telegram_archive.scheduler - Running initial gap-fill..."],
        ),
        (
            Step::GapFill {
                index: 1,
                initial: false,
            },
            &["INFO - telegram_archive.scheduler - Running post-backup gap-fill..."],
        ),
        (
            Step::BackupDone {
                failed: 0,
                gap_errors: false,
            },
            &["INFO - telegram_archive.scheduler - Scheduled backup completed successfully"],
        ),
        (
            Step::BackupDone {
                failed: 0,
                gap_errors: true,
            },
            &[
                "WARNING - telegram_archive.scheduler - Scheduled backup completed, but gap-fill had errors",
            ],
        ),
        // `Scheduled backup failed` is the line of this case.
        (
            Step::BackupDone {
                failed: 1,
                gap_errors: false,
            },
            &[],
        ),
        (
            Step::ListenerRetry(1),
            &[
                "WARNING - telegram_archive.scheduler - Listener task not running, attempting restart...",
            ],
        ),
        (
            Step::ListenerStarting(1),
            &["INFO - telegram_archive.scheduler - Starting real-time listener..."],
        ),
        (
            Step::ListenerStarted(1),
            &["INFO - telegram_archive.scheduler - Real-time listener started successfully"],
        ),
        (
            Step::ListenerStopping(1),
            &["INFO - telegram_archive.scheduler - Stopping real-time listener..."],
        ),
        (
            Step::ListenerStopped(1),
            &["INFO - telegram_archive.scheduler - Real-time listener stopped"],
        ),
        (
            Step::Shutdown,
            &[
                "INFO - telegram_archive.scheduler - Stopping scheduler...",
                "INFO - telegram_archive.scheduler - Scheduler stopped",
                "INFO - telegram_archive.scheduler - Shutdown requested; tearing down gracefully...",
            ],
        ),
    ] {
        assert_eq!(said(|| report.step(step)), expected, "{step:?}");
    }
    let report = report::Report::new(&two_accounts());
    assert_eq!(
        said(|| report.step(Step::Connecting(2))),
        [
            "INFO - telegram_archive.scheduler - [account 2] Establishing shared Telegram connection..."
        ]
    );
    assert_eq!(
        said(|| report.step(Step::BackupDone {
            failed: 1,
            gap_errors: true
        })),
        [
            "WARNING - telegram_archive.scheduler - Scheduled backup completed, but 1 account(s) failed"
        ]
    );
}

/// A failure gives its cause, not the name of an event.
#[test]
fn the_scheduler_logs_the_reason_of_a_failure() {
    let report = report::Report::new(&one_account());
    let due: chrono::DateTime<Utc> = "2026-01-02T03:00:00Z".parse().unwrap();
    let because = |event: Event, reason: &str| {
        let reason = (!reason.is_empty()).then(|| reason.to_owned());
        said(|| report.event(&event, reason))
    };
    assert_eq!(
        because(Event::Tick(Tick::Run(due)), ""),
        ["INFO - telegram_archive.scheduler - Scheduled backup starting..."]
    );
    assert_eq!(
        because(Event::Tick(Tick::Busy(due)), ""),
        [
            "WARNING - telegram_archive.scheduler - Skipping scheduled backup because another backup is already running"
        ]
    );
    assert_eq!(
        because(Event::Tick(Tick::Misfire(due)), ""),
        [
            "WARNING - telegram_archive.scheduler - Scheduled backup of 2026-01-02 03:00:00 UTC was missed and is not run now"
        ]
    );
    assert!(because(Event::Tick(Tick::Waiting), "").is_empty());
    assert_eq!(
        because(Event::SweepFailed(1), "archive operation failed"),
        ["ERROR - telegram_archive.scheduler - Scheduled backup failed: archive operation failed"]
    );
    assert_eq!(
        because(Event::SweepFailed(1), ""),
        ["ERROR - telegram_archive.scheduler - Scheduled backup failed: not connected to Telegram"]
    );
    assert_eq!(
        because(Event::ListenerFailed(1), "rate limited for 30 seconds"),
        [
            "ERROR - telegram_archive.scheduler - Failed to start listener: rate limited for 30 seconds"
        ]
    );
    assert_eq!(
        because(Event::ListenerFailed(1), ""),
        ["ERROR - telegram_archive.scheduler - Cannot start listener: not connected to Telegram"]
    );
    assert_eq!(
        because(Event::CloseListenerFailed(1), "it ended without an error"),
        [
            "ERROR - telegram_archive.scheduler - Listener task died with error: it ended without an error"
        ]
    );
    // `ListenerFailed` gave the cause already.
    assert!(because(Event::CloseListenerFailed(1), "").is_empty());
    assert_eq!(
        because(
            Event::ResolutionFailed(1),
            "archive database operation failed"
        ),
        [
            "WARNING - telegram_archive.scheduler - Could not resolve account rows yet: archive database operation failed"
        ]
    );
    assert_eq!(
        because(Event::HeartbeatFailed, ""),
        ["WARNING - telegram_archive.scheduler - Could not write heartbeat"]
    );
    for (event, line) in [
        (
            Event::ConnectFailed(1),
            "ERROR - telegram_archive.scheduler - Scheduler could not connect account 1.",
        ),
        (
            Event::OpenDrainFailed,
            "WARNING - telegram_archive.scheduler - Transcription drain: the transcription settings are not usable",
        ),
        (
            Event::DrainFailed(1),
            "WARNING - telegram_archive.scheduler - Transcription drain failed",
        ),
        (
            Event::CloseDrainFailed,
            "WARNING - telegram_archive.scheduler - Transcription drain teardown failed",
        ),
        (
            Event::DisconnectFailed(1),
            "WARNING - telegram_archive.scheduler - Disconnect failed",
        ),
    ] {
        assert_eq!(because(event, ""), [line]);
    }
    // The failure of the startup backup says so, until a tick runs one.
    said(|| report.step(Step::InitialBackup));
    assert_eq!(
        because(Event::SweepFailed(1), "archive operation failed"),
        ["ERROR - telegram_archive.scheduler - Initial backup failed: archive operation failed"]
    );
    because(Event::Tick(Tick::Run(due)), "");
    assert_eq!(
        because(Event::SweepFailed(1), "archive operation failed"),
        ["ERROR - telegram_archive.scheduler - Scheduled backup failed: archive operation failed"]
    );
    let report = report::Report::new(&two_accounts());
    assert_eq!(
        said(|| report.event(
            &Event::SweepFailed(2),
            Some("archive operation failed".into())
        )),
        ["ERROR - telegram_archive.scheduler - account 2 failed: archive operation failed"]
    );
}

/// The `listen` command has the listener's name and words.
#[test]
fn the_listen_command_logs_why_an_account_ended() {
    let report = report::Report::standalone(&one_account());
    let said = |event: Event, reason: Option<&str>| {
        said(|| report.event(&event, reason.map(str::to_owned)))
    };
    assert_eq!(
        said(Event::ListenerFailed(1), Some("not connected to Telegram")),
        ["ERROR - telegram_archive.listener - account 1 failed: not connected to Telegram"]
    );
    assert_eq!(
        said(
            Event::CloseListenerFailed(1),
            Some("archive operation failed")
        ),
        ["ERROR - telegram_archive.listener - account 1: Listener error: archive operation failed"]
    );
    assert!(said(Event::ListenerFailed(1), None).is_empty());
}

#[test]
fn a_gap_fill_with_errors_gives_the_count_or_the_cause() {
    let report = report::Report::new(&one_account());
    let failed = Err("archive operation failed".to_owned());
    assert!(said(|| report.gaps(1, &Ok((0, 5)))).is_empty());
    assert_eq!(
        said(|| report.gaps(1, &Ok((2, 5)))),
        [
            "WARNING - telegram_archive.scheduler - Gap-fill completed with 2 error(s) (5 messages recovered)"
        ]
    );
    assert_eq!(
        said(|| report.gaps(1, &failed)),
        ["ERROR - telegram_archive.scheduler - Gap-fill failed: archive operation failed"]
    );
    said(|| report.step(Step::InitialBackup));
    assert_eq!(
        said(|| report.gaps(1, &Ok((2, 5)))),
        ["WARNING - telegram_archive.scheduler - Initial gap-fill completed with 2 error(s)"]
    );
    assert_eq!(
        said(|| report.gaps(1, &failed)),
        ["ERROR - telegram_archive.scheduler - Initial gap-fill failed: archive operation failed"]
    );
}

/// 9.16.0 opens the log with the settings of the run. The chats are counted,
/// not named.
#[test]
fn the_scheduler_logs_its_settings_at_start() {
    let rule = "=".repeat(60);
    assert_eq!(
        report::start_lines(&one_account()),
        [
            &*rule,
            "Telegram Backup Automation",
            &rule,
            "Schedule: 0 */6 * * *",
            "Backup path: /data/backups",
            "Download media: True",
            "Chat types: private, groups",
            "Capture scope [account 1]: type-based (private, groups), +2 include / -1 exclude",
        ]
    );
    let only = config(&[
        ("TELEGRAM_API_ID", "1"),
        ("TELEGRAM_API_HASH", "example"),
        ("TELEGRAM_PHONE", "+10000000001"),
        ("CHAT_IDS", "-7,-8"),
        ("DOWNLOAD_MEDIA", "false"),
    ]);
    let lines = report::start_lines(&only);
    assert!(lines.contains(&"Download media: False".into()), "{lines:?}");
    assert_eq!(
        lines.last().unwrap(),
        "Capture scope [account 1]: whitelist, 2 chat(s)"
    );
}

#[test]
fn a_stop_signal_is_logged_by_its_number() {
    assert_eq!(
        said(|| signalled(15)),
        ["INFO - telegram_archive.scheduler - Received signal 15, shutting down gracefully..."]
    );
}

#[tokio::test]
async fn a_reconnect_is_logged_with_its_result() {
    let lost = "WARNING - telegram_archive.connection - Connection lost, reconnecting...";
    let back = "INFO - telegram_archive.connection - Reconnected";
    let log = ta_say::capture();
    reconnecting(true, async { Ok(()) }).await.unwrap();
    assert_eq!(log.take(), [lost, back]);
    reconnecting(false, async { Ok(()) }).await.unwrap();
    assert_eq!(log.take(), [back]);
    // The reason of a failed one is in the line of the job that needed it.
    assert!(reconnecting(true, async { Err(JobError) }).await.is_err());
    assert_eq!(log.take(), [lost]);
}

#[test]
fn a_failed_login_gives_its_cause_without_a_path_or_a_number() {
    let said = |error| login_failure(2, "TELEGRAM_PHONE", &error);
    assert_eq!(
        said(ta_telegram::Error::WrongAccount),
        "Authorization failed for account 2: the account that logged in does not belong to TELEGRAM_PHONE, so that login was discarded. Run the login again from the app logged in as TELEGRAM_PHONE, or correct TELEGRAM_PHONE if the number is written in a different form."
    );
    assert_eq!(
        said(ta_telegram::Error::File(
            std::io::ErrorKind::PermissionDenied.into()
        )),
        "Authorization failed for account 2: the session folder cannot be used (I/O error (PermissionDenied)). Check that it is writable."
    );
    assert_eq!(
        said(ta_telegram::Error::SessionCandidate {
            path: "/data/session/person".into(),
            source: Box::new(ta_telegram::Error::Store),
        }),
        "Authorization failed for account 2: the session file is not usable. Check settings and use a new session directory."
    );
}

/// A backup that fails says why itself, before the scheduler's own line.
#[tokio::test]
async fn a_failed_backup_logs_its_cause() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let env = Environment::from_map([("BACKUP_PATH", "unused")]);
    let cfg = one_account();
    let jobs = Jobs {
        db: &db,
        report: report::Report::new(&cfg),
        cfg: Arc::new(cfg),
        path: "",
        env: &env,
        drain: AsyncMutex::new(None),
        slots: vec![Slot::default()],
        starting: vec![Default::default()],
        retiring: vec![Default::default()],
    };
    tokio::time::pause();
    jobs.slot(1).defer(30);
    let log = ta_say::capture();
    let account = Account { index: 1, id: 1 };
    assert!(jobs.backup(account).await.is_err());
    assert_eq!(
        log.take(),
        [
            "ERROR - telegram_archive.telegram_backup - Backup failed: Telegram asked to wait, next attempt in 31 seconds"
        ]
    );
    // The gap-fill of the same account gives its own cause.
    assert!(jobs.fill_gaps(account).await.is_err());
    assert_eq!(
        log.take(),
        ["ERROR - telegram_archive.scheduler - Gap-fill failed: not connected to Telegram"]
    );
    // An account row that could not be read is the cause of what needs it.
    for (event, line) in [
        (Event::SweepFailed(1), "Scheduled backup failed"),
        (Event::ListenerFailed(1), "Failed to start listener"),
    ] {
        let _ = jobs.slot(1).fail(report::DATABASE);
        jobs.event(Event::ResolutionFailed(1));
        jobs.event(event);
        assert_eq!(
            log.take(),
            [
                "WARNING - telegram_archive.scheduler - Could not resolve account rows yet: archive database operation failed".to_owned(),
                format!("ERROR - telegram_archive.scheduler - {line}: archive database operation failed"),
            ]
        );
    }
    // The next failure without a cause does not repeat it.
    jobs.event(Event::SweepFailed(1));
    assert_eq!(
        log.take(),
        ["ERROR - telegram_archive.scheduler - Scheduled backup failed: not connected to Telegram"]
    );
}
