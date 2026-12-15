use crate::{Error, Result, record::Record};
use axum::http::StatusCode;
use serde_json::Value;
use ta_db::Database;
use ta_scope::ChatScope;

// Both drivers accept numbered parameters. Keep the statement and its bindings
// together, letting SQLx type-check each concrete driver independently.
macro_rules! fetch {
    ($db:expr, $query:expr, $method:ident) => {
        match $db {
            Database::Sqlite(pool) => $query.$method(pool).await,
            Database::Postgres(pool) => $query.$method(pool).await,
        }
    };
}
pub(crate) use fetch;

#[derive(Default)]
pub(crate) struct Server {
    pub name: Option<String>,
    pub version: Option<String>,
}

pub(crate) async fn server(db: &Database) -> Result<Server> {
    let raw: Option<String> = fetch!(
        db,
        sqlx::query_scalar("SELECT value FROM app_settings WHERE key = 'transcription.server'"),
        fetch_optional
    )?;
    let value: Value = raw
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let field = |name: &str| match &value[name] {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) if n.as_f64() != Some(0.0) => Some(n.to_string()),
        _ => None,
    };
    Ok(Server {
        name: field("name"),
        version: field("version"),
    })
}

#[derive(sqlx::FromRow)]
pub(crate) struct Media {
    pub account_id: i64,
    pub id: String,
    pub kind: Option<String>,
    pub mime_type: Option<String>,
    pub downloaded: i32,
    pub content_hash: Option<String>,
    chat_id: i64,
    #[sqlx(default)]
    chat_ref: Option<String>,
}

pub(crate) async fn visible_media(
    db: &Database,
    id: &str,
    scope: &ChatScope,
) -> Result<Vec<Media>> {
    let rows: Vec<Media> = fetch!(
        db,
        sqlx::query_as(
            "SELECT CAST(m.account_id AS BIGINT) AS account_id, m.id, m.type AS kind,
                m.mime_type, m.downloaded, m.content_hash, m.chat_id, c.ref AS chat_ref
         FROM media m JOIN chats c ON c.account_id = m.account_id AND c.id = m.chat_id
         WHERE m.id = $1 AND c.ref <> '' ORDER BY m.account_id"
        )
        .bind(id),
        fetch_all
    )?;
    Ok(rows
        .into_iter()
        .filter(|m| {
            m.chat_ref
                .as_deref()
                .is_some_and(|reference| scope.allows(m.account_id, m.chat_id, reference))
        })
        .collect())
}

pub(crate) async fn resolve_chat(
    db: &Database,
    reference: &str,
    scope: &ChatScope,
) -> Result<(i64, i64)> {
    let pair = fetch!(
        db,
        sqlx::query_as("SELECT CAST(account_id AS BIGINT), id FROM chats WHERE ref = $1")
            .bind(reference),
        fetch_optional
    )?;
    pair.filter(|&(account, chat)| scope.allows(account, chat, reference))
        .ok_or_else(|| Error::new(StatusCode::NOT_FOUND, "Chat not found"))
}

