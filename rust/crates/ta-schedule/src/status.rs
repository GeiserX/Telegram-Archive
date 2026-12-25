//! Shared viewer snapshot and CLI health checks. No raw update data is returned.
use crate::cron::{Cron, CronError, Zone};
use async_trait::async_trait;
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, Utc};
use serde::Serialize;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Status {
    pub backup: Backup,
    pub stats_calculated_at: Option<String>,
    pub listeners: Vec<ListenerState>,
    pub media: Media,
    pub database: Database,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Backup {
    pub last_run: Option<String>,
    pub in_progress: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ListenerState {
    pub account_id: i64,
    pub active: bool,
    pub active_since: Option<String>,
    pub last_update_at: Option<String>,
    pub deletions_blocked: Option<u64>,
    pub last_rate_limit_at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Media {
    pub downloaded: u64,
    pub pending: u64,
    pub exhausted: u64,
    pub skipped: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Database {
    pub backend: Backend,
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Sqlite,
    PostgreSql,
}

/// The storage adapter owns the aggregate media query. Exclude metadata-only
/// rows and split retries at max_attempts after excluding skipped rows.
#[async_trait]
pub trait StatusSource: Sync {
    type Error;
    /// Read all backup health fields from one query or transaction snapshot.
    async fn backup_snapshot(&self) -> Result<(Backup, Option<String>), Self::Error>;
    async fn metadata(&self, key: &str) -> Result<Option<String>, Self::Error>;
    async fn account_ids(&self) -> Result<Vec<i64>, Self::Error>;
    async fn media(&self, max_attempts: i64) -> Result<Media, Self::Error>;
    /// A failed size probe returns size_bytes = None.
    async fn database(&self) -> Database;
}

pub async fn collect_status<S: StatusSource>(
    db: &S,
    max_attempts: i64,
    now: DateTime<Utc>,
) -> Result<Status, S::Error> {
    let (backup, stats_calculated_at) = db.backup_snapshot().await?;
    Ok(Status {
        backup,
        stats_calculated_at,
        listeners: listener_states(db, None, now).await?,
        media: db.media(max_attempts).await?,
        database: db.database().await,
    })
}

pub async fn listener_states<S: StatusSource>(
    db: &S,
    accounts: Option<&[i64]>,
    now: DateTime<Utc>,
) -> Result<Vec<ListenerState>, S::Error> {
    let ids = match accounts {
        Some(ids) => ids.to_vec(),
        None => {
            let mut ids = db.account_ids().await.unwrap_or_else(|_| vec![1]);
            ids.sort_unstable();
            ids
        }
    };
    let mut states = Vec::with_capacity(ids.len());
    for account_id in ids {
        let read = async |name: &str| {
            let key = if account_id == 1 {
                name.to_owned()
            } else {
                format!("{name}_account_{account_id}")
            };
            Ok::<_, S::Error>(db.metadata(&key).await?.filter(|s| !s.is_empty()))
        };
        let active_since = read("listener_active_since").await?;
        let heartbeat = read("listener_heartbeat").await?;
        states.push(ListenerState {
            account_id,
            active: listener_is_running(active_since.as_deref(), heartbeat.as_deref(), now),
            active_since,
            last_update_at: read("listener_last_update").await?,
            deletions_blocked: read("listener_deletions_blocked")
                .await?
                .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse().ok()),
            last_rate_limit_at: read("listener_last_rate_limit").await?,
        });
    }
    Ok(states)
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum HealthError {
    #[error(transparent)]
    Schedule(#[from] CronError),
    #[error("Invalid stored timestamp")]
    Timestamp,
}

/// Accept stored naive UTC, Z and explicit offsets.
pub fn parse_utc(value: &str) -> Result<DateTime<Utc>, HealthError> {
    if let Ok(t) = DateTime::parse_from_rfc3339(value) {
        return Ok(t.to_utc());
    }
    for pattern in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(t) = NaiveDateTime::parse_from_str(value, pattern) {
            return Ok(t.and_utc());
        }
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .ok()
        .and_then(|d| d.and_hms_opt(0, 0, 0))
        .map(|t| t.and_utc())
        .ok_or(HealthError::Timestamp)
}

pub const LISTENER_HEARTBEAT_MAX_AGE: Duration = Duration::minutes(3);

pub fn listener_is_running(
    since: Option<&str>,
    heartbeat: Option<&str>,
    now: DateTime<Utc>,
) -> bool {
    since.is_some_and(|s| !s.is_empty())
        && heartbeat
            .and_then(|s| parse_utc(s).ok())
            .is_some_and(|beat| now - beat <= LISTENER_HEARTBEAT_MAX_AGE)
}

/// Docker probes the scheduler file's mtime with a strict age threshold.
pub fn heartbeat_fresh(
    modified: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
    max_age: Duration,
) -> bool {
    modified.is_some_and(|t| t <= now && now - t < max_age)
}

/// Use file metadata so a stale file with plausible contents cannot pass.
pub fn heartbeat_file_fresh(
    path: impl AsRef<std::path::Path>,
    now: DateTime<Utc>,
    max_age: Duration,
) -> bool {
    let modified = std::fs::metadata(path)
        .ok()
        .filter(|m| m.is_file())
        .and_then(|m| m.modified().ok())
        .map(DateTime::from);
    heartbeat_fresh(modified, now, max_age)
}

pub fn health_problems(
    status: &Status,
    schedule: &str,
    now: DateTime<Utc>,
    zone: impl Into<Zone>,
    listener_accounts: usize,
) -> Result<Vec<String>, HealthError> {
    let trigger = Cron::parse(schedule, zone)?;
    let Some(start) = &status.backup.last_run else {
        return Ok(vec!["no backup has run yet".into()]);
    };
    let last_run = parse_utc(start)?;
    let mut problems = Vec::new();
    if !status.backup.in_progress
        && status
            .stats_calculated_at
            .as_deref()
            .map(parse_utc)
            .transpose()?
            .is_none_or(|t| t < last_run)
    {
        problems.push(format!("the last backup, started {start}, did not finish"));
    }
    if let Some(expected) = trigger
        .previous_fire_times(now, 2)
        .first()
        .filter(|&&t| last_run < t)
    {
        problems.push(format!(
            "no backup has started since the run SCHEDULE ({schedule}) expected at {}",
            expected.to_rfc3339()
        ));
    }
    let active = status.listeners.iter().filter(|s| s.active).count();
    let missing = listener_accounts.saturating_sub(active);
    if missing > 0 {
        if status.listeners.len() - active == missing {
            for s in status.listeners.iter().filter(|s| !s.active) {
                problems.push(format!(
                    "the listener of account {} is not running",
                    s.account_id
                ));
            }
        } else {
            problems.push(format!(
                "{missing} of {listener_accounts} configured account(s) have no running listener"
            ));
        }
    }
    Ok(problems)
}

#[derive(Debug, Serialize)]
pub struct Report<'a> {
    #[serde(flatten)]
    status: &'a Status,
    healthy: bool,
    problems: &'a [String],
}

impl<'a> Report<'a> {
    pub fn new(status: &'a Status, problems: &'a [String]) -> Self {
        Self {
            status,
            healthy: problems.is_empty(),
            problems,
        }
    }
    pub fn exit_code(&self) -> u8 {
        u8::from(!self.healthy)
    }
}

fn format_bytes(size: Option<u64>) -> String {
    let Some(size) = size else {
        return "size unknown".into();
    };
    let mut n = size as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if n < 1024.0 {
            return format!("{n:.1} {unit}");
        }
        n /= 1024.0;
    }
    format!("{n:.1} TB")
}

pub fn format_status(status: &Status, problems: &[String]) -> String {
    let verdict = if problems.is_empty() {
        "healthy"
    } else {
        "UNHEALTHY"
    };
    let running = if status.backup.in_progress {
        " (running now)"
    } else {
        ""
    };
    let shown = |value: &Option<String>| {
        value
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("never")
            .to_owned()
    };
    let mut lines = vec![
        format!("Archive status: {verdict}"),
        format!(
            "  Last backup started:  {}{running}",
            shown(&status.backup.last_run)
        ),
        format!(
            "  Statistics updated:   {}",
            shown(&status.stats_calculated_at)
        ),
    ];
    for listener in &status.listeners {
        let state = if listener.active {
            format!("active since {}", shown(&listener.active_since))
        } else {
            "not running".into()
        };
        lines.push(format!(
            "  Listener, account {}: {state}",
            listener.account_id
        ));
    }
    let m = &status.media;
    lines.push(format!(
        "  Media rows:           {} downloaded, {} pending, {} exhausted, {} skipped",
        m.downloaded, m.pending, m.exhausted, m.skipped
    ));
    let backend = match status.database.backend {
        Backend::Sqlite => "sqlite",
        Backend::PostgreSql => "postgresql",
    };
    lines.push(format!(
        "  Database:             {backend}, {}",
        format_bytes(status.database.size_bytes)
    ));
    if !problems.is_empty() {
        lines.push("Problems:".into());
        lines.extend(problems.iter().map(|p| format!("  - {p}")));
    }
    lines.join("\n")
}
