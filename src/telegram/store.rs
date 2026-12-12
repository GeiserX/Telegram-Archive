//! Portable SQL for every row the capture side writes.
//!
//! All statements use `?` placeholders and `Bind` values so the same text
//! executes on SQLite and PostgreSQL (`db::rewrite_placeholders` does the
//! numbering). Upserts use `ON CONFLICT`, supported by both backends.

use chrono::NaiveDateTime;
use serde_json::{Map, Value, json};

use crate::db::{Bind, Database, json_bool, json_date, json_i64, json_str};
use crate::error::Result;
use crate::util;

/// The data every chat upsert may carry. `is_forum` / `is_archived` /
/// `avatar_photo_id` are applied only when their `*_provided` flag is true,
/// matching the Python adapter's presence-key contract.
#[derive(Debug, Clone)]
pub struct ChatData {
    pub id: i64,
    pub kind: String,
    pub title: Option<String>,
    pub username: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub phone: Option<String>,
    pub description: Option<String>,
    pub participants_count: Option<i64>,
    pub is_forum: Option<i64>,
    pub is_archived: Option<i64>,
    pub avatar_photo_id: Option<i64>,
    pub account_deleted: bool,
    pub is_bot: bool,
    pub is_forum_provided: bool,
    pub is_archived_provided: bool,
    pub avatar_provided: bool,
}

