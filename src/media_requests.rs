//! On-demand media download requests shared by the viewer and the backup.
//!
//! The viewer never downloads a file itself. It writes one small row per
//! request into `app_settings`, and the backup process consumes those rows
//! before its normal pending-media drain. This keeps the viewer read-only on
//! the media volume and needs no schema change:
//!
//! ```text
//! key:   media_request:<account_id>:<chat_id>:<message_id>:<type>
//! value: {"v":1,"state":"queued", ...}
//! ```
//!
//! The JSON is deliberately small and contains no file path. The backup
//! resolves the real filename from the Telegram message and writes it to the
//! `media` row before the first byte, which is also what lets the viewer build
//! the `<target>.part` path for progress.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::db::{Bind, Database};

pub const REQUEST_PREFIX: &str = "media_request";
/// At most this many request rows per account; `error` rows count until they
/// are retried or aged out, so a client cannot flood the shared table.
pub const MAX_REQUESTS_PER_ACCOUNT: i64 = 100;
/// A request older than this without progress is treated as stale by the
/// backup worker and retried like any other queued request.
pub const STATE_QUEUED: &str = "queued";
pub const STATE_DOWNLOADING: &str = "downloading";
pub const STATE_ERROR: &str = "error";
pub const STATE_DONE: &str = "done";
pub const STATE_WAITING_SPACE: &str = "waiting_space";

#[cfg(test)]
const BYTES_PER_MB: u64 = 1024 * 1024;
#[cfg(test)]
const BYTES_PER_GB: u64 = 1024 * 1024 * 1024;

/// A snapshot of the media volume and the two capacity settings.
///
/// `free_bytes = None` means the filesystem could not be read (or the target
/// is not Unix), so the guard fails open: a viewer problem must not turn into
/// a permanently undownloadable archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaSpaceGuard {
    pub free_bytes: Option<u64>,
    pub reserve_bytes: u64,
    pub run_budget_bytes: u64,
}

impl MediaSpaceGuard {
    /// Reuse the one capacity policy the backup owns: `Config` parses
    /// `MEDIA_DISK_RESERVE_MB`/`MEDIA_RUN_BUDGET_GB` once, and the viewer reads
    /// the same byte values. There is no second set of defaults here.
    pub fn from_config(cfg: &crate::config::Config) -> Self {
        Self::from_bytes(
            disk_free_bytes(&cfg.media_path),
            cfg.media_disk_reserve_bytes(),
            cfg.media_run_budget_bytes(),
        )
    }

    pub fn from_bytes(free_bytes: Option<u64>, reserve_bytes: u64, run_budget_bytes: u64) -> Self {
        Self {
            free_bytes,
            reserve_bytes,
            run_budget_bytes,
        }
    }

    #[cfg(test)]
    fn from_mb(free_bytes: Option<u64>, reserve_mb: i64, budget_gb: i64) -> Self {
        Self::from_bytes(
            free_bytes,
            reserve_mb.max(0) as u64 * BYTES_PER_MB,
            budget_gb.max(0) as u64 * BYTES_PER_MB * 1024,
        )
    }

    /// Strictly above the reserve. At exactly the floor, a new download waits.
    /// A zero reserve explicitly disables the floor for local/dev deployments.
    pub fn has_space(&self) -> bool {
        if self.reserve_bytes == 0 {
            return true;
        }
        self.free_bytes
            .map(|free| free > self.reserve_bytes)
            .unwrap_or(true)
    }

    pub fn state(&self) -> &'static str {
        if self.has_space() {
            STATE_QUEUED
        } else {
            STATE_WAITING_SPACE
        }
    }

    pub fn into_json(self) -> serde_json::Value {
        serde_json::json!({
            "space_ok": self.has_space(),
            "free_bytes": self.free_bytes,
            "reserve_bytes": self.reserve_bytes,
            "run_budget_bytes": self.run_budget_bytes,
        })
    }
}

