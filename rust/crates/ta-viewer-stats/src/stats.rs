use crate::{Grants, PushEnabled, Result, Shared, User, iso, master, status, user, visible_sql};
use axum::{Extension, Json, extract::State, http::HeaderMap};
use serde_json::{Map, Value, json};
use sqlx::AssertSqlSafe;
use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, Instant},
};
use ta_db::Database;
use ta_scope::ChatScope;
use tokio::sync::Mutex;

const MESSAGES: &str = "per_account_chat_message_counts";
const FILES: &str = "per_account_chat_media_counts";
const BYTES: &str = "per_account_chat_media_bytes";

type Pair = (i64, i64);

/// Scoped byte totals. A refresh clears the map and advances the generation,
/// so a read that started before the refresh cannot store its older total.
#[derive(Default)]
pub(crate) struct Sizes {
    generation: u64,
    pub(crate) entries: HashMap<Vec<Pair>, (Instant, i64)>,
    /// Test hook: signalled once a read has noted the generation.
    #[cfg(test)]
    pub(crate) noted: Option<std::sync::Arc<tokio::sync::Notify>>,
}
pub(crate) type SizeCache = Mutex<Sizes>;

impl Sizes {
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.generation += 1;
    }
}

fn mb(bytes: i64) -> f64 {
    (bytes as f64 * 100.0 / 1_048_576.0).round_ties_even() / 100.0
}

async fn visible_pairs(db: &Database, scope: &ChatScope) -> Result<Vec<Pair>> {
    let Grants([ids, accounts, refs]) = Grants::new(scope);
    let sql = format!(
        "SELECT CAST(account_id AS BIGINT), id FROM ({}) AS visible ORDER BY account_id,id",
        visible_sql(db)
    );
    Ok(with_pool!(db, |pool| sqlx::query_as(AssertSqlSafe(sql))
        .bind(ids)
        .bind(accounts)
        .bind(refs)
        .fetch_all(pool)
        .await)?)
}

// Bind the exact pairs used for the cache key, even if grants or chat rows
// change between queries. Unhashed rows each occupy their own file.
pub(crate) async fn visible_bytes(state: &Shared, pairs: Vec<Pair>) -> Result<i64> {
    if pairs.is_empty() {
        return Ok(0);
    }
    let generation = {
        let cache = state.bytes.lock().await;
        if let Some((at, bytes)) = cache.entries.get(&pairs)
            && at.elapsed() < Duration::from_secs(300)
        {
            return Ok(*bytes);
        }
        #[cfg(test)]
        if let Some(noted) = &cache.noted {
            noted.notify_one();
        }
        cache.generation
    };
    let pairs_sql = match &state.db {
        Database::Sqlite(_) => {
            "SELECT json_extract(value, '$[0]') AS account_id,
            json_extract(value, '$[1]') AS chat_id FROM json_each($1)"
        }
        Database::Postgres(_) => {
            "SELECT (value->>0)::bigint AS account_id,
            (value->>1)::bigint AS chat_id FROM json_array_elements($1::text::json)"
        }
    };
    let sql = format!(
        "WITH visible AS ({pairs_sql})
        SELECT CAST(COALESCE(SUM(bytes),0) AS BIGINT) FROM (
            SELECT CASE WHEN NULLIF(content_hash,'') IS NULL THEN SUM(file_size)
                   ELSE MAX(CASE WHEN file_size>0 THEN file_size ELSE 0 END) END AS bytes
            FROM media JOIN visible USING (account_id,chat_id)
            WHERE downloaded=1 GROUP BY content_hash,file_name
        ) AS blobs"
    );
    let value = with_pool!(&state.db, |pool| sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(json!(pairs).to_string())
        .fetch_one(pool)
        .await)?;
    let mut cache = state.bytes.lock().await;
    if cache.generation == generation {
        if cache.entries.len() >= 256 {
            cache.entries.clear();
        }
        cache.entries.insert(pairs, (Instant::now(), value));
    }
    Ok(value)
}

