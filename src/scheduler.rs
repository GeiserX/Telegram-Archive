//! Backup scheduler (cron expression from SCHEDULE).
//!
//! Mirrors `telegram_archive/scheduler.py` in shape: an initial backup on
//! startup, the cron-driven full pass, an optional real-time listener, a daily
//! statistics/cleanup pass and a liveness heartbeat for the Docker health
//! check. Signals are handled gracefully: SIGINT/SIGTERM stop the loops and
//! let the listener stamp its clean stop in the metadata table.
//!
//! The real-time listener is `crate::telegram::listener::run`; it writes the
//! `listener_active_since` / `listener_heartbeat` metadata that `status`
//! reads, and is aborted if it does not stop within the shutdown grace period.

use anyhow::anyhow;
use chrono::{Duration, Local, Timelike, Utc};
use croner::Cron;
use serde_json::{Map, Value};
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::{Mutex, watch};

use crate::config::Config;
use crate::db::{Bind, Database};
use crate::error::Result;
use crate::util;

pub async fn run(cfg: Config) -> Result<()> {
    if let Err(error) = schedule_inner(cfg).await {
        tracing::error!("Scheduler failed: {error}");
        std::process::exit(1);
    }
    Ok(())
}

async fn schedule_inner(cfg: Config) -> anyhow::Result<()> {
    let cron = Cron::from_str(&cfg.schedule).map_err(|error| {
        anyhow!(
            "Invalid cron schedule format: {}. Expected format: 'minute hour day month day_of_week' ({error})",
            cfg.schedule
        )
    })?;

    tracing::info!("{}", "=".repeat(60));
    tracing::info!("Telegram Backup Automation");
    tracing::info!("{}", "=".repeat(60));
    tracing::info!("Schedule: {}", cfg.schedule);
    tracing::info!("Backup path: {}", cfg.backup_path.display());
    tracing::info!("Download media: {}", cfg.download_media);
    if cfg.enable_listener {
        tracing::info!(
            "Capture mode: real time; full pass on SCHEDULE ({})",
            cfg.schedule
        );
    } else {
        tracing::info!(
            "Capture mode: scheduled only (ENABLE_LISTENER=false); full pass on SCHEDULE ({})",
            cfg.schedule
        );
    }
    tracing::info!("{}", "=".repeat(60));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let signals = spawn_signal_handler(shutdown_tx.clone());
    let backup_lock = Arc::new(Mutex::new(()));

    // Liveness heartbeat: Python's `_heartbeat_loop` rewrites HEARTBEAT_FILE
    // every 30 s so scripts/healthcheck_backup.py can tell a dead archiver
    // from a busy one. First write immediately, then every 30 s.
    let heartbeat_task = tokio::spawn(heartbeat_loop(
        cfg.heartbeat_file.clone(),
        shutdown_rx.clone(),
    ));

    // Optional listener: the real update loop from the Telegram module.
    let listener_task = if cfg.enable_listener {
        let listener_cfg = cfg.clone();
        Some(tokio::spawn(async move {
            match crate::telegram::listener::run(listener_cfg).await {
                Ok(()) => tracing::info!("Real-time listener stopped"),
                Err(error) => tracing::error!("Real-time listener stopped: {error}"),
            }
        }))
    } else {
        None
    };

    // Daily statistics refresh + expired session cleanup.
    let maintenance_task = tokio::spawn(maintenance_loop(cfg.clone(), shutdown_rx.clone()));
    // Timer drain for transcription: Python's scheduler passes a realtime
    // notifier into `drain_if_waiting`; here the notifier is the database
    // itself (`crate::telegram::notify`), so transcript updates reach viewers.
    let transcription_task =
        tokio::spawn(transcription_drain_loop(cfg.clone(), shutdown_rx.clone()));
    // On-demand media requests: a short idle poll that only opens Telegram
    // when the shared queue has work and the `backup_lock` is free.
    let media_request_task = tokio::spawn(media_request_worker_loop(
        cfg.clone(),
        backup_lock.clone(),
        shutdown_rx.clone(),
    ));

    // Startup backup, cancellable by a signal.
    tracing::info!("Running initial backup on startup...");
    let mut initial = tokio::spawn(run_backup_job(cfg.clone(), backup_lock.clone()));
    let mut shutdown_for_initial = shutdown_rx.clone();
    tokio::select! {
        _ = shutdown_for_initial.changed() => {
            initial.abort();
            let _ = initial.await;
            tracing::info!("Initial backup interrupted by shutdown");
        }
        result = &mut initial => {
            match result {
                Ok(()) => tracing::info!("Initial backup completed"),
                Err(error) if error.is_cancelled() => tracing::info!("Initial backup cancelled"),
                Err(error) => tracing::error!("Initial backup task failed: {}", error),
            }
        }
    }

    let mut next = next_fire(&cron)?;
    tracing::info!("Next scheduled backup at {}", next);

    let mut shutdown = shutdown_rx.clone();
    loop {
        let wait = (next.with_timezone(&Utc) - Utc::now())
            .to_std()
            .unwrap_or_else(|_| std::time::Duration::from_secs(1));
        tokio::select! {
            _ = shutdown.changed() => {
                tracing::info!("Shutdown requested, stopping scheduler...");
                break;
            }
            _ = tokio::time::sleep(wait) => {
                tracing::info!("Scheduled backup starting...");
                run_backup_job(cfg.clone(), backup_lock.clone()).await;
                tracing::info!("Scheduled backup completed");
                match next_fire(&cron) {
                    Ok(fire) => {
                        next = fire;
                        tracing::info!("Next scheduled backup at {}", next);
                    }
                    Err(error) => {
                        tracing::error!("Could not compute the next SCHEDULE fire time: {error}");
                        break;
                    }
                }
            }
        }
    }

    // Teardown. The listener clears active_since itself; give each task a
    // short grace period so it finishes the metadata write.
    if let Some(mut task) = listener_task {
        if tokio::time::timeout(std::time::Duration::from_secs(5), &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }
    let mut maintenance = maintenance_task;
    if tokio::time::timeout(std::time::Duration::from_secs(5), &mut maintenance)
        .await
        .is_err()
    {
        maintenance.abort();
        let _ = maintenance.await;
    }
    let mut transcription = transcription_task;
    if tokio::time::timeout(std::time::Duration::from_secs(5), &mut transcription)
        .await
        .is_err()
    {
        transcription.abort();
        let _ = transcription.await;
    }
    let mut media_requests = media_request_task;
    if tokio::time::timeout(std::time::Duration::from_secs(5), &mut media_requests)
        .await
        .is_err()
    {
        media_requests.abort();
        let _ = media_requests.await;
    }
    let mut heartbeat = heartbeat_task;
    if tokio::time::timeout(std::time::Duration::from_secs(5), &mut heartbeat)
        .await
        .is_err()
    {
        heartbeat.abort();
        let _ = heartbeat.await;
    }
    signals.abort();
    let _ = signals.await;
    tracing::info!("Scheduler stopped");
    Ok(())
}

fn next_fire(cron: &Cron) -> anyhow::Result<chrono::DateTime<Local>> {
    cron.find_next_occurrence(&Local::now(), false)
        .map_err(|error| anyhow!("could not compute the next fire time: {error}"))
}

fn spawn_signal_handler(shutdown: watch::Sender<bool>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        tracing::info!("Received shutdown signal, shutting down gracefully...");
        let _ = shutdown.send(true);
    })
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Rewrite `HEARTBEAT_FILE` with the current epoch second every 30 s.
///
/// Mirrors Python's `_heartbeat_loop`: the content is `str(int(time.time()))`
/// with no trailing newline, and a failure is a warning, never fatal.
async fn heartbeat_loop(path: String, mut shutdown: watch::Receiver<bool>) {
    loop {
        match std::fs::write(&path, format!("{}", util::epoch_now() as i64)) {
            Ok(()) => {}
            Err(error) => tracing::warn!("Could not write heartbeat: {:?}", error.kind()),
        }
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {}
        }
    }
}