impl ChatData {
    pub fn new(id: i64, kind: &str) -> Self {
        Self {
            id,
            kind: kind.to_string(),
            title: None,
            username: None,
            first_name: None,
            last_name: None,
            phone: None,
            description: None,
            participants_count: None,
            is_forum: None,
            is_archived: None,
            avatar_photo_id: None,
            account_deleted: false,
            is_bot: false,
            is_forum_provided: false,
            is_archived_provided: false,
            avatar_provided: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UserData {
    pub id: i64,
    pub username: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub phone: Option<String>,
    pub is_bot: bool,
    pub account_deleted: bool,
}

#[derive(Debug, Clone)]
pub struct MessageData {
    pub id: i64,
    pub chat_id: i64,
    pub sender_id: Option<i64>,
    pub sender_name: Option<String>,
    pub date: NaiveDateTime,
    pub text: Option<String>,
    pub reply_to_msg_id: Option<i64>,
    pub reply_to_top_id: Option<i64>,
    pub reply_to_text: Option<String>,
    pub forward_from_id: Option<i64>,
    pub edit_date: Option<NaiveDateTime>,
    pub edit_hide: Option<i64>,
    pub raw_data: Value,
    pub is_outgoing: bool,
    pub is_pinned: bool,
}

#[derive(Debug, Clone)]
pub struct MediaRow {
    pub id: String,
    pub message_id: i64,
    pub chat_id: i64,
    pub kind: String,
    pub file_path: Option<String>,
    pub file_name: Option<String>,
    pub file_size: Option<i64>,
    pub mime_type: Option<String>,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration: Option<i64>,
    pub content_hash: Option<String>,
    pub downloaded: bool,
    pub download_attempts: i64,
    pub skip_reason: Option<String>,
    pub download_date: Option<NaiveDateTime>,
    pub telegram_file_id: Option<String>,
    /// This run wrote the bytes (not a reused target), used by batch progress
    /// accounting. Not a database column.
    pub freshly_downloaded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReactionEntry {
    pub emoji: String,
    pub count: i64,
}

#[derive(Debug, Clone)]
pub struct ForumTopicRow {
    pub id: i64,
    pub chat_id: i64,
    pub title: String,
    pub icon_color: Option<i64>,
    pub icon_emoji_id: Option<i64>,
    pub is_closed: bool,
    pub is_pinned: bool,
    pub is_hidden: bool,
    pub date: Option<NaiveDateTime>,
}

#[derive(Debug, Clone)]
pub struct FolderChat {
    pub id: i64,
    pub kind: String,
    pub is_bot: bool,
    pub is_archived: bool,
}

#[derive(Debug, Clone)]
pub struct SyncRow {
    pub id: i64,
    pub text: Option<String>,
    pub date: Option<NaiveDateTime>,
    pub edit_date: Option<NaiveDateTime>,
    pub edit_hide: Option<i64>,
    pub raw_data: Value,
}

#[derive(Debug, Clone)]
pub struct BackfillRow {
    pub chat_id: i64,
    pub id: i64,
    pub raw_data: Value,
    pub edit_date: Option<NaiveDateTime>,
    pub edit_hide: Option<i64>,
}

pub const EDIT_APPLIED: &str = "applied";
pub const EDIT_NOOP: &str = "noop";
pub const EDIT_NOT_FOUND: &str = "not_found";

fn opt_text(value: &Option<String>) -> Bind {
    Bind::opt_text(value.clone())
}

fn text(value: &str) -> Bind {
    Bind::text(value)
}

/// The accounts.id a logged-in identity writes under. Mirrors the Python
/// resolver: the Telegram user id owns the row; env index 1 may claim the
/// migrated legacy row; anything else inserts a new identity.
pub async fn ensure_account(
    db: &Database,
    telegram_user_id: i64,
    env_index: usize,
    label: &str,
) -> Result<i64> {
    if let Some(row) = db
        .fetch_one(
            "SELECT id FROM accounts WHERE telegram_user_id = ? ORDER BY id LIMIT 1",
            &[Bind::I64(telegram_user_id)],
        )
        .await?
    {
        let id = json_i64(&row, "id").unwrap_or(1);
        db.execute(
            "UPDATE accounts SET label = ? WHERE id = ? AND (label IS NULL OR label <> ?)",
            &[text(label), Bind::I64(id), text(label)],
        )
        .await?;
        return Ok(id);
    }

    if env_index == 0 || env_index == 1 {
        let affected = db
            .execute(
                "UPDATE accounts SET telegram_user_id = ?, label = ? WHERE id = 1 AND telegram_user_id IS NULL",
                &[Bind::I64(telegram_user_id), text(label)],
            )
            .await?;
        if affected == 1 {
            return Ok(1);
        }
    }

    let row = db
        .fetch_one(
            "INSERT INTO accounts (label, telegram_user_id) VALUES (?, ?) RETURNING id",
            &[text(label), Bind::I64(telegram_user_id)],
        )
        .await?;
    Ok(row
        .as_ref()
        .and_then(|row| json_i64(row, "id"))
        .unwrap_or(1))
}

pub async fn set_metadata(db: &Database, key: &str, value: &str) -> Result<()> {
    db.execute(
        "INSERT INTO metadata (\"key\", value) VALUES (?, ?) ON CONFLICT (\"key\") DO UPDATE SET value = excluded.value",
        &[text(key), text(value)],
    )
    .await?;
    Ok(())
}

pub async fn get_metadata(db: &Database, key: &str) -> Result<Option<String>> {
    let row = db
        .fetch_one("SELECT value FROM metadata WHERE \"key\" = ?", &[text(key)])
        .await?;
    Ok(row.and_then(|row| json_str(&row, "value")))
}

/// Insert/update one chat. Only the fields supplied are written; a listener's
/// partial row cannot reset `is_forum`, `is_archived` or the description.
pub async fn upsert_chat(db: &Database, account_id: i64, chat: &ChatData) -> Result<()> {
    let now = util::now_naive();

    if chat.avatar_provided {
        let previous = db
            .fetch_one(
                "SELECT avatar_photo_id FROM chats WHERE account_id = ? AND id = ?",
                &[Bind::I64(account_id), Bind::I64(chat.id)],
            )
            .await?;
        let previous = previous.and_then(|row| json_i64(&row, "avatar_photo_id"));
        if previous != chat.avatar_photo_id {
            db.execute(
                "INSERT INTO avatar_history (account_id, chat_id, photo_id, seen_at) VALUES (?, ?, ?, ?)",
                &[
                    Bind::I64(account_id),
                    Bind::I64(chat.id),
                    Bind::opt_i64(chat.avatar_photo_id),
                    Bind::Date(now),
                ],
            )
            .await?;
        }
    }

    let reference = util::new_chat_ref();
    let deleted_at = if chat.account_deleted {
        Bind::Date(now)
    } else {
        Bind::NullDate
    };
    let forum_value = chat.is_forum.unwrap_or(0);
    let archived_value = chat.is_archived.unwrap_or(0);

    db.execute(
        "INSERT INTO chats (
            account_id, id, ref, type, title, username, first_name, last_name, phone,
            description, participants_count, is_forum, is_archived, last_synced_message_id,
            avatar_photo_id, account_deleted_at, updated_at
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, ?, ?, ?)
         ON CONFLICT (account_id, id) DO UPDATE SET
            type = excluded.type,
            title = COALESCE(excluded.title, chats.title),
            username = COALESCE(excluded.username, chats.username),
            first_name = COALESCE(excluded.first_name, chats.first_name),
            last_name = COALESCE(excluded.last_name, chats.last_name),
            phone = COALESCE(excluded.phone, chats.phone),
            description = COALESCE(excluded.description, chats.description),
            participants_count = COALESCE(excluded.participants_count, chats.participants_count),
            is_forum = CASE WHEN ? THEN excluded.is_forum ELSE chats.is_forum END,
            is_archived = CASE WHEN ? THEN excluded.is_archived ELSE chats.is_archived END,
            avatar_photo_id = CASE WHEN ? THEN excluded.avatar_photo_id ELSE chats.avatar_photo_id END,
            account_deleted_at = COALESCE(chats.account_deleted_at, excluded.account_deleted_at),
            updated_at = excluded.updated_at",
        &[
            Bind::I64(account_id),
            Bind::I64(chat.id),
            text(&reference),
            text(&chat.kind),
            opt_text(&chat.title),
            opt_text(&chat.username),
            opt_text(&chat.first_name),
            opt_text(&chat.last_name),
            opt_text(&chat.phone),
            opt_text(&chat.description),
            Bind::opt_i64(chat.participants_count),
            Bind::I64(forum_value),
            Bind::I64(archived_value),
            Bind::opt_i64(chat.avatar_photo_id),
            deleted_at,
            Bind::Date(now),
            Bind::Bool(chat.is_forum_provided),
            Bind::Bool(chat.is_archived_provided),
            Bind::Bool(chat.avatar_provided),
        ],
    )
    .await?;
    Ok(())
}

pub async fn upsert_user(db: &Database, user: &UserData) -> Result<()> {
    let now = util::now_naive();
    let deleted_at = if user.account_deleted {
        Bind::Date(now)
    } else {
        Bind::NullDate
    };
    db.execute(
        "INSERT INTO users (id, username, first_name, last_name, phone, is_bot, account_deleted_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (id) DO UPDATE SET
            username = COALESCE(excluded.username, users.username),
            first_name = COALESCE(excluded.first_name, users.first_name),
            last_name = COALESCE(excluded.last_name, users.last_name),
            phone = COALESCE(excluded.phone, users.phone),
            is_bot = excluded.is_bot,
            account_deleted_at = COALESCE(users.account_deleted_at, excluded.account_deleted_at),
            updated_at = excluded.updated_at",
        &[
            Bind::I64(user.id),
            opt_text(&user.username),
            opt_text(&user.first_name),
            opt_text(&user.last_name),
            opt_text(&user.phone),
            Bind::I64(if user.is_bot { 1 } else { 0 }),
            deleted_at,
            Bind::Date(now),
        ],
    )
    .await?;
    Ok(())
}

fn raw_json(raw: &Value) -> String {
    serde_json::to_string(raw).unwrap_or_else(|_| "{}".to_string())
}

/// Upsert one message. Text and formatting only move when the incoming state
/// carries an edit date (or the stored text is empty), so a re-scan of an
/// unchanged message never invents an edit and a stale read never clobbers a
/// newer edit.
pub async fn upsert_message(db: &Database, account_id: i64, message: &MessageData) -> Result<()> {
    let raw = raw_json(&message.raw_data);
    db.execute(
        "INSERT INTO messages (
            account_id, id, chat_id, sender_id, sender_name, date, text,
            reply_to_msg_id, reply_to_top_id, reply_to_text, forward_from_id,
            edit_date, edit_hide, raw_data, is_outgoing, is_pinned, is_deleted, deleted_at
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0, NULL)
         ON CONFLICT (account_id, chat_id, id) DO UPDATE SET
            sender_id = COALESCE(excluded.sender_id, messages.sender_id),
            sender_name = COALESCE(excluded.sender_name, messages.sender_name),
            date = excluded.date,
            text = CASE
                WHEN excluded.edit_date IS NOT NULL OR messages.text IS NULL THEN excluded.text
                ELSE messages.text
            END,
            reply_to_msg_id = COALESCE(excluded.reply_to_msg_id, messages.reply_to_msg_id),
            reply_to_top_id = COALESCE(excluded.reply_to_top_id, messages.reply_to_top_id),
            reply_to_text = COALESCE(excluded.reply_to_text, messages.reply_to_text),
            forward_from_id = COALESCE(excluded.forward_from_id, messages.forward_from_id),
            edit_date = excluded.edit_date,
            edit_hide = COALESCE(excluded.edit_hide, messages.edit_hide),
            raw_data = CASE
                WHEN excluded.edit_date IS NOT NULL OR messages.raw_data IS NULL THEN excluded.raw_data
                ELSE messages.raw_data
            END,
            is_outgoing = excluded.is_outgoing,
            is_pinned = excluded.is_pinned",
        &[
            Bind::I64(account_id),
            Bind::I64(message.id),
            Bind::I64(message.chat_id),
            Bind::opt_i64(message.sender_id),
            opt_text(&message.sender_name),
            Bind::Date(message.date),
            opt_text(&message.text),
            Bind::opt_i64(message.reply_to_msg_id),
            Bind::opt_i64(message.reply_to_top_id),
            opt_text(&message.reply_to_text),
            Bind::opt_i64(message.forward_from_id),
            Bind::opt_date(message.edit_date),
            Bind::opt_i64(message.edit_hide),
            text(&raw),
            Bind::I64(if message.is_outgoing { 1 } else { 0 }),
            Bind::I64(if message.is_pinned { 1 } else { 0 }),
        ],
    )
    .await?;
    Ok(())
}

pub async fn insert_messages_batch(
    db: &Database,
    account_id: i64,
    messages: &[MessageData],
) -> Result<()> {
    for message in messages {
        upsert_message(db, account_id, message).await?;
    }
    Ok(())
}

/// The frozen Python `message_versions.change_hash` payload. Every stored
/// version keeps this exact encoding; changing it would re-admit duplicates.
fn message_version_hash(
    chat_id: i64,
    message_id: i64,
    text_value: Option<&str>,
    date: NaiveDateTime,
) -> String {
    let encoded_text = match text_value {
        Some(value) => serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string()),
        None => "null".to_string(),
    };
    let date_text = format!(
        "{}.{:06}",
        date.format("%Y-%m-%dT%H:%M:%S"),
        date.and_utc().timestamp_subsec_micros()
    );
    let payload = format!(
        "{{\"chat_id\":{},\"date\":\"{}\",\"message_id\":{},\"text\":{}}}",
        chat_id, date_text, message_id, encoded_text
    );
    util::sha256_hex(payload.as_bytes())
}

async fn record_message_version(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
    text_value: Option<&str>,
    date: NaiveDateTime,
    entities: Option<&Value>,
    rich_message: Option<&Value>,
    source: &str,
) -> Result<()> {
    let hash = message_version_hash(chat_id, message_id, text_value, date);
    let entities_json = entities.and_then(|value| {
        if value.is_null() {
            None
        } else {
            serde_json::to_string(value).ok()
        }
    });
    let rich_json = rich_message.and_then(|value| {
        if value.is_null() {
            None
        } else {
            serde_json::to_string(value).ok()
        }
    });
    db.execute(
        "INSERT INTO message_versions (
            account_id, message_id, chat_id, text, date, change_hash, captured_at,
            entities, source, rich_message
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (account_id, change_hash) DO NOTHING",
        &[
            Bind::I64(account_id),
            Bind::I64(message_id),
            Bind::I64(chat_id),
            opt_text(&text_value.map(str::to_string)),
            Bind::Date(date),
            text(&hash),
            Bind::Date(util::now_naive()),
            Bind::opt_text(entities_json),
            text(source),
            Bind::opt_text(rich_json),
        ],
    )
    .await?;
    Ok(())
}

fn raw_formatting(raw: &Value, key: &str) -> Option<Value> {
    raw.get(key).cloned().filter(|value| !value.is_null())
}

/// Apply a live edit: write the superseded text to `message_versions` first,
/// then move the message to the new text and date. Returns one of the
/// `EDIT_*` outcome constants.
pub async fn apply_edit(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
    new_text: Option<String>,
    new_edit_date: Option<NaiveDateTime>,
    edit_hide: Option<i64>,
    new_raw_data: Value,
    source: &str,
) -> Result<String> {
    let row = match db
        .fetch_one(
            "SELECT text, date, edit_date, edit_hide, raw_data FROM messages
             WHERE account_id = ? AND chat_id = ? AND id = ?",
            &[
                Bind::I64(account_id),
                Bind::I64(chat_id),
                Bind::I64(message_id),
            ],
        )
        .await?
    {
        Some(row) => row,
        None => return Ok(EDIT_NOT_FOUND.to_string()),
    };

    let old_text = json_str(&row, "text");
    let old_date = json_date(&row, "date");
    let old_edit_date = json_date(&row, "edit_date");
    let old_edit_hide = json_i64(&row, "edit_hide");
    let old_raw = row
        .get("raw_data")
        .and_then(Value::as_str)
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or_else(|| Value::Object(Map::new()));

    let same_text = old_text == new_text;
    if same_text && new_edit_date == old_edit_date {
        return Ok(EDIT_NOOP.to_string());
    }
    if let (Some(_old), None) = (old_edit_date, new_edit_date) {
        if old_text != new_text {
            return Ok(EDIT_NOOP.to_string());
        }
    }
    if let (Some(old), Some(new)) = (old_edit_date, new_edit_date) {
        if new < old {
            return Ok(EDIT_NOOP.to_string());
        }
    }

    let version_date = match old_date {
        Some(date) => {
            if old_edit_hide == Some(1) {
                date
            } else {
                old_edit_date.unwrap_or(date)
            }
        }
        None => util::now_naive(),
    };
    let entities = raw_formatting(&old_raw, "entities");
    let rich = raw_formatting(&old_raw, "rich_message");
    record_message_version(
        db,
        account_id,
        chat_id,
        message_id,
        old_text.as_deref(),
        version_date,
        entities.as_ref(),
        rich.as_ref(),
        source,
    )
    .await?;

    let raw = raw_json(&new_raw_data);
    db.execute(
        "UPDATE messages SET text = ?, edit_date = ?, edit_hide = ?, raw_data = ?
         WHERE account_id = ? AND chat_id = ? AND id = ?",
        &[
            Bind::opt_text(new_text),
            Bind::opt_date(new_edit_date),
            Bind::opt_i64(edit_hide),
            text(&raw),
            Bind::I64(account_id),
            Bind::I64(chat_id),
            Bind::I64(message_id),
        ],
    )
    .await?;
    Ok(EDIT_APPLIED.to_string())
}

/// Soft-delete: keep the archive content and tombstone the row.
pub async fn mark_message_deleted(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
) -> Result<bool> {
    let affected = db
        .execute(
            "UPDATE messages SET is_deleted = 1, deleted_at = COALESCE(deleted_at, ?)
             WHERE account_id = ? AND chat_id = ? AND id = ?",
            &[
                Bind::Date(util::now_naive()),
                Bind::I64(account_id),
                Bind::I64(chat_id),
                Bind::I64(message_id),
            ],
        )
        .await?;
    Ok(affected > 0)
}

/// Hard-delete one message and its dependent rows.
pub async fn delete_message_cascade(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
) -> Result<bool> {
    let existed = db
        .fetch_one(
            "SELECT 1 AS present FROM messages WHERE account_id = ? AND chat_id = ? AND id = ?",
            &[
                Bind::I64(account_id),
                Bind::I64(chat_id),
                Bind::I64(message_id),
            ],
        )
        .await?
        .is_some();

    for statement in [
        "DELETE FROM message_versions WHERE account_id = ? AND chat_id = ? AND message_id = ?",
        "DELETE FROM message_snapshots WHERE account_id = ? AND chat_id = ? AND message_id = ?",
        "DELETE FROM media_versions WHERE account_id = ? AND chat_id = ? AND message_id = ?",
        "DELETE FROM media WHERE account_id = ? AND chat_id = ? AND message_id = ?",
        "DELETE FROM reaction_history WHERE account_id = ? AND chat_id = ? AND message_id = ?",
        "DELETE FROM reactions WHERE account_id = ? AND chat_id = ? AND message_id = ?",
        "DELETE FROM messages WHERE account_id = ? AND chat_id = ? AND id = ?",
    ] {
        db.execute(
            statement,
            &[
                Bind::I64(account_id),
                Bind::I64(chat_id),
                Bind::I64(message_id),
            ],
        )
        .await?;
    }
    Ok(existed)
}

/// Charge one permanent pending-media failure (message or media gone).
///
/// A media id repeats across accounts, so the update is account-scoped. The
/// drain's `MEDIA_MAX_DOWNLOAD_ATTEMPTS` selection stops re-reading these rows
/// long before the counter could overflow.
pub async fn increment_media_download_attempts(
    db: &Database,
    account_id: i64,
    media_id: &str,
) -> Result<()> {
    db.execute(
        "UPDATE media SET download_attempts = COALESCE(download_attempts, 0) + 1 \
         WHERE account_id = ? AND id = ?",
        &[Bind::I64(account_id), text(media_id)],
    )
    .await?;
    Ok(())
}

/// The failed-download counter of one media row, account-scoped like the id.
///
/// Media ids repeat across accounts (`{chat}_{msg}_{type}`), so the account is
/// part of the lookup. `None` means no row exists yet.
pub async fn get_media_download_attempts(
    db: &Database,
    account_id: i64,
    media_id: &str,
) -> Result<Option<i64>> {
    let row = db
        .fetch_one(
            "SELECT COALESCE(download_attempts, 0) AS download_attempts \
             FROM media WHERE account_id = ? AND id = ?",
            &[Bind::I64(account_id), text(media_id)],
        )
        .await?;
    Ok(row.and_then(|row| json_i64(&row, "download_attempts")))
}

/// Store one media row, preserving an earlier file's path/name/hash when this
/// writer only knows the metadata (the Python COALESCE contract).
///
/// `download_attempts` follows the same presence rule: a success resets it,
/// a failed download carries `previous + 1`, and a metadata/filtered/oversize
/// row (no download outcome) leaves the stored counter alone.
pub async fn upsert_media(db: &Database, account_id: i64, media: &MediaRow) -> Result<()> {
    db.execute(
        "INSERT INTO media (
            account_id, id, message_id, chat_id, type, file_name, file_path, file_size,
            mime_type, width, height, duration, content_hash, downloaded,
            download_attempts, skip_reason, download_date, telegram_file_id
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (account_id, id) DO UPDATE SET
            message_id = excluded.message_id,
            chat_id = excluded.chat_id,
            type = excluded.type,
            file_name = COALESCE(excluded.file_name, media.file_name),
            file_path = COALESCE(excluded.file_path, media.file_path),
            file_size = COALESCE(excluded.file_size, media.file_size),
            mime_type = COALESCE(excluded.mime_type, media.mime_type),
            width = COALESCE(excluded.width, media.width),
            height = COALESCE(excluded.height, media.height),
            duration = COALESCE(excluded.duration, media.duration),
            content_hash = COALESCE(excluded.content_hash, media.content_hash),
            downloaded = excluded.downloaded,
            download_attempts = CASE
                WHEN excluded.downloaded = 1 THEN 0
                WHEN excluded.download_attempts > 0 THEN excluded.download_attempts
                ELSE COALESCE(media.download_attempts, 0)
            END,
            skip_reason = COALESCE(excluded.skip_reason, CASE WHEN excluded.downloaded = 1 THEN NULL ELSE media.skip_reason END),
            download_date = COALESCE(excluded.download_date, media.download_date),
            telegram_file_id = COALESCE(excluded.telegram_file_id, media.telegram_file_id)",
        &[
            Bind::I64(account_id),
            text(&media.id),
            Bind::I64(media.message_id),
            Bind::I64(media.chat_id),
            text(&media.kind),
            opt_text(&media.file_name),
            opt_text(&media.file_path),
            Bind::opt_i64(media.file_size),
            opt_text(&media.mime_type),
            Bind::opt_i64(media.width),
            Bind::opt_i64(media.height),
            Bind::opt_i64(media.duration),
            opt_text(&media.content_hash),
            Bind::I64(if media.downloaded { 1 } else { 0 }),
            Bind::I64(media.download_attempts),
            opt_text(&media.skip_reason),
            Bind::opt_date(media.download_date),
            opt_text(&media.telegram_file_id),
        ],
    )
    .await?;
    Ok(())
}

/// Delete the media rows of a message (used by skip-media cleanup / edit
/// replacement paths).
pub async fn delete_media_rows(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
) -> Result<u64> {
    let rows = db
        .execute(
            "DELETE FROM media WHERE account_id = ? AND chat_id = ? AND message_id = ?",
            &[
                Bind::I64(account_id),
                Bind::I64(chat_id),
                Bind::I64(message_id),
            ],
        )
        .await?;
    Ok(rows)
}

/// Reconcile one message's reaction snapshot. Aggregates only, like Python:
/// one row per emoji, tombstoned with `removed_at` when it disappeared.
pub async fn reconcile_reactions(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
    observed: &[ReactionEntry],
    source: &str,
) -> Result<bool> {
    let exists = db
        .fetch_one(
            "SELECT 1 AS present FROM messages WHERE account_id = ? AND chat_id = ? AND id = ?",
            &[
                Bind::I64(account_id),
                Bind::I64(chat_id),
                Bind::I64(message_id),
            ],
        )
        .await?;
    if exists.is_none() {
        return Ok(false);
    }

    let existing_rows = db
        .fetch_all(
            "SELECT id, emoji, count, removed_at FROM reactions
             WHERE account_id = ? AND message_id = ? AND chat_id = ? ORDER BY id",
            &[
                Bind::I64(account_id),
                Bind::I64(message_id),
                Bind::I64(chat_id),
            ],
        )
        .await?;

    #[derive(Default)]
    struct Existing {
        ids: Vec<i64>,
        count: i64,
        removed: bool,
    }
    let mut by_emoji: std::collections::HashMap<String, Existing> = Default::default();
    for row in &existing_rows {
        let id = json_i64(row, "id").unwrap_or(0);
        let emoji = json_str(row, "emoji").unwrap_or_default();
        if emoji.is_empty() {
            continue;
        }
        let entry = by_emoji.entry(emoji).or_default();
        entry.ids.push(id);
        entry.count = entry.count.max(json_i64(row, "count").unwrap_or(0));
        if !row.get("removed_at").map(Value::is_null).unwrap_or(true) {
            entry.removed = true;
        }
    }

    let mut desired: std::collections::HashMap<String, i64> = Default::default();
    for entry in observed {
        if entry.count <= 0 || entry.emoji.is_empty() {
            continue;
        }
        *desired.entry(entry.emoji.clone()).or_insert(0) += entry.count;
    }

    let now = util::now_naive();
    let mut changed = false;

    for (emoji, count) in &desired {
        if let Some(existing) = by_emoji.get(emoji) {
            if existing.count != *count || existing.removed {
                if let Some(id) = existing.ids.first() {
                    db.execute(
                        "UPDATE reactions SET count = ?, user_id = NULL, removed_at = NULL WHERE id = ?",
                        &[Bind::I64(*count), Bind::I64(*id)],
                    )
                    .await?;
                    changed = true;
                }
            }
            for id in existing.ids.iter().skip(1) {
                db.execute("DELETE FROM reactions WHERE id = ?", &[Bind::I64(*id)])
                    .await?;
                changed = true;
            }
        } else {
            db.execute(
                "INSERT INTO reactions (account_id, message_id, chat_id, emoji, user_id, count, created_at, removed_at)
                 VALUES (?, ?, ?, ?, NULL, ?, ?, NULL)",
                &[
                    Bind::I64(account_id),
                    Bind::I64(message_id),
                    Bind::I64(chat_id),
                    text(emoji),
                    Bind::I64(*count),
                    Bind::Date(now),
                ],
            )
            .await?;
            changed = true;
        }
    }

    for (emoji, existing) in &by_emoji {
        if desired.contains_key(emoji) {
            continue;
        }
        if let Some(id) = existing.ids.first() {
            db.execute(
                "UPDATE reactions SET count = ?, user_id = NULL, removed_at = COALESCE(removed_at, ?) WHERE id = ?",
                &[Bind::I64(existing.count), Bind::Date(now), Bind::I64(*id)],
            )
            .await?;
            changed = true;
        }
        for id in existing.ids.iter().skip(1) {
            db.execute("DELETE FROM reactions WHERE id = ?", &[Bind::I64(*id)])
                .await?;
            changed = true;
        }
    }

    let history_rows = db
        .fetch_all(
            "SELECT emoji, count FROM reaction_history
             WHERE account_id = ? AND chat_id = ? AND message_id = ? ORDER BY id",
            &[
                Bind::I64(account_id),
                Bind::I64(chat_id),
                Bind::I64(message_id),
            ],
        )
        .await?;
    let mut newest: std::collections::HashMap<String, i64> = Default::default();
    for row in &history_rows {
        if let (Some(emoji), Some(count)) = (json_str(row, "emoji"), json_i64(row, "count")) {
            newest.insert(emoji, count);
        }
    }

    let mut emojis: Vec<String> = by_emoji.keys().cloned().collect();
    for emoji in desired.keys() {
        if !by_emoji.contains_key(emoji) {
            emojis.push(emoji.clone());
        }
    }
    emojis.sort();
    emojis.dedup();
    for emoji in emojis {
        let count = desired.get(&emoji).copied().unwrap_or(0);
        let previous = newest.get(&emoji).copied();
        if previous == Some(count) {
            continue;
        }
        if previous.is_none() && count == 0 {
            continue;
        }
        db.execute(
            "INSERT INTO reaction_history (account_id, chat_id, message_id, emoji, count, previous_count, observed_at, source)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            &[
                Bind::I64(account_id),
                Bind::I64(chat_id),
                Bind::I64(message_id),
                text(&emoji),
                Bind::I64(count),
                Bind::opt_i64(previous),
                Bind::Date(now),
                text(source),
            ],
        )
        .await?;
        changed = true;
    }

