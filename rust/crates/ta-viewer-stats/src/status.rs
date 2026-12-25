use crate::{Result, Shared, User, master, private};
use axum::{extract::State, http::HeaderMap, response::Response};
use chrono::Duration;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use ta_db::Database;

#[derive(Serialize)]
pub(crate) struct Listener {
    account_id: i64,
    pub active: bool,
    pub active_since: Option<String>,
    last_update_at: Option<String>,
    deletions_blocked: Option<u64>,
    last_rate_limit_at: Option<String>,
}

pub(crate) struct Signals {
    pub last_run: Option<String>,
    pub in_progress: bool,
    pub calculated: Option<String>,
    pub listeners: Vec<Listener>,
}

pub(crate) async fn signals(db: &Database) -> Result<Signals> {
    let ids = with_pool!(db, |pool| sqlx::query_scalar::<_, i64>(
        "SELECT CAST(id AS BIGINT) FROM accounts ORDER BY id"
    )
    .fetch_all(pool)
    .await)
    .unwrap_or_else(|_| vec![1]);
    let entries = with_pool!(db, |pool| {
        sqlx::query_as::<_, (String, String)>(
        "SELECT key, value FROM metadata WHERE value IS NOT NULL AND
         (key IN ('last_backup_time','backup_in_progress','stats_calculated_at') OR key LIKE 'listener%')"
    ).fetch_all(pool).await
    })?;
    let mut meta: HashMap<_, _> = entries.into_iter().collect();
    let cutoff = ta_clock::now().naive_utc() - Duration::minutes(3);
    let listeners = ids
        .into_iter()
        .map(|account_id| {
            let get = |base: &str| {
                let key = if account_id == 1 {
                    base.to_owned()
                } else {
                    format!("{base}_account_{account_id}")
                };
                meta.get(&key).filter(|s| !s.is_empty()).cloned()
            };
            let active_since = get("listener_active_since");
            let beat = get("listener_heartbeat")
                .as_deref()
                .and_then(ta_db::parse_iso);
            Listener {
                account_id,
                active: active_since.is_some() && beat.is_some_and(|date| date >= cutoff),
                active_since,
                last_update_at: get("listener_last_update"),
                deletions_blocked: get("listener_deletions_blocked")
                    .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|s| s.parse().ok()),
                last_rate_limit_at: get("listener_last_rate_limit"),
            }
        })
        .collect();
    Ok(Signals {
        last_run: meta.remove("last_backup_time"),
        in_progress: meta.get("backup_in_progress").is_some_and(|s| s == "1"),
        calculated: meta.remove("stats_calculated_at"),
        listeners,
    })
}

async fn database_size(db: &Database) -> Value {
    match db {
        Database::Sqlite(pool) => {
            let path = pool.connect_options().get_filename().to_owned();
            let bytes = tokio::fs::metadata(path).await.ok().map(|m| m.len());
            json!({"backend":"sqlite","size_bytes":bytes})
        }
        Database::Postgres(pool) => {
            let bytes = sqlx::query_scalar::<_, i64>("SELECT pg_database_size(current_database())")
                .fetch_one(pool)
                .await
                .ok();
            json!({"backend":"postgresql","size_bytes":bytes})
        }
    }
}

pub(crate) async fn read(
    State(state): State<Shared>,
    principal: User,
    headers: HeaderMap,
) -> Result<Response> {
    master(principal, &headers)?;
    let status = signals(&state.db).await?;
    let (downloaded, pending, exhausted, skipped) = with_pool!(&state.db, |pool| {
        sqlx::query_as::<_,(i64,i64,i64,i64)>(
            "SELECT count(*) FILTER (WHERE downloaded=1),
                    count(*) FILTER (WHERE downloaded=0 AND skip_reason IS NULL AND download_attempts < $1),
                    count(*) FILTER (WHERE downloaded=0 AND skip_reason IS NULL AND download_attempts >= $1),
                    count(*) FILTER (WHERE downloaded=0 AND skip_reason IS NOT NULL)
             FROM media WHERE downloaded=1 OR type NOT IN
             ('contact','geo','poll','venue','dice','invoice','story','giveaway',
              'giveaway_results','geo_live','game','unsupported')"
        ).bind(state.config.attempts).fetch_one(pool).await
    })?;
    Ok(private(json!({
        "backup":{"last_run":status.last_run,"in_progress":status.in_progress},
        "stats_calculated_at":status.calculated,
        "listeners":status.listeners,
        "media":{"downloaded":downloaded,"pending":pending,"exhausted":exhausted,"skipped":skipped},
        "database":database_size(&state.db).await,
    })))
}