/// The sum of the per-chat counts in `raw` over the visible pairs. A pair
/// with no entry (a chat with no messages, or a blob keyed by bare chat id)
/// adds nothing.
fn scoped_total(raw: &Value, pairs: &[Pair]) -> i64 {
    pairs
        .iter()
        .filter_map(|(account, chat)| raw.get(format!("{account}:{chat}"))?.as_i64())
        .fold(0, i64::saturating_add)
}

pub(crate) async fn read(
    State(state): State<Shared>,
    principal: User,
    push: Option<Extension<PushEnabled>>,
) -> Result<Json<Value>> {
    let principal = user(principal)?;
    // One statement reads the payload and its timestamp, which the writer
    // stores together, so a refresh in between cannot pair old counts with
    // the new calculation time.
    let published = with_pool!(&state.db, |pool| sqlx::query_as::<
        _,
        (String, Option<String>),
    >(
        "SELECT key, value FROM metadata WHERE key IN ('cached_stats','stats_calculated_at')"
    )
    .fetch_all(pool)
    .await)?;
    let mut published: HashMap<String, Option<String>> = published.into_iter().collect();
    let calculated = published.remove("stats_calculated_at").flatten();
    let cache = published
        .remove("cached_stats")
        .flatten()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or_default();

    // Whitelist public fields. Bare chat ids in pre-upgrade blobs cannot
    // attribute any counts to a restricted principal.
    let mut out = json!({});
    for key in ["chats", "messages", "media_files", "total_size_mb"] {
        out[key] = cache
            .get(key)
            .filter(|v| v.is_number())
            .cloned()
            .unwrap_or(json!(0));
    }
    if !principal.scope.unrestricted() {
        let pairs = visible_pairs(&state.db, &principal.scope).await?;
        // Every visible chat counts, empty ones included, as in the chat list
        // and the unrestricted total (SELECT COUNT(*) FROM chats). 9.15.1
        // counted only the chats with a message (#1003).
        out["chats"] = json!(pairs.len());
        out["messages"] = json!(scoped_total(&cache[MESSAGES], &pairs));
        if cache[FILES].is_object() && cache[BYTES].is_object() {
            out["media_files"] = json!(scoped_total(&cache[FILES], &pairs));
            let size = mb(visible_bytes(&state, pairs).await?);
            // Only a numeric archive total caps the scoped size. A missing or
            // malformed total leaves the scoped size as measured.
            let cap = cache
                .get("total_size_mb")
                .filter(|v| v.is_number())
                .and_then(Value::as_f64);
            out["total_size_mb"] = json!(cap.map_or(size, |c| size.min(c)));
        } else if let Some(map) = out.as_object_mut() {
            map.remove("media_files");
            map.remove("total_size_mb");
        }
    }
    let signals = status::signals(&state.db).await?;
    let since = signals
        .listeners
        .iter()
        .filter(|s| s.active)
        .filter_map(|s| s.active_since.as_deref())
        .min();
    out["stats_calculated_at"] = json!(calculated);
    if let Some(last) = signals.last_run.filter(|v| !v.is_empty()) {
        out["last_backup_time"] = json!(last);
        out["last_backup_time_source"] = json!("metadata");
    }
    out["listener_active"] = json!(since.is_some());
    out["listener_active_since"] = json!(since);
    out["backup_in_progress"] = json!(signals.in_progress);
    out["timezone"] = json!(state.config.timezone);
    out["stats_calculation_hour"] = json!(state.config.hour);
    out["show_stats"] = json!(state.config.show_stats);
    out["push_notifications"] = json!(state.config.mode);
    out["push_enabled"] = json!(push.is_some_and(|Extension(PushEnabled(on))| on));
    out["enable_notifications"] = json!(state.config.enabled);
    Ok(Json(out))
}

