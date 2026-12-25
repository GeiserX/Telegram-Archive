use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use ta_schedule::{Tz, status::*};

fn now() -> DateTime<Utc> {
    parse_utc("2026-01-15T07:30:00Z").unwrap()
}

#[derive(Default)]
struct Source {
    missing_table: bool,
    broken_key: bool,
    running: bool,
}

#[async_trait]
impl StatusSource for Source {
    type Error = ();
    async fn backup_snapshot(&self) -> Result<(Backup, Option<String>), ()> {
        Ok((
            Backup {
                last_run: Some("2026-01-15T06:00:00Z".into()),
                in_progress: self.running,
            },
            Some("2026-01-15T06:00:00".into()),
        ))
    }
    async fn metadata(&self, key: &str) -> Result<Option<String>, ()> {
        Ok(Some(
            match key {
                "last_backup_time" | "backup_in_progress" | "stats_calculated_at" => {
                    panic!("split health read")
                }
                "listener_active_since" => "2026-01-14T18:00:00",
                "listener_heartbeat" if self.broken_key => return Err(()),
                "listener_heartbeat" => "2026-01-15T07:26:59.999999",
                "listener_deletions_blocked" => "+4",
                "listener_last_update" => "",
                "listener_last_rate_limit" => "2026-01-14T19:00:00",
                "listener_active_since_account_4" => "2026-01-15T03:00:00",
                "listener_heartbeat_account_4" => "2026-01-15T08:27:00+01:00",
                "listener_last_update_account_4" => "2026-01-15T07:26:10",
                "listener_deletions_blocked_account_4" => "003",
                _ => return Ok(None),
            }
            .to_owned(),
        ))
    }
    async fn account_ids(&self) -> Result<Vec<i64>, ()> {
        if self.missing_table {
            Err(())
        } else {
            Ok(vec![4, 1])
        }
    }
    async fn media(&self, max_attempts: i64) -> Result<Media, ()> {
        assert_eq!(max_attempts, 7);
        Ok(Media {
            downloaded: 10,
            pending: 3,
            exhausted: 2,
            skipped: 1,
        })
    }
    async fn database(&self) -> Database {
        Database {
            backend: Backend::PostgreSql,
            size_bytes: Some(4096),
        }
    }
}

#[tokio::test]
async fn scoped_snapshot_and_cli_verdict() {
    let snapshot = collect_status(&Source::default(), 7, now()).await.unwrap();
    let mut expected = json!({
        "backup":{"last_run":"2026-01-15T06:00:00Z","in_progress":false},
        "stats_calculated_at":"2026-01-15T06:00:00",
        "listeners":[
            {"account_id":1,"active":false,"active_since":"2026-01-14T18:00:00",
             "last_update_at":null,"deletions_blocked":null,"last_rate_limit_at":"2026-01-14T19:00:00"},
            {"account_id":4,"active":true,"active_since":"2026-01-15T03:00:00",
             "last_update_at":"2026-01-15T07:26:10","deletions_blocked":3,"last_rate_limit_at":null}
        ],
        "media":{"downloaded":10,"pending":3,"exhausted":2,"skipped":1},
        "database":{"backend":"postgresql","size_bytes":4096}
    });
    assert_eq!(serde_json::to_value(&snapshot).unwrap(), expected);
    let problems = health_problems(&snapshot, "0 */6 * * *", now(), Tz::UTC, 2).unwrap();
    assert_eq!(problems, ["the listener of account 1 is not running"]);
    let report = Report::new(&snapshot, &problems);
    assert_eq!(report.exit_code(), 1);
    expected["healthy"] = json!(false);
    expected["problems"] = json!(problems);
    assert_eq!(serde_json::to_value(report).unwrap(), expected);
    assert_eq!(
        format_status(&snapshot, &problems),
        "Archive status: UNHEALTHY
  Last backup started:  2026-01-15T06:00:00Z
  Statistics updated:   2026-01-15T06:00:00
  Listener, account 1: not running
  Listener, account 4: active since 2026-01-15T03:00:00
  Media rows:           10 downloaded, 3 pending, 2 exhausted, 1 skipped
  Database:             postgresql, 4.0 KB
Problems:
  - the listener of account 1 is not running"
    );
}

#[tokio::test]
async fn only_enumeration_failure_falls_back() {
    let mut db = Source {
        missing_table: true,
        ..Default::default()
    };
    let states = listener_states(&db, None, now()).await.unwrap();
    assert_eq!(states.len(), 1);
    assert_eq!(states[0].account_id, 1);
    db.broken_key = true;
    assert!(collect_status(&db, 7, now()).await.is_err());
    let scoped = listener_states(&db, Some(&[4]), now()).await.unwrap();
    assert_eq!(scoped.len(), 1);
    assert!(scoped[0].active);
}