    Ok(changed)
}

/// Sync the full pinned set: unpin everything, then pin the listed ids.
pub async fn sync_pinned_messages(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    pinned_ids: &[i64],
) -> Result<()> {
    db.execute(
        "UPDATE messages SET is_pinned = 0 WHERE account_id = ? AND chat_id = ? AND is_pinned = 1",
        &[Bind::I64(account_id), Bind::I64(chat_id)],
    )
    .await?;
    if !pinned_ids.is_empty() {
        let placeholders = vec!["?"; pinned_ids.len()].join(",");
        let mut binds: Vec<Bind> = vec![Bind::I64(account_id), Bind::I64(chat_id)];
        binds.extend(pinned_ids.iter().copied().map(Bind::I64));
        let sql = format!(
            "UPDATE messages SET is_pinned = 1 WHERE account_id = ? AND chat_id = ? AND id IN ({placeholders})"
        );
        db.execute(&sql, &binds).await?;
    }
    Ok(())
}

pub async fn update_message_pinned(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
    pinned: bool,
) -> Result<()> {
    db.execute(
        "UPDATE messages SET is_pinned = ? WHERE account_id = ? AND chat_id = ? AND id = ?",
        &[
            Bind::I64(if pinned { 1 } else { 0 }),
            Bind::I64(account_id),
            Bind::I64(chat_id),
            Bind::I64(message_id),
        ],
    )
    .await?;
    Ok(())
}

