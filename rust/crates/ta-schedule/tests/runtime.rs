use async_trait::async_trait;
use chrono::{DateTime, TimeDelta, Utc};
use std::{sync::Mutex, time::Duration};
use ta_schedule::{Tz, cron::Cron, runtime::*};
use tokio::time::{Instant, sleep};

fn epoch() -> DateTime<Utc> {
    "2026-01-01T00:00:00Z".parse().unwrap()
}

#[test]
fn cursor_coalesces_before_testing_grace_and_never_requeues_overlap() {
    let t = epoch();
    let daily = Cron::parse("0 0 * * *", Tz::UTC).unwrap();
    let mut timer = Timer::new(&daily, t);
    assert_eq!(timer.poll(t + TimeDelta::hours(1), false), Tick::Run(t));
    assert_eq!(
        timer.poll(t + TimeDelta::hours(25) + TimeDelta::microseconds(1), false),
        Tick::Misfire(t + TimeDelta::days(1))
    );
    let six = Cron::parse("0 */6 * * *", Tz::UTC).unwrap();
    let mut timer = Timer::new(&six, t);
    assert_eq!(
        timer.poll(t + TimeDelta::hours(19), false),
        Tick::Run(t + TimeDelta::hours(18))
    );
    // APScheduler 3.11.3 Job._get_run_times() returns four due ticks.
    // Its executor checks grace against only the last coalesced time.
    assert_eq!(
        Timer::new(&six, t).poll(t + TimeDelta::hours(19) + TimeDelta::microseconds(1), false),
        Tick::Misfire(t + TimeDelta::hours(18))
    );
    let tomorrow = t + TimeDelta::days(1);
    assert_eq!(timer.poll(tomorrow, true), Tick::Busy(tomorrow));
    assert_eq!(timer.poll(tomorrow, false), Tick::Waiting);
    assert_eq!(timer.poll(t, false), Tick::Waiting);
    assert_eq!(timer.next_fire(), Some(tomorrow + TimeDelta::hours(6)));
}

#[test]
fn timer_gate_and_server_backoff() {
    assert_eq!(drain_interval(false, true, 15), None);
    assert_eq!(drain_interval(true, false, 15), None);
    assert_eq!(drain_interval(true, true, -1), None);
    assert_eq!(drain_interval(true, true, 0), None);
    let base = drain_interval(true, true, 15).unwrap();
    assert_eq!(base, Duration::from_secs(900));
    let missing = DrainStats {
        failed: 1,
        ..Default::default()
    };
    assert_eq!(missing.outcome(), DrainOutcome::Idle);
    let refused = DrainStats {
        file_refusals: 1,
        ..missing
    };
    assert_eq!(refused.outcome(), DrainOutcome::Trouble);
    let progress = DrainStats {
        submitted: 1,
        ..refused
    };
    assert_eq!(progress.outcome(), DrainOutcome::Progress);
    assert_eq!(drain_wait(base, base, refused.outcome()), base * 2);
    assert_eq!(drain_wait(base, base * 2, missing.outcome()), base * 2);
    assert_eq!(drain_wait(base, base * 2, progress.outcome()), base);
    let day = Duration::from_secs(86400);
    assert_eq!(drain_wait(base, day, DrainOutcome::Trouble), day);
    assert_eq!(drain_wait(day * 2, day * 2, DrainOutcome::Trouble), day * 2);
}

#[derive(Default)]
struct State {
    events: Vec<String>,
    clients: [Connection; 3],
    running: [bool; 3],
    starts: [usize; 3],
    resolutions: usize,
    beats: usize,
}

#[derive(Default)]
struct Fake {
    state: Mutex<State>,
    offline_first: bool,
    long_backup: bool,
    failed_backup: bool,
    transient_db: bool,
    replace: bool,
    slow_connect: bool,
    failed_start: bool,
    dead: bool,
    fail_cleanup: bool,
    transient_drain: bool,
}
impl Fake {
    fn record(&self, s: String) {
        self.state.lock().unwrap().events.push(s);
    }
    fn events(&self) -> Vec<String> {
        self.state.lock().unwrap().events.clone()
    }
    fn scoped(&self, name: &str, a: Account) {
        assert_eq!(a.id, 100 - a.index as i64);
        self.record(format!("{name}{}", a.index));
    }
    async fn run(&self, n: usize, listener: bool, drain: bool, seconds: u64) -> JobResult {
        let start = Instant::now();
        let now =
            || epoch() + TimeDelta::from_std(start.elapsed()).unwrap() + TimeDelta::seconds(1);
        let settings = Settings {
            accounts: n.try_into().unwrap(),
            cron: Cron::parse("* * * * *", Tz::UTC).unwrap(),
            listener,
            fill_gaps: true,
            drain: drain_interval(drain, true, 1),
        };
        run_forever(self, &settings, now, sleep(Duration::from_secs(seconds))).await
    }
}