fn disk_free_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let path = std::fs::canonicalize(path).ok()?;
        let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `c_path` is a valid NUL-terminated path and `statvfs` fills
        // the provided zeroed struct on success.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
            return None;
        }
        Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// One queued/active/failed media request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaDownloadRequest {
    #[serde(default = "one")]
    pub v: i64,
    pub state: String,
    pub account_id: i64,
    pub chat_id: i64,
    pub message_id: i64,
    #[serde(rename = "type")]
    pub media_type: String,
    #[serde(default)]
    pub file_size: Option<i64>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub requested_at: Option<String>,
    #[serde(default)]
    pub requested_by: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
    /// The viewer already showed the "over the download limit" confirmation.
    #[serde(default)]
    pub force: bool,
}

fn one() -> i64 {
    1
}

impl MediaDownloadRequest {
    pub fn key(&self) -> String {
        request_key(
            self.account_id,
            self.chat_id,
            self.message_id,
            &self.media_type,
        )
    }
}

/// The `app_settings` primary key for one media request.
pub fn request_key(account_id: i64, chat_id: i64, message_id: i64, media_type: &str) -> String {
    format!("{REQUEST_PREFIX}:{account_id}:{chat_id}:{message_id}:{media_type}")
}

/// Parse a request key back into `(account_id, chat_id, message_id, type)`.
///
/// The type may contain underscores (`video_note`) but never a colon; chat ids
/// are negative for groups/channels, so every numeric field is parsed as i64.
pub fn parse_request_key(key: &str) -> Option<(i64, i64, i64, String)> {
    let mut parts = key.splitn(5, ':');
    if parts.next()? != REQUEST_PREFIX {
        return None;
    }
    let account_id = parts.next()?.parse::<i64>().ok()?;
    let chat_id = parts.next()?.parse::<i64>().ok()?;
    let message_id = parts.next()?.parse::<i64>().ok()?;
    let media_type = parts.next()?;
    if media_type.is_empty() || media_type.len() > 32 || media_type.contains(':') {
        return None;
    }
    Some((account_id, chat_id, message_id, media_type.to_string()))
}

pub fn is_request_key(key: &str) -> bool {
    key.starts_with(&format!("{REQUEST_PREFIX}:"))
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// One account's request-key prefix, escaped for a portable `LIKE ... ESCAPE`.
fn account_prefix(account_id: i64) -> String {
    format!("{REQUEST_PREFIX}:{account_id}:")
}

pub async fn read_request(db: &Database, key: &str) -> Result<Option<MediaDownloadRequest>> {
    let row = db
        .fetch_one(
            "SELECT value FROM app_settings WHERE \"key\" = ? LIMIT 1",
            &[Bind::text(key)],
        )
        .await?;
    Ok(row
        .and_then(|row| row.get("value").cloned())
        .and_then(|value| {
            value
                .as_str()
                .and_then(|text| serde_json::from_str(text).ok())
        }))
}

/// Read several request rows with one statement (the viewer polls a page of
/// pending media at 2 s intervals, so one query beats one per key).
pub async fn read_requests(
    db: &Database,
    keys: &[String],
) -> Result<std::collections::HashMap<String, MediaDownloadRequest>> {
    let mut out = std::collections::HashMap::new();
    if keys.is_empty() {
        return Ok(out);
    }
    let placeholders = vec!["?"; keys.len()].join(",");
    let sql = format!("SELECT \"key\", value FROM app_settings WHERE \"key\" IN ({placeholders})");
    let binds: Vec<Bind> = keys.iter().map(Bind::text).collect();
    for row in db.fetch_all(&sql, &binds).await? {
        let Some(key) = row.get("key").and_then(|value| value.as_str()) else {
            continue;
        };
        let Some(request) = row
            .get("value")
            .and_then(|value| value.as_str())
            .and_then(|text| serde_json::from_str::<MediaDownloadRequest>(text).ok())
        else {
            continue;
        };
        out.insert(key.to_string(), request);
    }
    Ok(out)
}

pub async fn request_exists(db: &Database, key: &str) -> Result<bool> {
    let row = db
        .fetch_one(
            "SELECT 1 AS present FROM app_settings WHERE \"key\" = ? LIMIT 1",
            &[Bind::text(key)],
        )
        .await?;
    Ok(row.is_some())
}

/// Every request row for one account, oldest first, parsed and filtered to
/// `state = queued`. Unreadable JSON and other states are skipped here; the
/// status route still reports an error row by its exact key.
pub async fn queued_requests(
    db: &Database,
    account_id: i64,
    limit: usize,
    chat_id: Option<i64>,
) -> Result<Vec<(String, MediaDownloadRequest)>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let prefix = escape_like(&account_prefix(account_id));
    let like = format!("{prefix}%");
    let rows = db
        .fetch_all(
            "SELECT \"key\", value FROM app_settings WHERE \"key\" LIKE ? ESCAPE '\\' \
             AND (value LIKE '%\"state\":\"queued\"%' OR value LIKE '%\"state\": \"queued\"%') \
             ORDER BY updated_at ASC, \"key\" ASC LIMIT ?",
            &[Bind::text(like), Bind::I64(limit as i64)],
        )
        .await?;
    let mut out = Vec::new();
    for row in rows {
        let Some(key) = row.get("key").and_then(|value| value.as_str()) else {
            continue;
        };
        let Some(request) = row
            .get("value")
            .and_then(|value| value.as_str())
            .and_then(|text| serde_json::from_str::<MediaDownloadRequest>(text).ok())
        else {
            continue;
        };
        if request.state != STATE_QUEUED {
            continue;
        }
        if let Some(wanted) = chat_id {
            if request.chat_id != wanted {
                continue;
            }
        }
        out.push((key.to_string(), request));
    }
    Ok(out)
}