pub async fn upsert_forum_topic(
    db: &Database,
    account_id: i64,
    topic: &ForumTopicRow,
) -> Result<()> {
    db.execute(
        "INSERT INTO forum_topics (
            account_id, id, chat_id, title, icon_color, icon_emoji_id, icon_emoji,
            is_closed, is_pinned, is_hidden, date, created_at, updated_at
         ) VALUES (?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (account_id, chat_id, id) DO UPDATE SET
            title = excluded.title,
            icon_color = excluded.icon_color,
            icon_emoji_id = COALESCE(excluded.icon_emoji_id, forum_topics.icon_emoji_id),
            is_closed = excluded.is_closed,
            is_pinned = excluded.is_pinned,
            is_hidden = excluded.is_hidden,
            date = COALESCE(excluded.date, forum_topics.date),
            updated_at = excluded.updated_at",
        &[
            Bind::I64(account_id),
            Bind::I64(topic.id),
            Bind::I64(topic.chat_id),
            text(&topic.title),
            Bind::opt_i64(topic.icon_color),
            Bind::opt_i64(topic.icon_emoji_id),
            Bind::I64(if topic.is_closed { 1 } else { 0 }),
            Bind::I64(if topic.is_pinned { 1 } else { 0 }),
            Bind::I64(if topic.is_hidden { 1 } else { 0 }),
            Bind::opt_date(topic.date),
            Bind::Date(util::now_naive()),
            Bind::Date(util::now_naive()),
        ],
    )
    .await?;
    Ok(())
}

