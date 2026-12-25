use crate::{Error, Result, db};
use axum::{
    Router,
    body::to_bytes,
    extract::{Request, State},
    http::StatusCode,
    routing::post,
};
use std::sync::Arc;
use ta_db::Database;
use ta_transcription::{
    CALLBACK_MAX_BYTES, Outcome, WebhookError, WebhookKey, job_outcome, metadata_hash,
};
use tokio::sync::broadcast::Sender;

/// An internal change signal. The realtime dispatcher must check each socket's
/// scope before emitting just the message ID, transcript ID, and status.
#[derive(Clone)]
pub struct TranscriptChange {
    pub account_id: i64,
    pub chat_id: i64,
    pub message_id: Option<i64>,
    pub media_id: String,
    pub transcript_id: i64,
    pub status: String,
}

pub(crate) fn routes(db: Database, enabled: bool, secret: &str) -> Router {
    let Some(key) = WebhookKey::parse(secret).filter(|_| enabled) else {
        return Router::new();
    };
    Router::new()
        .route("/api/transcriptions/callback", post(callback))
        .with_state((db, Arc::new(key)))
}

fn too_large() -> Error {
    Error::new(StatusCode::PAYLOAD_TOO_LARGE, "Payload too large")
}

fn rejected(error: WebhookError) -> Error {
    match error {
        WebhookError::MissingHeaders => {
            Error::new(StatusCode::BAD_REQUEST, "Missing webhook headers")
        }
        WebhookError::TooLarge => too_large(),
        WebhookError::BadSignature | WebhookError::Stale => {
            ta_db::viewer_log::warn(format_args!("Rejected transcription callback: {error}"));
            Error::new(StatusCode::UNAUTHORIZED, "Invalid signature")
        }
        WebhookError::InvalidJson => Error::new(StatusCode::BAD_REQUEST, "Invalid JSON"),
    }
}