/// Whether at least one queued request exists for this chat. One indexed
/// primary-key prefix lookup at a batch boundary; no Telegram work.
pub async fn has_queued_for_chat(db: &Database, account_id: i64, chat_id: i64) -> Result<bool> {
    Ok(!queued_requests(
        db,
        account_id,
        MAX_REQUESTS_PER_ACCOUNT as usize,
        Some(chat_id),
    )
    .await?
    .is_empty())
}

pub async fn count_requests(db: &Database, account_id: i64) -> Result<i64> {
    let prefix = escape_like(&account_prefix(account_id));
    let like = format!("{prefix}%");
    db.scalar_i64(
        "SELECT count(*) FROM app_settings WHERE \"key\" LIKE ? ESCAPE '\\'",
        &[Bind::text(like)],
    )
    .await
}

pub async fn count_queued(db: &Database, account_id: i64) -> Result<i64> {
    Ok(
        queued_requests(db, account_id, MAX_REQUESTS_PER_ACCOUNT as usize, None)
            .await?
            .len() as i64,
    )
}

pub async fn count_queued_all(db: &Database) -> Result<i64> {
    let prefix = escape_like(&format!("{REQUEST_PREFIX}:"));
    let like = format!("{prefix}%");
    let rows = db
        .fetch_all(
            "SELECT value FROM app_settings WHERE \"key\" LIKE ? ESCAPE '\\'",
            &[Bind::text(like)],
        )
        .await?;
    Ok(rows
        .iter()
        .filter(|row| {
            row.get("value")
                .and_then(|value| value.as_str())
                .and_then(|text| serde_json::from_str::<MediaDownloadRequest>(text).ok())
                .map(|request| request.state == STATE_QUEUED)
                .unwrap_or(false)
        })
        .count() as i64)
}

/// Insert or replace one request. `updated_at` is always refreshed so the
/// backup worker sees a re-asked request as newer than its neighbours.
pub async fn upsert_request(db: &Database, request: &MediaDownloadRequest) -> Result<()> {
    let value = serde_json::to_string(request)?;
    db.execute(
        "INSERT INTO app_settings (\"key\", value, updated_at) VALUES (?, ?, ?) \
         ON CONFLICT (\"key\") DO UPDATE SET value = excluded.value, \
         updated_at = excluded.updated_at",
        &[
            Bind::text(request.key()),
            Bind::text(value),
            Bind::Date(crate::util::now_naive()),
        ],
    )
    .await?;
    Ok(())
}

pub async fn set_request_state(
    db: &Database,
    key: &str,
    state: &str,
    error: Option<&str>,
) -> Result<()> {
    let Some(mut request) = read_request(db, key).await? else {
        return Ok(());
    };
    request.state = state.to_string();
    request.error = error.map(str::to_string);
    upsert_request(db, &request).await
}

pub async fn delete_request(db: &Database, key: &str) -> Result<()> {
    db.execute(
        "DELETE FROM app_settings WHERE \"key\" = ?",
        &[Bind::text(key)],
    )
    .await?;
    Ok(())
}