#[test]
fn heartbeat_boundaries() {
    let t = now();
    let limit = Duration::minutes(3);
    let beat = t - limit;
    let stamp = beat.to_rfc3339();
    assert!(listener_is_running(Some("started"), Some(&stamp), t));
    assert!(!heartbeat_fresh(Some(beat), t, limit));
    assert!(heartbeat_fresh(
        Some(beat + Duration::microseconds(1)),
        t,
        limit
    ));
    assert!(!heartbeat_fresh(None, t, limit));
    assert!(!heartbeat_fresh(
        Some(t + Duration::nanoseconds(1)),
        t,
        limit
    ));
    assert!(!listener_is_running(None, Some(&stamp), t));
    assert!(!listener_is_running(Some(""), Some(&stamp), t));
    for bad in [
        None,
        Some(""),
        Some("bad"),
        Some("2026-01-15T07:26:59.999999Z"),
    ] {
        assert!(!listener_is_running(Some("started"), bad, t));
    }
    for s in [
        "2026-01-15 07:30:00",
        "2026-01-15T07:30:00Z",
        "2026-01-15T05:30:00-02:00",
    ] {
        assert_eq!(parse_utc(s).unwrap(), t);
    }
}

#[tokio::test]
async fn schedule_first_then_start_then_stats_schedule_and_listener_shortfall() {
    let mut status = collect_status(&Source::default(), 7, now()).await.unwrap();
    let check = |s: &Status| health_problems(s, "0 */6 * * *", now(), Tz::UTC, 3).unwrap();
    status.backup.last_run = None;
    assert!(matches!(
        health_problems(&status, "bad", now(), Tz::UTC, 3),
        Err(HealthError::Schedule(_))
    ));
    assert_eq!(check(&status), ["no backup has run yet"]);
    status.backup.last_run = Some("2026-01-14T23:59:59Z".into());
    status.stats_calculated_at = None;
    let expected = [
        "the last backup, started 2026-01-14T23:59:59Z, did not finish",
        "no backup has started since the run SCHEDULE (0 */6 * * *) expected at 2026-01-15T00:00:00+00:00",
        "2 of 3 configured account(s) have no running listener",
    ];
    assert_eq!(check(&status), expected);
    status.stats_calculated_at = Some("2026-01-14T23:59:58Z".into());
    assert_eq!(check(&status), expected);
    status.stats_calculated_at = Some("invalid".into());
    assert_eq!(
        health_problems(&status, "0 * * * *", now(), Tz::UTC, 0),
        Err(HealthError::Timestamp)
    );
    status.backup.in_progress = true;
    assert_eq!(check(&status), expected[1..]);
    status.backup.last_run = Some("2026-01-15T00:00:00Z".into());
    assert_eq!(check(&status), expected[2..]);
    assert!(
        health_problems(&status, "0 */6 * * *", now(), Tz::UTC, 1)
            .unwrap()
            .is_empty()
    );
    status.database.size_bytes = None;
    status.database.backend = Backend::Sqlite;
    let text = format_status(&status, &[]);
    assert!(text.contains("(running now)"));
    assert!(text.ends_with("sqlite, size unknown"));
    assert_eq!(Report::new(&status, &[]).exit_code(), 0);
}

#[tokio::test]
async fn local_schedule_and_equal_statistics() {
    let mut s = collect_status(&Source::default(), 7, now()).await.unwrap();
    s.backup.last_run = Some("2026-01-14T01:30:00Z".into());
    s.stats_calculated_at = s.backup.last_run.clone();
    let problems = health_problems(&s, "0 3 * * *", now(), Tz::Europe__Madrid, 0).unwrap();
    assert_eq!(
        problems,
        [
            "no backup has started since the run SCHEDULE (0 3 * * *) expected at 2026-01-14T02:00:00+00:00"
        ]
    );
    assert!(
        health_problems(&s, "0 0 31 2 *", now(), Tz::UTC, 0)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn file_probe_uses_mtime_and_writer_truncates_old_contents() {
    use ta_schedule::runtime::write_heartbeat;
    let path = std::env::temp_dir().join(format!("ta-schedule-test-{}", std::process::id()));
    let file = std::fs::File::create_new(&path).unwrap();
    let limit = Duration::seconds(180);
    write_heartbeat(&path, 123456789).unwrap();
    write_heartbeat(&path, 42).unwrap();
    let stamp: DateTime<Utc> = file.metadata().unwrap().modified().unwrap().into();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "42");
    assert!(heartbeat_file_fresh(&path, stamp, limit));
    assert!(!heartbeat_file_fresh(&path, stamp + limit, limit));
    drop(file);
    std::fs::remove_file(&path).unwrap();
    assert!(!heartbeat_file_fresh(&path, stamp, limit));
}

#[tokio::test]
async fn historical_rows_do_not_identify_missing_configured_accounts() {
    let db = Source {
        running: true,
        ..Default::default()
    };
    let mut s = collect_status(&db, 7, now()).await.unwrap();
    assert!(s.backup.in_progress);
    s.listeners[1].active = false;
    assert_eq!(
        health_problems(&s, "0 3 * * *", now(), Tz::UTC, 1).unwrap(),
        ["1 of 1 configured account(s) have no running listener"]
    );
    assert!(
        health_problems(&s, "0 3 * * *", now(), Tz::UTC, 0)
            .unwrap()
            .is_empty()
    );
}