fn version(kind: &str) -> Option<i64> {
    let digits = kind.strip_prefix('v')?;
    if digits.len() > 9 || digits.starts_with('0') || !digits.bytes().all(|d| d.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

pub(crate) async fn chat_media(
    db: &Database,
    account: i64,
    chat: i64,
    key: &str,
    ask: bool,
) -> Result<Media> {
    let (message, kind) = key
        .split_once('_')
        .filter(|(_, k)| !k.is_empty())
        .ok_or_else(Error::file)?;
    let message = message.trim().parse::<i64>().map_err(|_| Error::file())?;
    let row = if let Some(number) = version(kind) {
        if ask {
            return Err(Error::file());
        }
        // Only current media can supply a hash for the twin fallback.
        fetch!(
            db,
            sqlx::query_as(
                "SELECT CAST(account_id AS BIGINT) AS account_id, media_id AS id, type AS kind,
                    mime_type, downloaded, NULL AS content_hash, chat_id
             FROM media_versions WHERE account_id = $1 AND chat_id = $2 AND message_id = $3
             ORDER BY media_versions.id ASC LIMIT 1 OFFSET $4"
            )
            .bind(account)
            .bind(chat)
            .bind(message)
            .bind(number - 1),
            fetch_optional
        )?
    } else {
        fetch!(
            db,
            sqlx::query_as(
                "SELECT CAST(account_id AS BIGINT) AS account_id, id, type AS kind,
                    mime_type, downloaded, content_hash, chat_id
             FROM media WHERE account_id = $1 AND chat_id = $2 AND message_id = $3 AND type = $4
             ORDER BY downloaded DESC, id LIMIT 1"
            )
            .bind(account)
            .bind(chat)
            .bind(message)
            .bind(kind),
            fetch_optional
        )?
    };
    row.ok_or_else(Error::file)
}

// Widen PostgreSQL SERIAL and INTEGER columns to the same width as SQLite.
macro_rules! columns {
    () => {
        "CAST(id AS BIGINT) AS id, CAST(account_id AS BIGINT) AS account_id, media_id,
         content_hash, idempotency_key, source, engine_name, engine_version, preset,
         models, language, language_confidence, text, words, segments, confidence,
         duration_s, job_id, status, error, requested_at, completed_at, created_at,
         job_stored_at, CAST(copied_from_id AS BIGINT) AS copied_from_id, diarize, options_tag"
    };
}

pub(crate) async fn records(db: &Database, media: &Media, twins: bool) -> Result<Vec<Record>> {
    let own = fetch!(
        db,
        sqlx::query_as(concat!(
            "SELECT ",
            columns!(),
            " FROM media_transcripts WHERE account_id = $1 AND media_id = $2 ORDER BY id DESC"
        ))
        .bind(media.account_id)
        .bind(&media.id),
        fetch_all
    )?;
    if twins
        && own.is_empty()
        && let Some(hash) = &media.content_hash
    {
        // A known owner must be in this chat. For a deleted twin, match the
        // literal chat_message_ prefix of the surviving message instead.
        return Ok(fetch!(
            db,
            sqlx::query_as(concat!(
                "SELECT ",
                columns!(),
                " FROM media_transcripts t WHERE account_id = $1 AND status = 'done'
              AND idempotency_key = $2
              AND (EXISTS (SELECT 1 FROM media o WHERE o.account_id = $1
                     AND o.id = t.media_id AND o.chat_id = $3)
                OR EXISTS (SELECT 1 FROM media_versions v WHERE v.account_id = $1
                     AND v.media_id = t.media_id AND v.chat_id = $3)
                OR (t.media_id LIKE (SELECT a.chat_id || '!_' || a.message_id || '!_%'
                     FROM media a WHERE a.account_id = $1 AND a.chat_id = $3 AND a.id = $4) ESCAPE '!'
                    AND NOT EXISTS (SELECT 1 FROM media o WHERE o.account_id = $1 AND o.id = t.media_id)
                    AND NOT EXISTS (SELECT 1 FROM media_versions v WHERE v.account_id = $1
                        AND v.media_id = t.media_id)))
              ORDER BY id DESC"
            ))
            .bind(media.account_id)
            .bind(hash)
            .bind(media.chat_id)
            .bind(&media.id),
            fetch_all
        )?);
    }
    Ok(own)
}

pub(crate) async fn newest(db: &Database, media: &Media) -> Result<Option<Record>> {
    Ok(fetch!(db, sqlx::query_as(concat!("SELECT ", columns!(),
        " FROM media_transcripts WHERE account_id = $1 AND media_id = $2 ORDER BY id DESC LIMIT 1"))
        .bind(media.account_id).bind(&media.id), fetch_optional)?)
}

pub(crate) async fn waiting(db: &Database) -> Result<i64> {
    let since = ta_clock::now().naive_utc() - chrono::Duration::hours(24);
    Ok(fetch!(
        db,
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_transcripts t
         JOIN media m ON m.account_id = t.account_id AND m.id = t.media_id
         WHERE t.status = 'queued' AND t.job_id IS NULL AND t.preset IS NULL
           AND t.requested_at >= $1 AND m.downloaded = 1"
        )
        .bind(ta_db::Stamp(since)),
        fetch_one
    )?)
}

pub(crate) async fn enqueue(db: &Database, media: &Media, force: bool) -> Result<Record> {
    let now = ta_clock::now().naive_utc();
    // Recheck terminal status in the insert in case a worker finished since
    // the initial read. The partial unique index arbitrates concurrent asks.
    let inserted = fetch!(db, sqlx::query_as(concat!(
        "INSERT INTO media_transcripts (account_id, media_id, status, requested_at, created_at)
         SELECT $1, $2, 'queued', $3, $3
         WHERE $4 OR COALESCE((SELECT status FROM media_transcripts
            WHERE account_id = $1 AND media_id = $2 ORDER BY id DESC LIMIT 1), '') NOT IN ('done', 'skipped')
         ON CONFLICT DO NOTHING RETURNING ", columns!()))
        .bind(media.account_id).bind(&media.id).bind(ta_db::Stamp(now)).bind(force), fetch_optional)?;
    if let Some(row) = inserted {
        return Ok(row);
    }
    newest(db, media)
        .await?
        .filter(|r| force || !matches!(r.status.as_str(), "done" | "skipped"))
        .ok_or_else(|| Error::new(StatusCode::SERVICE_UNAVAILABLE, "Try again"))
}