/// Drop `error` rows that have not been touched for a while so they do not
/// hold a queue slot forever. Done rows are deleted on completion instead.
pub async fn prune_old_errors(db: &Database, older_than_hours: i64) -> Result<u64> {
    let cutoff = crate::util::now_naive() - chrono::Duration::hours(older_than_hours.max(1));
    let prefix = escape_like(&format!("{REQUEST_PREFIX}:"));
    let like = format!("{prefix}%");
    db.execute(
        "DELETE FROM app_settings WHERE \"key\" LIKE ? ESCAPE '\\' \
         AND (value LIKE '%\"state\":\"error\"%' OR value LIKE '%\"state\": \"error\"%') \
         AND updated_at < ?",
        &[Bind::text(like), Bind::Date(cutoff)],
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn memory_db() -> Database {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        sqlx::query(
            "CREATE TABLE app_settings (\"key\" TEXT PRIMARY KEY, value TEXT NOT NULL, \
             updated_at DATETIME NOT NULL)",
        )
        .execute(&pool)
        .await
        .expect("app_settings schema");
        Database {
            sqlite: Some(pool),
            postgres: None,
            backend: crate::db::Backend::Sqlite,
        }
    }

    fn sample(state: &str) -> MediaDownloadRequest {
        MediaDownloadRequest {
            v: 1,
            state: state.to_string(),
            account_id: 1,
            chat_id: -1001234567890,
            message_id: 118919,
            media_type: "video".into(),
            file_size: Some(223_592_510),
            file_name: None,
            requested_at: Some("2026-12-09T19:10:00".into()),
            requested_by: Some("hsy".into()),
            error: None,
            force: false,
        }
    }

    #[test]
    fn space_guard_waits_at_the_floor_and_recovers_above_it() {
        let reserve_mb = 512;
        let budget_gb = 64;
        let reserve = reserve_mb as u64 * BYTES_PER_MB;

        let at_floor = MediaSpaceGuard::from_mb(Some(reserve), reserve_mb, budget_gb);
        assert!(!at_floor.has_space());
        assert_eq!(at_floor.state(), STATE_WAITING_SPACE);
        assert_eq!(at_floor.reserve_bytes, 512 * 1024 * 1024);
        assert_eq!(at_floor.run_budget_bytes, budget_gb as u64 * BYTES_PER_GB);

        let below = MediaSpaceGuard::from_mb(Some(reserve - 1), reserve_mb, budget_gb);
        assert!(!below.has_space());

        // One byte of headroom is enough; the guard is re-evaluated on every
        // status poll and every POST, so a freed disk recovers without a restart.
        let recovered = MediaSpaceGuard::from_mb(Some(reserve + 1), reserve_mb, budget_gb);
        assert!(recovered.has_space());
        assert_eq!(recovered.state(), STATE_QUEUED);

        // A vanished volume or non-Unix host fails open (status stays usable).
        let unknown = MediaSpaceGuard::from_mb(None, reserve_mb, budget_gb);
        assert!(unknown.has_space());

        // 0 disables the floor for local/dev deployments.
        let disabled = MediaSpaceGuard::from_mb(Some(0), 0, budget_gb);
        assert!(disabled.has_space());
    }

    #[test]
    fn request_key_round_trips_negative_chats_and_underscored_types() {
        let key = request_key(1, -1001234567890, 22779, "video_note");
        assert_eq!(
            parse_request_key(&key),
            Some((1, -1001234567890, 22779, "video_note".into()))
        );
        assert!(is_request_key(&key));
        assert_eq!(parse_request_key("media_request:1:bad:2:video"), None);
        assert_eq!(parse_request_key("media_request:1:2:3:"), None);
        assert_eq!(parse_request_key("other:1:2:3:video"), None);
    }

    #[test]
    fn request_json_round_trips_without_a_file_path() {
        let request = sample(STATE_QUEUED);
        let text = serde_json::to_string(&request).expect("serialize");
        assert!(!text.contains("file_path"));
        let parsed: MediaDownloadRequest = serde_json::from_str(&text).expect("parse");
        assert_eq!(parsed, request);
        // Older/hand-written rows missing optional fields still parse.
        let minimal: MediaDownloadRequest = serde_json::from_str(
            r#"{"state":"queued","account_id":1,"chat_id":-1,"message_id":2,"type":"photo"}"#,
        )
        .expect("minimal parse");
        assert!(minimal.file_size.is_none());
        assert!(!minimal.force);
    }

    #[tokio::test]
    async fn upsert_is_idempotent_and_queued_filter_ignores_other_states() {
        let db = memory_db().await;
        let mut request = sample(STATE_QUEUED);
        upsert_request(&db, &request).await.expect("insert");
        request.state = STATE_QUEUED.to_string();
        upsert_request(&db, &request).await.expect("upsert");
        assert_eq!(count_requests(&db, 1).await.expect("count"), 1);

        let queued = queued_requests(&db, 1, 10, None).await.expect("queued");
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].1.state, STATE_QUEUED);

        set_request_state(&db, &request.key(), STATE_ERROR, Some("boom"))
            .await
            .expect("error state");
        assert!(
            queued_requests(&db, 1, 10, None)
                .await
                .expect("queued")
                .is_empty()
        );
        assert_eq!(
            read_request(&db, &request.key())
                .await
                .expect("read")
                .expect("row")
                .state,
            STATE_ERROR
        );
        delete_request(&db, &request.key()).await.expect("delete");
        assert!(!request_exists(&db, &request.key()).await.expect("exists"));
    }

    #[tokio::test]
    async fn queued_requests_are_scoped_to_the_account_and_chat() {
        let db = memory_db().await;
        let mut one = sample(STATE_QUEUED);
        upsert_request(&db, &one).await.expect("one");
        let mut two = one.clone();
        two.account_id = 2;
        two.message_id = 5;
        upsert_request(&db, &two).await.expect("two");
        assert_eq!(count_requests(&db, 1).await.expect("count"), 1);
        assert_eq!(count_queued(&db, 2).await.expect("queued count"), 1);

        one.chat_id = -42;
        upsert_request(&db, &one).await.expect("reinsert chat");
        let by_chat = queued_requests(&db, 1, 10, Some(-42))
            .await
            .expect("chat filter");
        assert_eq!(by_chat.len(), 1);
        assert!(
            has_queued_for_chat(&db, 1, -1001234567890)
                .await
                .expect("other chat")
        );
        assert!(!has_queued_for_chat(&db, 1, -43).await.expect("no chat"));
    }

    #[tokio::test]
    async fn queued_selection_does_not_starve_behind_older_errors() {
        let db = memory_db().await;
        let mut error = sample(STATE_ERROR);
        error.message_id = 4;
        upsert_request(&db, &error).await.expect("error");
        db.execute(
            "UPDATE app_settings SET updated_at = ? WHERE \"key\" = ?",
            &[
                Bind::Date(crate::util::now_naive() - chrono::Duration::hours(1)),
                Bind::text(error.key()),
            ],
        )
        .await
        .expect("age error");
        let mut queued = sample(STATE_QUEUED);
        queued.message_id = 5;
        upsert_request(&db, &queued).await.expect("queued");

        // A pass limit smaller than the table must still see the queued row;
        // otherwise an old error at the head of the ordering starves it.
        let selected = queued_requests(&db, 1, 1, None).await.expect("queued");
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].1.message_id, 5);
        assert_eq!(selected[0].1.state, STATE_QUEUED);
    }

    #[tokio::test]
    async fn pruning_only_removes_old_error_rows() {
        let db = memory_db().await;
        let error = sample(STATE_ERROR);
        upsert_request(&db, &error).await.expect("error");
        db.execute(
            "UPDATE app_settings SET updated_at = ? WHERE \"key\" = ?",
            &[
                Bind::Date(crate::util::now_naive() - chrono::Duration::hours(48)),
                Bind::text(error.key()),
            ],
        )
        .await
        .expect("age row");
        let mut queued = sample(STATE_QUEUED);
        queued.message_id = 7;
        upsert_request(&db, &queued).await.expect("queued");

        assert_eq!(prune_old_errors(&db, 24).await.expect("prune"), 1);
        assert!(
            read_request(&db, &error.key())
                .await
                .expect("error row")
                .is_none()
        );
        assert!(
            read_request(&db, &queued.key())
                .await
                .expect("queued row")
                .is_some()
        );
    }
}
