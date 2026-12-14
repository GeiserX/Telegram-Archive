// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::sync::Mutex;

/// Records the teardown calls. Account 2 fails to start, and the listener of
/// account `dies`, if any, reports Dead so the wait ends without a signal.
#[derive(Default)]
struct Recorder {
    calls: Mutex<Vec<String>>,
    dies: Option<usize>,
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
    async fn start_listener(&self, _: Account) -> JobResult {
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
        Ok(())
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
    listen(&jobs, [1, 2, 3], async {}).await.unwrap();
    assert_eq!(jobs.calls(), TORN_DOWN);
}

#[tokio::test]
async fn a_listener_exit_shuts_down_every_started_client() {
    let jobs = Recorder {
        dies: Some(3),
        ..Default::default()
    };
    listen(&jobs, [1, 2, 3], std::future::pending())
        .await
        .unwrap();
    assert_eq!(jobs.calls(), TORN_DOWN);
}