pub async fn cleanup_forum_topics(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    keep_ids: &[i64],
) -> Result<()> {
    if keep_ids.is_empty() {
        return Ok(());
    }
    let placeholders = vec!["?"; keep_ids.len()].join(",");
    let mut binds: Vec<Bind> = vec![Bind::I64(account_id), Bind::I64(chat_id)];
    binds.extend(keep_ids.iter().copied().map(Bind::I64));
    let sql = format!(
        "DELETE FROM forum_topics WHERE account_id = ? AND chat_id = ? AND id NOT IN ({placeholders})"
    );
    db.execute(&sql, &binds).await?;
    Ok(())
}

pub async fn upsert_chat_folder(
    db: &Database,
    account_id: i64,
    folder_id: i64,
    title: &str,
    emoticon: Option<&str>,
    sort_order: i64,
) -> Result<()> {
    db.execute(
        "INSERT INTO chat_folders (account_id, id, title, emoticon, sort_order, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (account_id, id) DO UPDATE SET
            title = excluded.title,
            emoticon = excluded.emoticon,
            sort_order = excluded.sort_order,
            updated_at = excluded.updated_at",
        &[
            Bind::I64(account_id),
            Bind::I64(folder_id),
            text(title),
            Bind::opt_text(emoticon.map(str::to_string)),
            Bind::I64(sort_order),
            Bind::Date(util::now_naive()),
            Bind::Date(util::now_naive()),
        ],
    )
    .await?;
    Ok(())
}

