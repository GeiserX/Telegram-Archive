// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::sync::Mutex;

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