async fn run_backup_job(cfg: Config, lock: Arc<Mutex<()>>) {
    let Ok(_guard) = lock.try_lock() else {
        tracing::warn!("Skipping scheduled backup because another backup is already running");
        return;
    };
    if let Err(error) = crate::telegram::backup::run(cfg.clone()).await {
        // Type and message: the backup module owns the safe vocabulary.
        tracing::error!("Scheduled backup failed: {error}");
        return;
    }
    run_post_backup_gap_fill(&cfg).await;
}

/// How often the idle worker checks the shared request queue. The queue is a
/// single cheap database read; Telegram is only opened when it has work.
const MEDIA_REQUEST_WORKER_INTERVAL: std::time::Duration = std::time::Duration::from_secs(7);

/// Idle consumer for viewer `POST .../download` requests.
///
/// It must hold the same `backup_lock` as the initial/scheduled pass, because
/// one Telegram session may only have one client. While a pass is running the
/// lock is taken and this loop does nothing; that pass consumes the queue at
/// its batch boundaries and before the pending drain.
async fn media_request_worker_loop(
    cfg: Config,
    lock: Arc<Mutex<()>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut db: Option<Database> = None;
    loop {
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = tokio::time::sleep(MEDIA_REQUEST_WORKER_INTERVAL) => {}
        }
        if db.is_none() {
            match Database::connect().await {
                Ok(database) => {
                    if let Err(error) = database.init_schema().await {
                        tracing::warn!("Media request worker: schema init failed ({error})");
                        continue;
                    }
                    db = Some(database);
                }
                Err(error) => {
                    tracing::warn!("Media request worker: database not available ({error})");
                    continue;
                }
            }
        }
        let Some(database) = db.as_ref() else {
            continue;
        };
        match crate::media_requests::count_queued_all(database).await {
            Ok(0) | Err(_) => continue,
            Ok(_) => {}
        }
        let Ok(_guard) = lock.try_lock() else {
            continue;
        };
        match crate::telegram::backup::run_media_request_worker(&cfg, database).await {
            Ok(0) => {}
            Ok(count) => tracing::info!("Media request worker processed {count} request(s)"),
            Err(error) => tracing::warn!("Media request worker failed: {error}"),
        }
        if let Err(error) = crate::media_requests::prune_old_errors(database, 24 * 7).await {
            tracing::debug!("Media request worker: pruning old errors failed: {error}");
        }
    }
}