pub async fn sync_folder_members(
    db: &Database,
    account_id: i64,
    folder_id: i64,
    chat_ids: &[i64],
) -> Result<()> {
    db.execute(
        "DELETE FROM chat_folder_members WHERE account_id = ? AND folder_id = ?",
        &[Bind::I64(account_id), Bind::I64(folder_id)],
    )
    .await?;
    for chat_id in chat_ids {
        db.execute(
            "INSERT INTO chat_folder_members (account_id, folder_id, chat_id) VALUES (?, ?, ?)
             ON CONFLICT (account_id, folder_id, chat_id) DO NOTHING",
            &[
                Bind::I64(account_id),
                Bind::I64(folder_id),
                Bind::I64(*chat_id),
            ],
        )
        .await?;
    }
    Ok(())
}

pub async fn cleanup_stale_folders(
    db: &Database,
    account_id: i64,
    active_ids: &[i64],
) -> Result<()> {
    if active_ids.is_empty() {
        db.execute(
            "DELETE FROM chat_folder_members WHERE account_id = ?",
            &[Bind::I64(account_id)],
        )
        .await?;
        db.execute(
            "DELETE FROM chat_folders WHERE account_id = ?",
            &[Bind::I64(account_id)],
        )
        .await?;
        return Ok(());
    }
    let placeholders = vec!["?"; active_ids.len()].join(",");
    let mut binds: Vec<Bind> = vec![Bind::I64(account_id)];
    binds.extend(active_ids.iter().copied().map(Bind::I64));
    let sql = format!(
        "DELETE FROM chat_folder_members WHERE account_id = ? AND folder_id NOT IN ({placeholders})"
    );
    db.execute(&sql, &binds).await?;
    let sql =
        format!("DELETE FROM chat_folders WHERE account_id = ? AND id NOT IN ({placeholders})");
    db.execute(&sql, &binds).await?;
    Ok(())
}

pub async fn get_chats_for_folder(db: &Database, account_id: i64) -> Result<Vec<FolderChat>> {
    let rows = db
        .fetch_all(
            "SELECT c.id, c.type, c.is_archived, u.is_bot
             FROM chats c LEFT JOIN users u ON u.id = c.id
             WHERE c.account_id = ?",
            &[Bind::I64(account_id)],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| FolderChat {
            id: json_i64(row, "id").unwrap_or(0),
            kind: json_str(row, "type").unwrap_or_default(),
            is_bot: json_i64(row, "is_bot").unwrap_or(0) != 0,
            is_archived: json_i64(row, "is_archived").unwrap_or(0) != 0,
        })
        .collect())
}

pub async fn get_tracked_chat_ids(db: &Database, account_id: i64) -> Result<Vec<i64>> {
    let rows = db
        .fetch_all(
            "SELECT id FROM chats WHERE account_id = ? ORDER BY id",
            &[Bind::I64(account_id)],
        )
        .await?;
    Ok(rows.iter().filter_map(|row| json_i64(row, "id")).collect())
}

pub async fn get_chat_ids_with_messages(db: &Database, account_id: i64) -> Result<Vec<i64>> {
    let rows = db
        .fetch_all(
            "SELECT c.id FROM chats c
             WHERE c.account_id = ?
               AND EXISTS (SELECT 1 FROM messages m WHERE m.account_id = c.account_id AND m.chat_id = c.id)
             ORDER BY c.id",
            &[Bind::I64(account_id)],
        )
        .await?;
    Ok(rows.iter().filter_map(|row| json_i64(row, "id")).collect())
}

pub async fn get_last_message_id(db: &Database, account_id: i64, chat_id: i64) -> Result<i64> {
    let row = db
        .fetch_one(
            "SELECT last_message_id FROM sync_status WHERE account_id = ? AND chat_id = ?",
            &[Bind::I64(account_id), Bind::I64(chat_id)],
        )
        .await?;
    Ok(row
        .and_then(|row| json_i64(&row, "last_message_id"))
        .unwrap_or(0))
}

/// Resolve a peerless deletion event's message to its chat. Only non-channel
/// chats are considered: Telegram omits the peer exactly for private chats and
/// basic groups, and matching a channel id there would tombstone a message that
/// was never deleted.
pub async fn resolve_message_chat_id(
    db: &Database,
    account_id: i64,
    message_id: i64,
) -> Result<Option<i64>> {
    let rows = db
        .fetch_all(
            "SELECT DISTINCT chat_id FROM messages
             WHERE account_id = ? AND id = ? AND chat_id > -1000000000001",
            &[Bind::I64(account_id), Bind::I64(message_id)],
        )
        .await?;
    let ids: Vec<i64> = rows
        .iter()
        .filter_map(|row| json_i64(row, "chat_id"))
        .collect();
    if ids.len() == 1 {
        Ok(Some(ids[0]))
    } else {
        Ok(None)
    }
}

pub async fn update_sync_status(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    last_message_id: i64,
    message_count: i64,
) -> Result<()> {
    db.execute(
        "INSERT INTO sync_status (account_id, chat_id, last_message_id, last_sync_date, message_count)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (account_id, chat_id) DO UPDATE SET
            last_message_id = CASE
                WHEN excluded.last_message_id > sync_status.last_message_id THEN excluded.last_message_id
                ELSE sync_status.last_message_id
            END,
            last_sync_date = excluded.last_sync_date,
            message_count = sync_status.message_count + excluded.message_count",
        &[
            Bind::I64(account_id),
            Bind::I64(chat_id),
            Bind::I64(last_message_id),
            Bind::Date(util::now_naive()),
            Bind::I64(message_count),
        ],
    )
    .await?;
    db.execute(
        "UPDATE chats SET
            last_synced_message_id = CASE
                WHEN ? > last_synced_message_id THEN ? ELSE last_synced_message_id
            END,
            updated_at = ?
         WHERE account_id = ? AND id = ?",
        &[
            Bind::I64(last_message_id),
            Bind::I64(last_message_id),
            Bind::Date(util::now_naive()),
            Bind::I64(account_id),
            Bind::I64(chat_id),
        ],
    )
    .await?;
    Ok(())
}

