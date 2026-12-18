// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::sync::Mutex;

/// Records the teardown calls. Account 2 fails to start, and the listener of
/// account `dies`, if any, reports Dead so the wait ends without a signal.
/// The listener of account `hangs` never finishes starting, and account
/// `sticks` fails to disconnect.
#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<String>>,
    dies: Option<usize>,
    hangs: Option<usize>,
    sticks: Option<usize>,
}

impl Recorder {
    fn log(&self, call: &str, index: usize) {
        self.calls.lock().unwrap().push(format!("{call} {index}"));
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl BackupJobs for Recorder {
    fn event(&self, _: Event) {}
    async fn heartbeat(&self, _: i64) -> JobResult {
        unreachable!()
    }
    fn connection(&self, _: usize) -> Connection {
        unreachable!()
    }
    async fn connect(&self, index: usize) -> JobResult {
        if index == 2 { Err(JobError) } else { Ok(()) }
    }
    async fn ensure_connected(&self, _: usize) -> JobResult {
        unreachable!()
    }
    async fn resolve_row(&self, index: usize) -> JobResult<i64> {
        Ok(index as i64 + 100)
    }
    async fn backup(&self, _: Account) -> JobResult {
        unreachable!()
    }
    async fn fill_gaps(&self, _: Account) -> JobResult<u64> {
        unreachable!()
    }
    fn listener(&self, index: usize) -> Listener {
        if self.dies == Some(index) {
            Listener::Dead
        } else {
            Listener::Running
        }
    }
    async fn attach(&self, _: Account) -> JobResult {
        Ok(())
    }
    async fn start_listener(&self, account: Account) -> JobResult {
        if self.hangs == Some(account.index) {
            std::future::pending::<()>().await;
        }
        Ok(())
    }
    async fn reload_tracked_chats(&self, _: Account) -> JobResult {
        unreachable!()
    }
    async fn close_listener(&self, index: usize) -> JobResult {
        self.log("close_listener", index);
        Ok(())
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
        self.log("disconnect", index);
        if self.sticks == Some(index) {
            Err(JobError)
        } else {
            Ok(())
        }
    }
}

const TORN_DOWN: [&str; 6] = [
    "close_listener 2",
    "disconnect 2",
    "close_listener 1",
    "disconnect 1",
    "close_listener 3",
    "disconnect 3",
];

#[tokio::test]
async fn a_stop_signal_shuts_down_every_started_client() {
    let jobs = Recorder::default();
    listen(&jobs, [1, 2, 3], async {}, &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(jobs.calls(), TORN_DOWN);
}

#[tokio::test]
async fn a_listener_exit_shuts_down_every_started_client() {
    let jobs = Recorder {
        dies: Some(3),
        ..Default::default()
    };
    listen(&jobs, [1, 2, 3], std::future::pending(), &mut Vec::new())
        .await
        .unwrap();
    assert_eq!(jobs.calls(), TORN_DOWN);
}

/// The signal is ready before the run starts and the third start never ends,
/// so only a stop that is watched during startup can return at all.
#[tokio::test]
async fn a_stop_during_startup_shuts_down_every_started_client() {
    let jobs = Recorder {
        hangs: Some(3),
        ..Default::default()
    };
    let mut err = Vec::new();
    let run = listen(&jobs, [1, 2, 3], async {}, &mut err);
    tokio::time::timeout(std::time::Duration::from_secs(10), run)
        .await
        .expect("the stop signal ends a start in progress")
        .unwrap();
    assert_eq!(
        jobs.calls(),
        [
            "close_listener 2",
            "disconnect 2",
            "close_listener 3",
            "disconnect 3",
            "close_listener 1",
            "disconnect 1",
        ]
    );
}

#[tokio::test]
async fn a_failed_shutdown_after_a_failed_start_fails_the_run() {
    let jobs = Recorder {
        sticks: Some(2),
        ..Default::default()
    };
    let mut err = Vec::new();
    let result = listen(&jobs, [1, 2, 3], async {}, &mut err).await;
    assert!(matches!(result, Err(Failure::Reported)), "{result:?}");
    assert_eq!(
        String::from_utf8(err).unwrap(),
        "Account 2: listener failed to start.\nAccount 2: shutdown failed.\n"
    );
    assert_eq!(jobs.calls(), TORN_DOWN);
}

#[cfg(unix)]
const CHILD: &str = "TA_STANDALONE_CLOSED_STDERR_CHILD";

/// A closed stderr makes printing panic. The run reports to stderr after a
/// failed start, and must still shut down every client it started. The child
/// waits until its stderr has no reader before it runs.
#[cfg(unix)]
#[test]
fn a_closed_stderr_still_shuts_down_every_started_client() {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    if std::env::var_os(CHILD).is_some() {
        std::io::stdin().read_exact(&mut [0]).unwrap();
        let jobs = Recorder::default();
        let run = std::panic::AssertUnwindSafe(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap()
                .block_on(listen(&jobs, [1, 2, 3], async {}, &mut std::io::stderr()))
        });
        let _ = std::panic::catch_unwind(run);
        println!("calls {:?}", jobs.calls());
        return;
    }
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "runtime::standalone_tests::a_closed_stderr_still_shuts_down_every_started_client",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stderr.take());
    child.stdin.take().unwrap().write_all(&[1]).unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&format!("calls {TORN_DOWN:?}")), "{stdout}");
}