#[async_trait]
impl BackupJobs for Fake {
    fn event(&self, e: Event) {
        self.record(format!("{e:?}"));
    }
    async fn heartbeat(&self, t: i64) -> JobResult {
        let mut state = self.state.lock().unwrap();
        state
            .events
            .push(format!("beat{}", t - epoch().timestamp()));
        state.beats += 1;
        if state.beats == 1 {
            Err(JobError)
        } else {
            Ok(())
        }
    }
    fn connection(&self, i: usize) -> Connection {
        self.state.lock().unwrap().clients[i]
    }
    async fn connect(&self, i: usize) -> JobResult {
        self.record(format!("connect{i}"));
        if self.slow_connect {
            std::future::pending::<()>().await;
        }
        if self.offline_first && i == 1 {
            return Err(JobError);
        }
        self.state.lock().unwrap().clients[i] = Connection {
            generation: Some(1),
            connected: true,
            identified: true,
        };
        Ok(())
    }
    async fn ensure_connected(&self, i: usize) -> JobResult {
        self.record(format!("heal{i}"));
        if self.offline_first && i == 1 {
            return Err(JobError);
        }
        if self.replace && i == 1 {
            self.state.lock().unwrap().clients[i].generation = Some(2);
        }
        Ok(())
    }
    async fn resolve_row(&self, i: usize) -> JobResult<i64> {
        self.record(format!("resolve{i}"));
        let mut s = self.state.lock().unwrap();
        s.resolutions += 1;
        if self.transient_db && s.resolutions == 1 {
            return Err(JobError);
        }
        Ok(100 - i as i64)
    }
    async fn backup(&self, a: Account) -> JobResult {
        self.scoped("backup", a);
        if self.failed_backup && a.index == 1 {
            return Err(JobError);
        }
        if self.long_backup {
            sleep(Duration::from_secs(80)).await;
        }
        Ok(())
    }
    async fn fill_gaps(&self, a: Account) -> JobResult<u64> {
        self.scoped("gap", a);
        if a.index == 1 { Err(JobError) } else { Ok(3) }
    }
    fn listener(&self, i: usize) -> Listener {
        let s = self.state.lock().unwrap();
        if !s.running[i] {
            Listener::Absent
        } else if self.dead && i == 1 && s.starts[i] == 1 {
            Listener::Dead
        } else {
            Listener::Running
        }
    }
    async fn attach(&self, a: Account) -> JobResult {
        self.scoped("attach", a);
        Ok(())
    }
    async fn start_listener(&self, a: Account) -> JobResult {
        self.scoped("start", a);
        let mut s = self.state.lock().unwrap();
        s.starts[a.index] += 1;
        if self.failed_start && a.index == 1 && s.starts[a.index] == 1 {
            return Err(JobError);
        }
        s.running[a.index] = true;
        Ok(())
    }
    async fn reload_tracked_chats(&self, a: Account) -> JobResult {
        self.scoped("reload", a);
        Ok(())
    }
    async fn close_listener(&self, i: usize) -> JobResult {
        self.record(format!("close{i}"));
        self.state.lock().unwrap().running[i] = false;
        if self.fail_cleanup && i == 1 {
            Err(JobError)
        } else {
            Ok(())
        }
    }
    async fn open_drain(&self) -> JobResult {
        self.record("open drain".into());
        if self.transient_drain && count(&self.events(), "open drain") == 1 {
            return Err(JobError);
        }
        Ok(())
    }
    async fn drain_if_waiting(&self, a: Account) -> JobResult<DrainStats> {
        self.scoped("drain", a);
        Ok(if a.index == 1 {
            DrainStats {
                stalled: 1,
                ..Default::default()
            }
        } else {
            DrainStats {
                done: 1,
                ..Default::default()
            }
        })
    }
    async fn close_drain(&self) -> JobResult {
        self.record("close drain".into());
        if self.fail_cleanup {
            Err(JobError)
        } else {
            Ok(())
        }
    }
    async fn disconnect(&self, i: usize) -> JobResult {
        self.record(format!("disconnect{i}"));
        if self.fail_cleanup && i == 1 {
            Err(JobError)
        } else {
            Ok(())
        }
    }
}