/// Python's `_sweep_account`/`_initial_backup` run gap-fill right after each
/// account's backup when FILL_GAPS is on. `run_fill_gaps` iterates every
/// active account and isolates per-account failures; the scheduler only logs
/// the aggregate error, so a failed gap-fill never aborts the loop.
async fn run_post_backup_gap_fill(cfg: &Config) {
    if !cfg.fill_gaps {
        return;
    }
    tracing::info!("Running post-backup gap-fill...");
    match crate::telegram::backup::run_fill_gaps(cfg.clone(), None, None).await {
        Ok(()) => {}
        Err(error) => tracing::error!("Post-backup gap-fill failed: {error}"),
    }
}

/// Longest wait the transcription drain backs off to after server trouble.
const TRANSCRIPTION_DRAIN_MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(86_400);

/// Python's `_drain_trouble`: a drain that ended on the server's side.
fn drain_trouble(stats: &crate::transcribe::DrainStats) -> bool {
    stats.stalled > 0
        || stats.unreachable > 0
        || stats.refused > 0
        || (stats.failed > 0 && stats.file_refusals > 0)
}

/// Every `TRANSCRIPTION_DRAIN_INTERVAL_MINUTES`, drain each account with work.
///
/// Mirrors Python's `_drain_loop`/`_drain_tick`: one database adapter for the
/// life of the process, one drain per account, and a doubling wait after a
/// tick that ended on the server's side (up to a day). The notifier is the
/// database itself, so each filled row reaches connected viewers.
async fn transcription_drain_loop(cfg: Config, mut shutdown: watch::Receiver<bool>) {
    let interval_minutes = cfg.transcription_drain_interval_minutes;
    if !cfg.transcription_enabled || cfg.transcription_url.is_empty() || interval_minutes <= 0 {
        return;
    }
    let interval = std::time::Duration::from_secs(interval_minutes as u64 * 60);
    let mut wait = interval;
    let mut db: Option<Database> = None;
    loop {
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = tokio::time::sleep(wait) => {}
        }
        if db.is_none() {
            match Database::connect().await {
                Ok(database) => db = Some(database),
                Err(error) => {
                    tracing::warn!("Transcription drain: database not available ({error})");
                    continue;
                }
            }
        }
        let Some(database) = db.as_ref() else {
            continue;
        };
        let account_ids = match database.account_ids().await {
            Ok(ids) => ids,
            Err(error) => {
                tracing::warn!("Transcription drain: could not list accounts ({error})");
                continue;
            }
        };
        let mut progress = false;
        let mut trouble = false;
        for account_id in account_ids {
            match crate::transcribe::drain_if_waiting(&cfg, database, account_id).await {
                Ok(Some(stats)) => {
                    if stats.done > 0 || stats.submitted > 0 {
                        progress = true;
                    } else if drain_trouble(&stats) {
                        trouble = true;
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    // Type and message only: the transcription module owns the
                    // safe vocabulary and logs no URL or media id.
                    tracing::warn!("Transcription drain failed: {error}");
                }
            }
        }
        wait = if progress {
            interval
        } else if trouble {
            (wait * 2).min(TRANSCRIPTION_DRAIN_MAX_WAIT.max(interval))
        } else {
            wait
        };
    }
}