async fn callback(
    State((db, key)): State<(Database, Arc<WebhookKey>)>,
    request: Request,
) -> Result<StatusCode> {
    let (parts, body) = request.into_parts();
    let header = |name: &str| {
        parts
            .headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| rejected(WebhookError::MissingHeaders))
    };
    let id = header("webhook-id")?;
    let timestamp = header("webhook-timestamp")?;
    let signature = header("webhook-signature")?;
    if let Some(length) = parts.headers.get("content-length") {
        let size = length
            .to_str()
            .ok()
            .and_then(|s| s.trim().parse::<i128>().ok())
            .ok_or_else(|| Error::new(StatusCode::BAD_REQUEST, "Invalid Content-Length"))?;
        if size > CALLBACK_MAX_BYTES as i128 {
            return Err(too_large());
        }
    }
    let bytes = to_bytes(body, CALLBACK_MAX_BYTES)
        .await
        .map_err(|_| too_large())?;
    let data = key
        .callback(
            id,
            timestamp,
            signature,
            &bytes,
            ta_clock::now().timestamp(),
        )
        .map_err(rejected)?;
    let Some(data) = data else {
        return Ok(StatusCode::NO_CONTENT);
    };
    if metadata_hash(&data).is_none() {
        return Ok(StatusCode::NO_CONTENT);
    }
    let server = db::server(&db).await?;
    let version = server
        .version
        .as_deref()
        .filter(|_| server.name.as_deref() == Some("akou"));
    // Bind by job only. A row without a job may be a later attempt for the
    // same audio, and a jobless delivery says nothing about which attempt it
    // answers; both wait for the backup's own submission or straggler poll.
    let job = data["job_id"].as_str().filter(|s| !s.is_empty());
    if let (Some(job), Some(outcome)) = (job, job_outcome(&data, version)) {
        let changes = fill(&db, job, outcome).await?;
        if let Some(sender) = parts.extensions.get::<Sender<TranscriptChange>>() {
            for change in changes {
                let _ = sender.send(change);
            }
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

// The chat and message that own a transcript's media: the current media row,
// else the newest historical copy, since an edit can replace a message's media
// while its transcript is still pending.
const OWNER: &str = "SELECT chat_id, message_id FROM (
        SELECT chat_id, message_id, 0 AS rank, 0 AS seq FROM media
        WHERE account_id = $1 AND id = $2 AND chat_id IS NOT NULL
        UNION ALL
        SELECT chat_id, message_id, 1 AS rank, id AS seq FROM media_versions
        WHERE account_id = $1 AND media_id = $2
    ) AS owner ORDER BY rank, seq DESC LIMIT 1";

const UPDATE: &str = "UPDATE media_transcripts SET
        status = $1, source = COALESCE(source, $2), error = COALESCE(error, $3),
        engine_name = COALESCE(engine_name, $4), engine_version = COALESCE(engine_version, $5),
        text = COALESCE(text, $6), language = COALESCE(language, $7),
        language_confidence = COALESCE(language_confidence, $8),
        duration_s = COALESCE(duration_s, $9), confidence = COALESCE(confidence, $10),
        words = COALESCE(words, $11), segments = COALESCE(segments, $12),
        models = COALESCE(models, $13), completed_at = COALESCE(completed_at, $14)
    WHERE job_id = $15 AND status IN ('queued', 'running')
      AND NOT EXISTS (SELECT 1 FROM media_transcripts
                      WHERE job_id = $15 AND status IN ('done', 'failed', 'skipped'))
    RETURNING CAST(id AS BIGINT), CAST(account_id AS BIGINT), media_id, status";

type Changed = (i64, i64, String, String);

// One statement applies the archive-wide replay check and fan-out together.
// A job can fill several rows that hold it, but never replace recorded fields.
// The signal targets are read in the same transaction: if that read fails,
// nothing commits, so the sender's retry fills and signals again.
async fn fill(db: &Database, job: &str, outcome: Outcome) -> Result<Vec<TranscriptChange>> {
    let (status, source, error, engine, version, result) = match outcome {
        Outcome::Done {
            source,
            engine_name,
            engine_version,
            transcript,
        } => (
            "done",
            source,
            None,
            Some(engine_name),
            engine_version,
            Some(transcript),
        ),
        Outcome::Failed {
            source,
            error,
            engine_name,
            engine_version,
        } => (
            "failed",
            source,
            Some(error),
            engine_name,
            engine_version,
            None,
        ),
    };
    let result = result.as_ref();
    let words = result.map(|r| serde_json::json!(r.words).to_string());
    let segments = result.map(|r| serde_json::json!(r.segments).to_string());
    let models = result.map(|r| serde_json::json!(r.models).to_string());
    let now = ta_clock::now().naive_utc();
    macro_rules! within {
        ($pool:expr) => {{
            let mut tx = $pool.begin().await?;
            let mut rows: Vec<Changed> = sqlx::query_as(UPDATE)
                .bind(status)
                .bind(source.as_str())
                .bind(error)
                .bind(engine)
                .bind(version)
                .bind(result.map(|r| &r.text))
                .bind(result.and_then(|r| r.language.as_deref()))
                .bind(result.and_then(|r| r.language_confidence))
                .bind(result.and_then(|r| r.duration_s))
                .bind(result.and_then(|r| r.confidence))
                .bind(words)
                .bind(segments)
                .bind(models)
                .bind(ta_db::Stamp(now))
                .bind(job)
                .fetch_all(&mut *tx)
                .await?;
            rows.sort_unstable_by_key(|r| r.0);
            let mut changes = Vec::new();
            for (id, account, media, status) in rows {
                let owner: Option<(i64, Option<i64>)> = sqlx::query_as(OWNER)
                    .bind(account)
                    .bind(&media)
                    .fetch_optional(&mut *tx)
                    .await?;
                if let Some((chat_id, message_id)) = owner {
                    changes.push(TranscriptChange {
                        account_id: account,
                        chat_id,
                        message_id,
                        media_id: media,
                        transcript_id: id,
                        status,
                    });
                }
            }
            tx.commit().await?;
            changes
        }};
    }
    Ok(match db {
        Database::Sqlite(pool) => within!(pool),
        Database::Postgres(pool) => within!(pool),
    })
}