pub async fn get_earliest_message_id(db: &Database, account_id: i64, chat_id: i64) -> Result<i64> {
    let row = db
        .fetch_one(
            "SELECT MIN(id) AS earliest FROM messages WHERE account_id = ? AND chat_id = ?",
            &[Bind::I64(account_id), Bind::I64(chat_id)],
        )
        .await?;
    Ok(row.and_then(|row| json_i64(&row, "earliest")).unwrap_or(0))
}

pub async fn detect_message_gaps(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    threshold: i64,
) -> Result<Vec<(i64, i64, i64)>> {
    let rows = db
        .fetch_all(
            "SELECT gap_start, gap_end, gap_size FROM (
                SELECT
                    LAG(id) OVER (ORDER BY id) AS gap_start,
                    id AS gap_end,
                    id - LAG(id) OVER (ORDER BY id) AS gap_size
                FROM messages
                WHERE chat_id = ? AND account_id = ?
             ) gaps
             WHERE gap_size > ?
             ORDER BY gap_start",
            &[
                Bind::I64(chat_id),
                Bind::I64(account_id),
                Bind::I64(threshold),
            ],
        )
        .await?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            Some((
                json_i64(row, "gap_start")?,
                json_i64(row, "gap_end")?,
                json_i64(row, "gap_size")?,
            ))
        })
        .collect())
}

/// Rows the deletion/edit sync compares against Telegram.
pub async fn get_messages_sync_rows(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    since: Option<NaiveDateTime>,
) -> Result<Vec<SyncRow>> {
    let mut sql = String::from(
        "SELECT id, text, date, edit_date, edit_hide, raw_data FROM messages
         WHERE account_id = ? AND chat_id = ?",
    );
    let mut binds = vec![Bind::I64(account_id), Bind::I64(chat_id)];
    if let Some(since) = since {
        sql.push_str(" AND date >= ?");
        binds.push(Bind::Date(since));
    }
    sql.push_str(" ORDER BY id");
    let rows = db.fetch_all(&sql, &binds).await?;
    Ok(rows
        .iter()
        .map(|row| SyncRow {
            id: json_i64(row, "id").unwrap_or(0),
            text: json_str(row, "text"),
            date: json_date(row, "date"),
            edit_date: json_date(row, "edit_date"),
            edit_hide: json_i64(row, "edit_hide"),
            raw_data: row
                .get("raw_data")
                .and_then(Value::as_str)
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .unwrap_or_else(|| Value::Object(Map::new())),
        })
        .collect())
}

/// Messages whose YouTube preview rows a previous release downloaded.
pub async fn get_webpage_document_rows(
    db: &Database,
    account_id: i64,
) -> Result<Vec<(i64, i64, String)>> {
    let rows = db
        .fetch_all(
            "SELECT message_id, chat_id, file_path FROM media
             WHERE account_id = ? AND type = 'webpage' AND downloaded = 1
               AND mime_type IS NOT NULL AND file_path IS NOT NULL",
            &[Bind::I64(account_id)],
        )
        .await?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            Some((
                json_i64(row, "message_id")?,
                json_i64(row, "chat_id")?,
                json_str(row, "file_path")?,
            ))
        })
        .collect())
}

/// Rows `backfill-details` re-reads: payload kinds and unknown edit flags.
pub async fn get_backfill_rows(
    db: &Database,
    account_id: i64,
    chat_id: Option<i64>,
    limit: usize,
) -> Result<Vec<BackfillRow>> {
    let mut sql = String::from(
        "SELECT chat_id, id, raw_data, edit_date, edit_hide FROM messages
         WHERE account_id = ?
           AND (COALESCE(raw_data, '') NOT LIKE '%\"media_payload_keys_backfilled\"%'
                OR (edit_date IS NOT NULL AND edit_hide IS NULL))",
    );
    let mut binds = vec![Bind::I64(account_id)];
    if let Some(chat_id) = chat_id {
        sql.push_str(" AND chat_id = ?");
        binds.push(Bind::I64(chat_id));
    }
    sql.push_str(" ORDER BY chat_id, id");
    if limit > 0 {
        sql.push_str(" LIMIT ?");
        binds.push(Bind::I64(limit as i64));
    }
    let rows = db.fetch_all(&sql, &binds).await?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let raw = row
                .get("raw_data")
                .and_then(Value::as_str)
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
                .unwrap_or_else(|| Value::Object(Map::new()));
            Some(BackfillRow {
                chat_id: json_i64(row, "chat_id")?,
                id: json_i64(row, "id")?,
                raw_data: raw,
                edit_date: json_date(row, "edit_date"),
                edit_hide: json_i64(row, "edit_hide"),
            })
        })
        .collect())
}

pub async fn update_backfill_payload(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
    raw_data: &Value,
    edit_hide: Option<i64>,
) -> Result<()> {
    let raw = raw_json(raw_data);
    db.execute(
        "UPDATE messages SET raw_data = ?, edit_hide = COALESCE(?, edit_hide)
         WHERE account_id = ? AND chat_id = ? AND id = ?",
        &[
            text(&raw),
            Bind::opt_i64(edit_hide),
            Bind::I64(account_id),
            Bind::I64(chat_id),
            Bind::I64(message_id),
        ],
    )
    .await?;
    Ok(())
}