fn directory_size(root: PathBuf) -> i64 {
    let mut dirs = vec![root];
    let mut total = 0;
    while let Some(path) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(path) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                dirs.push(entry.path());
            } else if meta.is_file() {
                total += meta.len() as i64;
            }
        }
    }
    total
}

/// Calculate and publish a new cache for the viewer's startup or daily job.
/// The response contains only archive-wide figures.
pub async fn calculate_and_store_statistics(
    db: &Database,
    storage: Option<PathBuf>,
) -> ta_db::Result<Value> {
    Ok(calculate(db, storage).await?)
}

async fn calculate(db: &Database, storage: Option<PathBuf>) -> sqlx::Result<Value> {
    let chats: i64 = with_pool!(db, |pool| sqlx::query_scalar("SELECT COUNT(*) FROM chats")
        .fetch_one(pool)
        .await)?;
    let counts: Vec<(i64, i64, i64)> = with_pool!(db, |pool| {
        sqlx::query_as(
        "SELECT CAST(account_id AS BIGINT), chat_id, COUNT(*) FROM messages GROUP BY account_id, chat_id"
    ).fetch_all(pool).await
    })?;
    let mut messages = 0;
    let mut by_chat = Map::new();
    for (account, chat, count) in counts {
        messages += count;
        by_chat.insert(format!("{account}:{chat}"), json!(count));
    }
    let media: Vec<(i64, Option<i64>, i64, i64)> = with_pool!(db, |pool| {
        sqlx::query_as(
        "SELECT CAST(account_id AS BIGINT), chat_id, COUNT(*), CAST(COALESCE(SUM(file_size),0) AS BIGINT)
         FROM media WHERE downloaded=1 GROUP BY account_id, chat_id"
    ).fetch_all(pool).await
    })?;
    let mut files = Map::new();
    let mut bytes = Map::new();
    let mut media_files = 0;
    let mut logical_size = 0;
    for (account, chat, count, size) in media {
        media_files += count;
        logical_size += size;
        if let Some(chat) = chat {
            let key = format!("{account}:{chat}");
            files.insert(key.clone(), json!(count));
            bytes.insert(key, json!(size));
        }
    }
    // Release the database connection before walking a potentially slow mount.
    let disk_size = match storage {
        Some(path) => {
            let size = tokio::task::spawn_blocking(move || directory_size(path))
                .await
                .unwrap_or(0);
            if size == 0 && media_files > 0 {
                ta_db::viewer_log::ADAPTER.warn(
                    "On-disk storage size is 0 while media exists; using DB snapshot for storage stat",
                );
            }
            size
        }
        None => 0,
    };
    let size = if disk_size > 0 {
        disk_size
    } else {
        logical_size
    };
    let totals = json!({"chats":chats,"messages":messages,"media_files":media_files,"total_size_mb":mb(size)});
    let mut cache = totals.clone();
    cache[MESSAGES] = Value::Object(by_chat);
    cache[FILES] = Value::Object(files);
    cache[BYTES] = Value::Object(bytes);
    with_pool!(db, |pool| sqlx::query(
        "INSERT INTO metadata (key,value) VALUES ('cached_stats',$1),('stats_calculated_at',$2)
         ON CONFLICT (key) DO UPDATE SET value=excluded.value"
    )
    .bind(cache.to_string())
    .bind(iso(ta_clock::now().naive_utc()))
    .execute(pool)
    .await
    .map(|_| ()))?;
    Ok(totals)
}

pub(crate) async fn refresh(
    State(state): State<Shared>,
    principal: User,
    headers: HeaderMap,
) -> Result<Json<Value>> {
    master(principal, &headers)?;
    let mut totals = calculate(&state.db, Some(state.config.storage.clone())).await?;
    state.bytes.lock().await.clear();
    totals["timezone"] = json!(state.config.timezone);
    Ok(Json(totals))
}