async fn maintenance_loop(cfg: Config, mut shutdown: watch::Receiver<bool>) {
    // First pass shortly after startup: the viewer reads cached statistics.
    tokio::select! {
        _ = shutdown.changed() => return,
        _ = tokio::time::sleep(std::time::Duration::from_secs(15)) => {}
    }
    run_maintenance(&cfg).await;

    loop {
        let delay = until_next_stats_hour(&cfg);
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = tokio::time::sleep(delay) => {
                run_maintenance(&cfg).await;
            }
        }
    }
}

fn until_next_stats_hour(cfg: &Config) -> std::time::Duration {
    let now = Local::now();
    let hour = cfg.stats_calculation_hour.min(23);
    let today = now
        .with_hour(hour)
        .and_then(|time| time.with_minute(0))
        .and_then(|time| time.with_second(0))
        .and_then(|time| time.with_nanosecond(0));
    let fire = match today {
        Some(today) if today > now => today,
        _ => now + Duration::days(1),
    };
    (fire.with_timezone(&Utc) - Utc::now())
        .to_std()
        .unwrap_or_else(|_| std::time::Duration::from_secs(3600))
}

async fn run_maintenance(cfg: &Config) {
    let db = match Database::connect().await {
        Ok(db) => db,
        Err(error) => {
            tracing::warn!("Maintenance: database not available ({error})");
            return;
        }
    };
    if let Err(error) = db.init_schema().await {
        tracing::warn!("Maintenance: schema init failed ({error})");
        return;
    }
    if let Err(error) = refresh_statistics(&db).await {
        tracing::warn!("Maintenance: statistics refresh failed ({error})");
    }
    if let Err(error) = cleanup_sessions(&db, cfg.auth_session_days).await {
        tracing::warn!("Maintenance: session cleanup failed ({error})");
    }
}

async fn refresh_statistics(db: &Database) -> anyhow::Result<()> {
    let chat_count = db.scalar_i64("SELECT count(*) FROM chats", &[]).await?;
    let message_count = db.scalar_i64("SELECT count(*) FROM messages", &[]).await?;

    // `count(id)` (Python uses `func.count(Message.id)`) lets SQLite group in
    // primary-key order `(account_id, chat_id, id)` with the covering PK index;
    // `count(*)` instead made the planner scan `idx_messages_topic` and sort
    // through a temporary B-tree.
    let chat_rows = db
        .fetch_all(
            "SELECT account_id, chat_id, count(id) AS message_count FROM messages \
             GROUP BY account_id, chat_id ORDER BY account_id, chat_id",
            &[],
        )
        .await?;
    let mut chat_stats = Map::new();
    for row in chat_rows {
        let account_id = row.get("account_id").and_then(Value::as_i64).unwrap_or(1);
        let chat_id = row.get("chat_id").and_then(Value::as_i64).unwrap_or(0);
        let count = row
            .get("message_count")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        chat_stats.insert(format!("{account_id}:{chat_id}"), Value::from(count));
    }

    // One scan of `media` feeds both the archive-wide totals and the per-chat
    // maps, exactly like Python's `calculate_and_store_statistics`. The former
    // separate `count(*)` and `sum(file_size)` scans were two extra passes over
    // the same rows for values already present in this result.
    let media_rows = db
        .fetch_all(
            "SELECT account_id, chat_id, count(*) AS media_count, \
             COALESCE(sum(file_size), 0) AS media_bytes FROM media \
             WHERE downloaded = 1 GROUP BY account_id, chat_id ORDER BY account_id, chat_id",
            &[],
        )
        .await?;
    let mut media_counts = Map::new();
    let mut media_bytes = Map::new();
    let mut media_count = 0i64;
    let mut total_bytes = 0i64;
    for row in media_rows {
        let account_id = row.get("account_id").and_then(Value::as_i64).unwrap_or(1);
        let chat_id = row.get("chat_id").and_then(Value::as_i64).unwrap_or(0);
        let count = row.get("media_count").and_then(Value::as_i64).unwrap_or(0);
        let bytes = row.get("media_bytes").and_then(Value::as_i64).unwrap_or(0);
        media_count += count;
        total_bytes += bytes;
        media_counts.insert(format!("{account_id}:{chat_id}"), Value::from(count));
        media_bytes.insert(format!("{account_id}:{chat_id}"), Value::from(bytes));
    }
    let total_size_mb = ((total_bytes as f64 / (1024.0 * 1024.0) * 100.0).round()) / 100.0;

    let mut stats = Map::new();
    stats.insert("chats".to_string(), Value::from(chat_count));
    stats.insert("messages".to_string(), Value::from(message_count));
    stats.insert("media_files".to_string(), Value::from(media_count));
    stats.insert("total_size_mb".to_string(), Value::from(total_size_mb));
    stats.insert(
        "per_account_chat_message_counts".to_string(),
        Value::Object(chat_stats),
    );
    stats.insert(
        "per_account_chat_media_counts".to_string(),
        Value::Object(media_counts),
    );
    stats.insert(
        "per_account_chat_media_bytes".to_string(),
        Value::Object(media_bytes),
    );

    let serialized = serde_json::to_string(&Value::Object(stats))?;
    set_metadata(db, "cached_stats", &serialized).await?;
    set_metadata(
        db,
        "stats_calculated_at",
        &util::format_naive(&util::now_naive()),
    )
    .await?;
    tracing::info!(
        "Statistics calculated: {chat_count} chats, {message_count} messages, {media_count} media files"
    );
    Ok(())
}