/// Everything the viewer's cached statistics map carries.
pub async fn calculate_statistics(db: &Database, storage_path: &std::path::Path) -> Result<Value> {
    let chat_count = db.scalar_i64("SELECT count(*) FROM chats", &[]).await?;
    let message_count = db.scalar_i64("SELECT count(*) FROM messages", &[]).await?;

    let message_rows = db
        .fetch_all(
            "SELECT account_id, chat_id, count(*) AS message_count FROM messages
             GROUP BY account_id, chat_id",
            &[],
        )
        .await?;
    let mut per_chat_messages = Map::new();
    for row in &message_rows {
        if let (Some(account_id), Some(chat_id), Some(count)) = (
            json_i64(row, "account_id"),
            json_i64(row, "chat_id"),
            json_i64(row, "message_count"),
        ) {
            per_chat_messages.insert(format!("{account_id}:{chat_id}"), json!(count));
        }
    }

    let media_rows = db
        .fetch_all(
            "SELECT account_id, chat_id, count(id) AS media_count, COALESCE(SUM(file_size), 0) AS media_bytes
             FROM media WHERE downloaded = 1 GROUP BY account_id, chat_id",
            &[],
        )
        .await?;
    let mut per_chat_media_counts = Map::new();
    let mut per_chat_media_bytes = Map::new();
    let mut media_count = 0i64;
    let mut db_total_bytes = 0i64;
    for row in &media_rows {
        let count = json_i64(row, "media_count").unwrap_or(0);
        let bytes = json_i64(row, "media_bytes").unwrap_or(0);
        media_count += count;
        db_total_bytes += bytes;
        if let Some(chat_id) = json_i64(row, "chat_id") {
            let account_id = json_i64(row, "account_id").unwrap_or(1);
            per_chat_media_counts.insert(format!("{account_id}:{chat_id}"), json!(count));
            per_chat_media_bytes.insert(format!("{account_id}:{chat_id}"), json!(bytes));
        }
    }

    let disk_size = util::dir_size(storage_path);
    let total_bytes = if disk_size == 0 && media_count > 0 {
        db_total_bytes
    } else {
        disk_size as i64
    };

    Ok(json!({
        "chats": chat_count,
        "messages": message_count,
        "media_files": media_count,
        "total_size_mb": round2(total_bytes as f64 / (1024.0 * 1024.0)),
        "per_account_chat_message_counts": per_chat_messages,
        "per_account_chat_media_counts": per_chat_media_counts,
        "per_account_chat_media_bytes": per_chat_media_bytes,
    }))
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// Persist the statistics map exactly the way Python's status command reads it.
pub async fn store_statistics(db: &Database, stats: &Value) -> Result<()> {
    set_metadata(db, "cached_stats", &raw_json(stats)).await?;
    set_metadata(
        db,
        "stats_calculated_at",
        &util::format_naive(&util::now_naive()),
    )
    .await?;
    Ok(())
}

/// Delete a chat and every row that belongs to it. Used when an operator both
/// excludes a chat and asks for existing rows to be removed.
pub async fn delete_chat_and_related_data(
    db: &Database,
    account_id: i64,
    chat_id: i64,
) -> Result<()> {
    for statement in [
        "DELETE FROM sync_status WHERE account_id = ? AND chat_id = ?",
        "DELETE FROM forum_topics WHERE account_id = ? AND chat_id = ?",
        "DELETE FROM chat_folder_members WHERE account_id = ? AND chat_id = ?",
        "DELETE FROM avatar_history WHERE account_id = ? AND chat_id = ?",
        "DELETE FROM message_versions WHERE account_id = ? AND chat_id = ?",
        "DELETE FROM message_snapshots WHERE account_id = ? AND chat_id = ?",
        "DELETE FROM media_versions WHERE account_id = ? AND chat_id = ?",
        "DELETE FROM media WHERE account_id = ? AND chat_id = ?",
        "DELETE FROM reaction_history WHERE account_id = ? AND chat_id = ?",
        "DELETE FROM reactions WHERE account_id = ? AND chat_id = ?",
        "DELETE FROM messages WHERE account_id = ? AND chat_id = ?",
        "DELETE FROM chats WHERE account_id = ? AND id = ?",
    ] {
        db.execute(statement, &[Bind::I64(account_id), Bind::I64(chat_id)])
            .await?;
    }
    Ok(())
}

/// True when the account intends to capture this chat. Mirrors
/// `Config.should_backup_chat`: excludes win, include lists are allow-lists,
/// otherwise the type filter decides. Folder membership is empty here; the
/// scheduled sweep passes its per-run resolved folders to
/// [`should_backup_chat_with_folders`].
pub fn should_backup_chat(cfg: &crate::config::Config, chat: &ChatData) -> bool {
    should_backup_chat_with_folders(cfg, chat, &crate::config::FolderIncludeChatIds::default())
}

/// [`should_backup_chat`] with this run's resolved `*_INCLUDE_FOLDER_IDS`
/// membership. A configured folder id turns its scope into an allow-list,
/// exactly like the matching `*_INCLUDE_CHAT_IDS` value (Python
/// `AccountFilters.should_backup_chat`).
pub fn should_backup_chat_with_folders(
    cfg: &crate::config::Config,
    chat: &ChatData,
    folders: &crate::config::FolderIncludeChatIds,
) -> bool {
    let is_bot = chat.kind == "private" && chat.is_bot;
    let is_user = chat.kind == "private" && !chat.is_bot;
    let is_group = chat.kind == "group" || chat.kind == "supergroup";
    let is_channel = chat.kind == "channel";
    should_backup_chat_parts(cfg, chat.id, is_user, is_group, is_channel, is_bot, folders)
}

pub fn should_backup_chat_parts(
    cfg: &crate::config::Config,
    chat_id: i64,
    is_user: bool,
    is_group: bool,
    is_channel: bool,
    is_bot: bool,
    folders: &crate::config::FolderIncludeChatIds,
) -> bool {
    use crate::config::FolderScope;

    if cfg.whitelist_mode {
        return cfg.chat_ids.contains(&chat_id);
    }
    if cfg.global_exclude_ids.contains(&chat_id) {
        return false;
    }
    if (is_user || is_bot) && cfg.private_exclude_ids.contains(&chat_id) {
        return false;
    }
    if is_group && cfg.groups_exclude_ids.contains(&chat_id) {
        return false;
    }
    if is_channel && cfg.channels_exclude_ids.contains(&chat_id) {
        return false;
    }
    // A configured folder id makes its scope an allow-list even when the
    // resolved membership is empty (an unknown/deleted folder admits nothing).
    if !cfg.global_include_ids.is_empty() || !cfg.global_include_folder_ids.is_empty() {
        return cfg.global_include_ids.contains(&chat_id)
            || folders.admits(FolderScope::Global, chat_id);
    }
    if (is_user || is_bot)
        && (!cfg.private_include_ids.is_empty() || !cfg.private_include_folder_ids.is_empty())
    {
        return cfg.private_include_ids.contains(&chat_id)
            || folders.admits(FolderScope::Private, chat_id);
    }
    if is_group && (!cfg.groups_include_ids.is_empty() || !cfg.groups_include_folder_ids.is_empty())
    {
        return cfg.groups_include_ids.contains(&chat_id)
            || folders.admits(FolderScope::Groups, chat_id);
    }
    if is_channel
        && (!cfg.channels_include_ids.is_empty() || !cfg.channels_include_folder_ids.is_empty())
    {
        return cfg.channels_include_ids.contains(&chat_id)
            || folders.admits(FolderScope::Channels, chat_id);
    }
    if is_bot && cfg.chat_types.iter().any(|value| value.as_str() == "bots") {
        return true;
    }
    if is_user
        && cfg
            .chat_types
            .iter()
            .any(|value| value.as_str() == "private")
    {
        return true;
    }
    if is_group
        && cfg
            .chat_types
            .iter()
            .any(|value| value.as_str() == "groups")
    {
        return true;
    }
    if is_channel
        && cfg
            .chat_types
            .iter()
            .any(|value| value.as_str() == "channels")
    {
        return true;
    }
    false
}

pub fn should_skip_topic(cfg: &crate::config::Config, chat_id: i64, topic_id: Option<i64>) -> bool {
    let Some(topics) = cfg.skip_topic_ids.get(&chat_id) else {
        return false;
    };
    match topic_id {
        None => topics.contains(&1),
        Some(topic) => topics.contains(&topic),
    }
}

/// Small JSON helpers used by both capture lanes.
pub fn raw_bool(raw: &Value, key: &str) -> bool {
    json_bool(raw, key)
}

/// A non-empty string from a JSON object.
pub fn raw_string(raw: &Value, key: &str) -> Option<String> {
    json_str(raw, key)
}