fn count(events: &[String], s: &str) -> usize {
    events.iter().filter(|e| e.as_str() == s).count()
}
fn ordered(events: &[String], expected: &[&str]) {
    let mut it = events.iter();
    for s in expected {
        assert!(it.any(|e| e == s), "missing {s} in {events:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn sequential_shared_clients_retry_database_and_isolate_gap_failures() {
    let fake = Fake {
        transient_db: true,
        ..Default::default()
    };
    fake.run(2, true, false, 61).await.unwrap();
    let e = fake.events();
    ordered(
        &e,
        &[
            "beat1",
            "HeartbeatFailed",
            "connect1",
            "connect2",
            "resolve1",
            "ResolutionFailed(1)",
            "heal1",
            "resolve1",
            "resolve2",
            "attach1",
            "start1",
            "attach2",
            "heal2",
            "start2",
            "backup1",
            "gap1",
            "GapErrors(1)",
            "reload1",
            "backup2",
            "gap2",
            "GapErrors(2)",
            "reload2",
            "beat31",
            "heal1",
            "backup1",
            "heal2",
            "backup2",
            "close1",
            "close2",
            "disconnect1",
            "disconnect2",
        ],
    );
    assert_eq!(count(&e, "resolve1"), 2);
    assert_eq!(count(&e, "resolve2"), 1);
    assert_eq!(count(&e, "backup1"), 2);
    assert_eq!(count(&e, "start2"), 1);
}

#[tokio::test(start_paused = true)]
async fn failed_sweep_skips_gap_and_continues() {
    let fake = Fake {
        failed_backup: true,
        ..Default::default()
    };
    fake.run(2, false, false, 61).await.unwrap();
    let e = fake.events();
    ordered(
        &e,
        &[
            "backup1",
            "SweepFailed(1)",
            "backup2",
            "gap2",
            "backup1",
            "backup2",
        ],
    );
    assert_eq!(count(&e, "gap1"), 0);
    assert_eq!(count(&e, "attach1"), 0);
}

#[tokio::test(start_paused = true)]
async fn single_startup_failure_is_fatal_multi_skips_unresolved_drains() {
    let fake = Fake {
        offline_first: true,
        ..Default::default()
    };
    assert_eq!(fake.run(1, true, false, 1).await, Err(JobError));
    ordered(
        &fake.events(),
        &["connect1", "ConnectFailed(1)", "disconnect1"],
    );
    let multi = Fake {
        offline_first: true,
        ..Default::default()
    };
    multi.run(2, false, true, 61).await.unwrap();
    let e = multi.events();
    ordered(
        &e,
        &[
            "connect1",
            "connect2",
            "resolve2",
            "SweepFailed(1)",
            "backup2",
            "drain2",
        ],
    );
    assert_eq!(
        count(&e, "drain1") + count(&e, "backup1") + count(&e, "resolve1"),
        0
    );
}

#[tokio::test(start_paused = true)]
async fn watchdog_leaves_healthy_listener_alone_and_retries_failed_or_dead() {
    for dead in [false, true] {
        let fake = Fake {
            dead,
            failed_start: !dead,
            replace: true,
            ..Default::default()
        };
        fake.run(2, true, false, 8).await.unwrap();
        let e = fake.events();
        ordered(
            &e,
            &[
                "attach1", "heal1", "close1", "attach1", "start1", "start2", "backup2", "attach1",
                "heal1", "start1",
            ],
        );
        assert_eq!(count(&e, "start1"), 2);
        assert_eq!(count(&e, "start2"), 1);
        assert_eq!(count(&e, "close2"), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_during_watchdog_pause_closes_pending_handlers() {
    let fake = Fake {
        dead: true,
        ..Default::default()
    };
    fake.run(1, true, false, 3).await.unwrap();
    let e = fake.events();
    ordered(
        &e,
        &[
            "start1",
            "backup1",
            "close1",
            "attach1",
            "close1",
            "disconnect1",
        ],
    );
    assert_eq!(count(&e, "heal1"), 1);
}

#[tokio::test(start_paused = true)]
async fn heartbeat_during_connect_and_independent_teardown() {
    let fake = Fake {
        slow_connect: true,
        fail_cleanup: true,
        ..Default::default()
    };
    fake.run(2, true, true, 31).await.unwrap();
    ordered(
        &fake.events(),
        &[
            "beat1",
            "connect1",
            "beat31",
            "close drain",
            "CloseDrainFailed",
            "close1",
            "CloseListenerFailed(1)",
            "close2",
            "disconnect1",
            "DisconnectFailed(1)",
            "disconnect2",
        ],
    );
}

#[tokio::test(start_paused = true)]
async fn initial_and_scheduled_sweeps_consume_ticks_while_busy() {
    let fake = Fake {
        long_backup: true,
        ..Default::default()
    };
    fake.run(1, true, true, 190).await.unwrap();
    let e = fake.events();
    ordered(
        &e,
        &[
            "beat1",
            "backup1",
            "beat31",
            "drain1",
            "gap1",
            "heal1",
            "backup1",
            "drain1",
            "close drain",
            "close1",
            "disconnect1",
        ],
    );
    assert_eq!(e.iter().filter(|s| s.starts_with("Tick(Busy")).count(), 2);
    assert_eq!(count(&e, "backup1"), 2);
    assert_eq!(count(&e, "gap1"), 1);
    assert_eq!(count(&e, "drain1"), 2);
}

#[tokio::test(start_paused = true)]
async fn drain_progress_on_second_account_resets_server_backoff() {
    let fake = Fake::default();
    fake.run(2, false, true, 122).await.unwrap();
    ordered(
        &fake.events(),
        &["drain1", "drain2", "drain1", "drain2", "close drain"],
    );
}

#[tokio::test(start_paused = true)]
async fn failed_drain_open_retries_next_tick_and_reuses_adapter() {
    let fake = Fake {
        transient_drain: true,
        ..Default::default()
    };
    fake.run(2, false, true, 181).await.unwrap();
    let e = fake.events();
    ordered(
        &e,
        &[
            "open drain",
            "OpenDrainFailed",
            "open drain",
            "drain1",
            "drain2",
            "drain1",
            "drain2",
            "close drain",
        ],
    );
    assert_eq!(count(&e, "open drain"), 2);
    assert_eq!(count(&e, "drain1"), 2);
}
