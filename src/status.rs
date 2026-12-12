//! CLI reporting: stats, health status, chat list.
//!
//! The output formats match `telegram_archive/export_backup.py` and
//! `telegram_archive/status.py` byte for byte; `rust/app-cases` holds the
//! recorded originals.

use crate::error::Result;
use chrono::{Duration, Local, NaiveDateTime, Utc};
use croner::Cron;
use serde_json::Value;
use std::str::FromStr;

use crate::config::Config;
use crate::db::{Bind, Database};

const METADATA_ONLY_MEDIA_TYPES: &[&str] = &[
    "contact",
    "geo",
    "poll",
    "venue",
    "dice",
    "invoice",
    "story",
    "giveaway",
    "giveaway_results",
    "geo_live",
    "game",
    "unsupported",
];

async fn metadata(db: &Database, key: &str) -> Result<Option<String>> {
    Ok(db
        .fetch_one(
            "SELECT value FROM metadata WHERE key = ?",
            &[Bind::text(key)],
        )
        .await?
        .and_then(|row| {
            row.get("value")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .filter(|value| !value.is_empty()))
}

fn format_size(size: Option<i64>) -> String {
    let Some(size) = size else {
        return "size unknown".to_string();
    };
    let mut value = size as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if value < 1024.0 {
            return format!("{value:.1} {unit}");
        }
        value /= 1024.0;
    }
    format!("{value:.1} TB")
}

pub async fn run_stats(_cfg: Config) -> Result<()> {
    let db = Database::connect().await?;
    db.init_schema().await?;

    let stats = metadata(&db, "cached_stats")
        .await?
        .and_then(|value| serde_json::from_str::<Value>(&value).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let chats = stats.get("chats").and_then(Value::as_i64).unwrap_or(0);
    let messages = stats.get("messages").and_then(Value::as_i64).unwrap_or(0);
    let media = stats
        .get("media_files")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let size = stats
        .get("total_size_mb")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    println!("\n{}", "=".repeat(60));
    println!("Backup Statistics");
    println!("{}", "=".repeat(60));
    println!("Total chats:        {chats}");
    println!("Total messages:     {messages}");
    println!("Media files:        {media}");
    println!("Total storage:      {size} MB");
    println!("{}", "=".repeat(60));
    println!();

    db.close().await;
    Ok(())
}

pub async fn run_list_chats(_cfg: Config, json: bool) -> Result<()> {
    let db = Database::connect().await?;
    db.init_schema().await?;
    let rows = db
        .fetch_all(
            "SELECT * FROM (
               SELECT c.id, c.account_id, c.ref, c.type, c.title, c.first_name, c.last_name, c.username, c.updated_at,
                      (SELECT max(m.date) FROM messages m WHERE m.chat_id = c.id AND m.account_id = c.account_id) AS last_message_date
               FROM chats c
             ) ordered
             ORDER BY CASE WHEN last_message_date IS NULL THEN 1 ELSE 0 END,
                      last_message_date DESC, id DESC, account_id DESC",
            &[],
        )
        .await?;

    if json {
        for row in &rows {
            println!("{row}");
        }
        return Ok(());
    }

    println!("\n{}", "=".repeat(80));
    println!("Backed Up Chats");
    println!("{}", "=".repeat(80));
    println!(
        "{:<15} {:<10} {:<40} {:<20}",
        "ID", "Type", "Name", "Last Updated"
    );
    println!("{}", "-".repeat(80));
    for chat in &rows {
        let id = chat.get("id").and_then(Value::as_i64).unwrap_or(0);
        let kind = chat
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let title = chat.get("title").and_then(Value::as_str).unwrap_or("");
        let name = if title.is_empty() {
            let first = chat.get("first_name").and_then(Value::as_str).unwrap_or("");
            let last = chat.get("last_name").and_then(Value::as_str).unwrap_or("");
            format!("{first} {last}").trim().to_string()
        } else {
            title.to_string()
        };
        let updated = chat
            .get("updated_at")
            .and_then(Value::as_str)
            .map(|value| value.chars().take(19).collect::<String>())
            .unwrap_or_else(|| "N/A".to_string());
        println!("{id:<15} {kind:<10} {name:<40} {updated:<20}");
    }
    println!("{}", "=".repeat(80));
    println!("Total: {} chats", rows.len());
    println!();
    db.close().await;
    Ok(())
}

struct ListenerState {
    account_id: i64,
    active: bool,
    active_since: Option<String>,
    last_update_at: Option<String>,
    deletions_blocked: Option<i64>,
    last_rate_limit_at: Option<String>,
}

async fn listener_states(db: &Database, account_ids: &[i64]) -> Result<Vec<ListenerState>> {
    let now = chrono::Utc::now();
    let mut out = Vec::with_capacity(account_ids.len());
    for account_id in account_ids {
        let key = |base: &str| {
            if *account_id == crate::util::ACCOUNT_ID {
                base.to_string()
            } else {
                format!("{base}_account_{account_id}")
            }
        };
        let since = metadata(db, &key("listener_active_since"))
            .await?
            .filter(|value| !value.is_empty());
        let heartbeat = metadata(db, &key("listener_heartbeat"))
            .await?
            .filter(|value| !value.is_empty());
        let active = match (since.as_deref(), heartbeat.as_deref()) {
            (Some(_), Some(beat)) => crate::util::parse_naive(beat)
                .map(|beat| {
                    let beat = beat.and_utc();
                    beat >= now - chrono::Duration::minutes(3)
                })
                .unwrap_or(false),
            _ => false,
        };
        let last_update = metadata(db, &key("listener_last_update"))
            .await?
            .filter(|value| !value.is_empty());
        let blocked = metadata(db, &key("listener_deletions_blocked"))
            .await?
            .and_then(|value| value.parse::<i64>().ok());
        let rate_limit = metadata(db, &key("listener_last_rate_limit"))
            .await?
            .filter(|value| !value.is_empty());
        out.push(ListenerState {
            account_id: *account_id,
            active,
            active_since: since,
            last_update_at: last_update,
            deletions_blocked: blocked,
            last_rate_limit_at: rate_limit,
        });
    }
    Ok(out)
}

async fn media_counts(db: &Database, max_attempts: i64) -> Result<serde_json::Value> {
    let placeholders = METADATA_ONLY_MEDIA_TYPES
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(",");
    let mut binds: Vec<Bind> = Vec::new();
    binds.push(Bind::I64(max_attempts));
    binds.extend(METADATA_ONLY_MEDIA_TYPES.iter().map(|v| Bind::text(*v)));
    binds.push(Bind::I64(max_attempts));
    binds.extend(METADATA_ONLY_MEDIA_TYPES.iter().map(|v| Bind::text(*v)));
    binds.extend(METADATA_ONLY_MEDIA_TYPES.iter().map(|v| Bind::text(*v)));
    let rows = db
        .fetch_all(
            &format!(
                "SELECT
                   sum(CASE WHEN downloaded = 1 THEN 1 ELSE 0 END) AS downloaded,
                   sum(CASE WHEN downloaded = 0 AND download_attempts < ? AND type NOT IN ({placeholders}) AND skip_reason IS NULL THEN 1 ELSE 0 END) AS pending,
                   sum(CASE WHEN downloaded = 0 AND download_attempts >= ? AND type NOT IN ({placeholders}) AND skip_reason IS NULL THEN 1 ELSE 0 END) AS exhausted,
                   sum(CASE WHEN downloaded = 0 AND skip_reason IS NOT NULL AND type NOT IN ({placeholders}) THEN 1 ELSE 0 END) AS skipped
                 FROM media",
            ),
            &binds,
        )
        .await?;
    let row = rows.first().cloned().unwrap_or(Value::Null);
    Ok(serde_json::json!({
        "downloaded": row.get("downloaded").and_then(Value::as_i64).unwrap_or(0),
        "pending": row.get("pending").and_then(Value::as_i64).unwrap_or(0),
        "exhausted": row.get("exhausted").and_then(Value::as_i64).unwrap_or(0),
        "skipped": row.get("skipped").and_then(Value::as_i64).unwrap_or(0),
    }))
}

async fn database_size(db: &Database) -> Option<i64> {
    if db.is_sqlite() {
        std::fs::metadata(crate::util::database_path())
            .ok()
            .map(|meta| meta.len() as i64)
    } else {
        db.scalar_i64("SELECT pg_database_size(current_database())", &[])
            .await
            .ok()
    }
}

/// The last two cron fires at or before `now`, oldest first, as Python's
/// `previous_fire_times` computes them: the first lookback window that holds
/// two fires wins.
fn previous_fire_times(cron: &Cron, now: chrono::DateTime<Local>) -> Vec<(NaiveDateTime, String)> {
    for window in [
        Duration::hours(1),
        Duration::days(1),
        Duration::days(32),
        Duration::days(3700),
    ] {
        let start = now - window;
        let mut fires: Vec<chrono::DateTime<Local>> = Vec::new();
        let mut fire = match cron.find_next_occurrence(&start, true) {
            Ok(fire) => fire,
            Err(_) => continue,
        };
        for _ in 0..1_000_000 {
            if fire > now {
                break;
            }
            let next = match cron.find_next_occurrence(&fire, false) {
                Ok(next) => next,
                Err(_) => {
                    fires.push(fire);
                    break;
                }
            };
            fires.push(fire);
            fire = next;
        }
        if fires.len() >= 2 {
            return fires
                .into_iter()
                .rev()
                .take(2)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .map(|fire| {
                    let utc = fire.with_timezone(&Utc);
                    (
                        utc.naive_utc(),
                        utc.to_rfc3339_opts(chrono::SecondsFormat::Secs, false),
                    )
                })
                .collect();
        }
    }
    Vec::new()
}

fn listener_problems(listeners: &[ListenerState], expected: usize) -> Vec<String> {
    let active = listeners.iter().filter(|listener| listener.active).count();
    let missing = expected.saturating_sub(active);
    if missing == 0 {
        return Vec::new();
    }
    let inactive: Vec<i64> = listeners
        .iter()
        .filter(|listener| !listener.active)
        .map(|listener| listener.account_id)
        .collect();
    if inactive.len() == missing {
        inactive
            .into_iter()
            .map(|account_id| format!("the listener of account {account_id} is not running"))
            .collect()
    } else {
        vec![format!(
            "{missing} of {expected} configured account(s) have no running listener"
        )]
    }
}

pub async fn run_status(cfg: Config, json: bool) -> Result<()> {
    let cron = Cron::from_str(&cfg.schedule).map_err(|error| {
        crate::error::Error::Other(anyhow::anyhow!(
            "Invalid SCHEDULE ({}): {error}. Expected format: 'minute hour day month day_of_week'",
            cfg.schedule
        ))
    })?;
    let db = Database::connect().await?;
    db.init_schema().await?;

    let last_run = metadata(&db, "last_backup_time").await?;
    let in_progress = metadata(&db, "backup_in_progress").await?.as_deref() == Some("1");
    let stats_at = metadata(&db, "stats_calculated_at").await?;
    let account_ids = db.account_ids().await?;
    let listeners = listener_states(&db, &account_ids).await?;
    let media = media_counts(&db, cfg.max_media_download_attempts).await?;
    let size = database_size(&db).await;

    // `status.py::health_problems`, in the same order and wording.
    let mut problems = Vec::new();
    let run_time = last_run.as_deref().and_then(crate::util::parse_naive);
    if run_time.is_none() {
        // Python returns here: with no backup ever started, schedule and
        // listener checks are not meaningful yet.
        problems.push("no backup has run yet".to_string());
    } else {
        if !in_progress {
            let stats_time = stats_at.as_deref().and_then(crate::util::parse_naive);
            if stats_time.is_none() || stats_time < run_time {
                problems.push(format!(
                    "the last backup, started {}, did not finish",
                    last_run.clone().unwrap_or_default()
                ));
            }
        }

        let fires = previous_fire_times(&cron, Local::now());
        if let (Some(run_time), Some(first)) = (run_time, fires.first()) {
            if run_time < first.0 {
                problems.push(format!(
                    "no backup has started since the run SCHEDULE ({}) expected at {}",
                    cfg.schedule, first.1
                ));
            }
        }

        let expected = if cfg.enable_listener {
            cfg.accounts.len()
        } else {
            0
        };
        problems.extend(listener_problems(&listeners, expected));
    }

    let unhealthy = !problems.is_empty();
    if json {
        let listeners_json: Vec<Value> = listeners
            .iter()
            .map(|listener| {
                serde_json::json!({
                    "account_id": listener.account_id,
                    "active": listener.active,
                    "active_since": listener.active_since,
                    "last_update_at": listener.last_update_at,
                    "deletions_blocked": listener.deletions_blocked,
                    "last_rate_limit_at": listener.last_rate_limit_at,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "backup": {"last_run": last_run, "in_progress": in_progress},
            "stats_calculated_at": stats_at,
            "listeners": listeners_json,
            "media": media,
            "database": {
                "backend": if db.is_sqlite() { "sqlite" } else { "postgresql" },
                "size_bytes": size,
            },
            "healthy": !unhealthy,
            "problems": problems.clone(),
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_default()
        );
    } else {
        println!(
            "Archive status: {}",
            if problems.is_empty() {
                "healthy"
            } else {
                "UNHEALTHY"
            }
        );
        println!(
            "  Last backup started:  {}{}",
            last_run.clone().unwrap_or_else(|| "never".to_string()),
            if in_progress { " (running now)" } else { "" }
        );
        println!(
            "  Statistics updated:   {}",
            stats_at.clone().unwrap_or_else(|| "never".to_string())
        );
        for listener in &listeners {
            let state = if listener.active {
                format!(
                    "active since {}",
                    listener.active_since.clone().unwrap_or_default()
                )
            } else {
                "not running".to_string()
            };
            println!("  Listener, account {}: {state}", listener.account_id);
        }
        println!(
            "  Media files:          {} downloaded, {} pending, {} exhausted, {} skipped",
            media.get("downloaded").and_then(Value::as_i64).unwrap_or(0),
            media.get("pending").and_then(Value::as_i64).unwrap_or(0),
            media.get("exhausted").and_then(Value::as_i64).unwrap_or(0),
            media.get("skipped").and_then(Value::as_i64).unwrap_or(0)
        );
        println!(
            "  Database:             {}, {}",
            if db.is_sqlite() {
                "sqlite"
            } else {
                "postgresql"
            },
            format_size(size)
        );
        if !problems.is_empty() {
            println!("Problems:");
            for problem in &problems {
                println!("  - {problem}");
            }
        }
    }

    db.close().await;
    if unhealthy {
        // Python returns exit code 1 without an error line on stderr.
        std::process::exit(1);
    }
    Ok(())
}