async fn cleanup_sessions(db: &Database, session_days: i64) -> anyhow::Result<()> {
    let cutoff = util::epoch_now() - session_days.max(1) as f64 * 86400.0;
    db.execute(
        "DELETE FROM viewer_sessions WHERE created_at < ?",
        &[Bind::F64(cutoff)],
    )
    .await?;
    Ok(())
}

async fn set_metadata(db: &Database, key: &str, value: &str) -> anyhow::Result<()> {
    db.execute(
        "INSERT INTO metadata (key, value) VALUES (?, ?) \
         ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        &[Bind::text(key), Bind::text(value)],
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    #[tokio::test]
    async fn refresh_statistics_derives_totals_from_the_media_group_rows() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        for statement in [
            "CREATE TABLE chats (id INTEGER PRIMARY KEY)",
            "CREATE TABLE messages (account_id INTEGER NOT NULL, chat_id INTEGER NOT NULL, id INTEGER NOT NULL)",
            "CREATE TABLE media (account_id INTEGER NOT NULL, chat_id INTEGER, file_size INTEGER, downloaded INTEGER NOT NULL)",
            "CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT)",
        ] {
            sqlx::query(statement).execute(&pool).await.expect("schema");
        }
        let db = Database {
            sqlite: Some(pool.clone()),
            postgres: None,
            backend: crate::db::Backend::Sqlite,
        };
        for statement in [
            "INSERT INTO chats (id) VALUES (10), (20)",
            "INSERT INTO messages (account_id, chat_id, id) VALUES (1, 10, 1), (1, 10, 2), (1, 20, 3)",
            "INSERT INTO media (account_id, chat_id, file_size, downloaded) VALUES \
             (1, 10, 1048576, 1), (1, 10, 524288, 1), (1, NULL, 1048576, 1), \
             (1, 10, 999999, 0)",
        ] {
            db.execute(statement, &[]).await.expect("insert");
        }

        refresh_statistics(&db).await.expect("refresh statistics");

        let row = db
            .fetch_one(
                "SELECT value FROM metadata WHERE \"key\" = 'cached_stats'",
                &[],
            )
            .await
            .expect("cached_stats query")
            .expect("cached_stats row");
        let stats: Value =
            serde_json::from_str(row.get("value").and_then(Value::as_str).expect("value"))
                .expect("cached_stats JSON");

        assert_eq!(stats.get("chats").and_then(Value::as_i64), Some(2));
        assert_eq!(stats.get("messages").and_then(Value::as_i64), Some(3));
        // The downloaded=0 row is excluded; the NULL-chat row counts toward the
        // archive totals exactly as the removed count(*)/sum() scans did.
        assert_eq!(stats.get("media_files").and_then(Value::as_i64), Some(3));
        assert_eq!(
            stats.get("total_size_mb").and_then(Value::as_f64),
            Some(2.5)
        );
        assert_eq!(
            stats
                .get("per_account_chat_media_counts")
                .and_then(|value| value.get("1:10"))
                .and_then(Value::as_i64),
            Some(2)
        );
        assert_eq!(
            stats
                .get("per_account_chat_media_bytes")
                .and_then(|value| value.get("1:0"))
                .and_then(Value::as_i64),
            Some(1048576)
        );
        assert_eq!(
            stats
                .get("per_account_chat_message_counts")
                .and_then(|value| value.get("1:20"))
                .and_then(Value::as_i64),
            Some(1)
        );
    }
}
