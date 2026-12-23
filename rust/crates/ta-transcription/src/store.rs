use crate::{
    Outcome, Preset, Provider, ServerInfo, TranscriptionClient, TranscriptionError, Upload,
    attempt_key, client::valid_job_id, event_data, flat_job, job_outcome, metadata_hash,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const STALE_SECONDS: i64 = 600;
pub const MAX_EVENT_PAGES: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OpenStatus {
    Queued,
    Running,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Submission {
    Pending {
        job_id: String,
        status: OpenStatus,
    },
    Finished {
        job_id: Option<String>,
        outcome: Box<Outcome>,
    },
}

impl TranscriptionClient {
    /// The metadata always names the original file. The key names the actual
    /// upload, since re-encoding can change bytes between runs.
    pub async fn submit_attempt(
        &self,
        server: &ServerInfo,
        upload: &Upload,
        filename: &str,
        content_hash: &str,
        upload_hash: &str,
        earlier: usize,
    ) -> Result<Submission, TranscriptionError> {
        if !server.job_path() {
            return Err(TranscriptionError::new("requires_job_path"));
        }
        let key = attempt_key(upload_hash, earlier, Some(&self.request_options(server)));
        let job = self
            .submit_job(upload, filename, content_hash, Some(&key))
            .await?;
        let mut data = flat_job(&job);
        let job_id = data["job_id"]
            .as_str()
            .filter(|s| valid_job_id(s))
            .ok_or_else(|| TranscriptionError::new("invalid_job"))?
            .to_owned();
        if job["diarize"]
            .as_bool()
            .is_some_and(|d| d != self.options.diarize)
            || (self.options.preset != Preset::Auto
                && job["preset"]
                    .as_str()
                    .is_some_and(|p| p != self.options.preset.as_str()))
        {
            return Err(TranscriptionError::new("options_mismatch"));
        }
        let mut status = if data["status"] == "running" {
            OpenStatus::Running
        } else {
            OpenStatus::Queued
        };
        if data["status"] == "done" && !data["text"].is_string() {
            match self.get_result(&job_id).await {
                Ok(result) => data = result,
                // The straggler poll fetches it on a later drain.
                Err(e) => {
                    ta_say::say!(
                        Warn,
                        "transcription",
                        "Transcription result not read yet ({e})"
                    );
                    status = OpenStatus::Running
                }
            }
        }
        Ok(match job_outcome(&data, server.version()) {
            Some(outcome) => Submission::Finished {
                job_id: Some(job_id),
                outcome: Box::new(outcome),
            },
            None => Submission::Pending { job_id, status },
        })
    }
}

#[derive(Debug, Clone)]
pub struct OpenJob {
    pub row_id: i64,
    /// The transcript's idempotency key, empty on some legacy rows.
    pub content_hash: String,
    pub job_id: String,
    pub status: OpenStatus,
    /// Unix seconds at job assignment, falling back to the request time.
    pub stored_at: i64,
}

/// Persistence boundary. Mutations must leave terminal rows intact and notify
/// listeners only for changed rows. Row IDs are archive-wide transcript IDs.
#[async_trait]
pub trait Store: Sync {
    type Error: Send;
    /// Atomically ignore a job already finalized anywhere. Otherwise fill
    /// open twins across accounts matching the hash and either no job or this
    /// job. Return only the IDs that changed.
    async fn fill_open(
        &self,
        hash: &str,
        job_id: Option<&str>,
        outcome: &Outcome,
    ) -> Result<Vec<i64>, Self::Error>;
    /// Atomically ignore a job already finalized anywhere. Otherwise fill the
    /// open rows, across accounts, that already hold this job. A row without
    /// a job is never filled here: the audio hash alone does not say which
    /// attempt a delivery answers. Return only the IDs that changed.
    async fn fill_job(&self, job_id: &str, outcome: &Outcome) -> Result<Vec<i64>, Self::Error>;
    /// Fill a specific open row even if a sibling already used this job ID.
    /// In that case omit the duplicate job ID on the new row.
    async fn finish(
        &self,
        row_id: i64,
        job_id: Option<&str>,
        outcome: &Outcome,
    ) -> Result<bool, Self::Error>;
    /// Record job_stored_at on first assignment. If a sibling holds this job,
    /// leave the row queued without it for a later drain.
    async fn attach(
        &self,
        row_id: i64,
        job_id: &str,
        status: OpenStatus,
    ) -> Result<(), Self::Error>;
    async fn open_jobs(&self, account_id: i64) -> Result<Vec<OpenJob>, Self::Error>;
    async fn cursor(&self) -> Result<Option<String>, Self::Error>;
    async fn set_cursor(&self, cursor: &str) -> Result<(), Self::Error>;
}

/// Apply verified callback data or a feed event. A completion carrying only
/// a result URL is left open for reconciliation.
///
/// A delivery fills only the rows that hold its job. The same audio can have
/// a later attempt that is not submitted yet, so a hash match alone would
/// answer that attempt with an old job's result. A delivery without a job ID
/// writes nothing for the same reason: a redelivered jobless failure would
/// otherwise fail whatever attempt is open for that audio now. An attempt
/// whose job ID is not stored yet gets its outcome from the straggler poll.
pub async fn apply_job_outcome<S: Store>(
    store: &S,
    data: &Value,
    version: Option<&str>,
) -> Result<Vec<i64>, S::Error> {
    let job = data["job_id"].as_str().filter(|s| !s.is_empty());
    let (Some(_), Some(job), Some(outcome)) =
        (metadata_hash(data), job, job_outcome(data, version))
    else {
        return Ok(vec![]);
    };
    store.fill_job(job, &outcome).await
}

pub(crate) async fn finish_job<S: Store>(
    store: &S,
    row: i64,
    hash: &str,
    id: &str,
    outcome: &Outcome,
) -> Result<usize, S::Error> {
    let rows = if hash.is_empty() {
        Vec::new()
    } else {
        store.fill_open(hash, Some(id), outcome).await?
    };
    let extra = !rows.contains(&row) && store.finish(row, Some(id), outcome).await?;
    Ok(rows.len() + usize::from(extra))
}

#[derive(Debug, thiserror::Error)]
pub enum ReconcileError<E> {
    #[error("transcription store failed")]
    Store(E),
    #[error(transparent)]
    Request(#[from] TranscriptionError),
}

/// Fetch at most [MAX_EVENT_PAGES] pages. Commit each cursor only after
/// every write for its page succeeds. Result URLs from the feed are ignored.
pub async fn reconcile_events<S: Store>(
    store: &S,
    client: &TranscriptionClient,
    server: &ServerInfo,
) -> Result<usize, ReconcileError<S::Error>> {
    let mut cursor = store.cursor().await.map_err(ReconcileError::Store)?;
    let mut count = 0;
    for _ in 0..MAX_EVENT_PAGES {
        let page = client.get_events(cursor.as_deref()).await?;
        for event in &page.events {
            let Some(mut data) = event_data(event) else {
                continue;
            };
            if data["status"] == "done"
                && !data["text"].is_string()
                && let Some(id) = data["job_id"].as_str()
            {
                let mut result = match client.get_result(id).await {
                    Ok(result) => result,
                    Err(e) if e.stops_reconciliation() => return Err(e.into()),
                    Err(_) => continue,
                };
                result["status"] = "done".into();
                if metadata_hash(&result).is_none() {
                    result["metadata"] = data["metadata"].clone()
                }
                result["job_id"] = id.into();
                data = result;
            }
            count += apply_job_outcome(store, &data, server.version())
                .await
                .map_err(ReconcileError::Store)?
                .len();
        }
        let Some(next) = page.cursor.filter(|n| Some(n) != cursor.as_ref()) else {
            break;
        };
        store
            .set_cursor(&next)
            .await
            .map_err(ReconcileError::Store)?;
        cursor = Some(next);
        if page.events.is_empty() {
            break;
        }
    }
    Ok(count)
}

async fn poll(client: &TranscriptionClient, id: &str) -> Result<Value, TranscriptionError> {
    let data = flat_job(&client.get_job(id).await?);
    if data["status"] == "done" && !data["text"].is_string() {
        client.get_result(id).await
    } else {
        Ok(data)
    }
}

pub async fn poll_stragglers<S: Store>(
    store: &S,
    client: &TranscriptionClient,
    server: &ServerInfo,
    account_id: i64,
    now: i64,
) -> Result<usize, ReconcileError<S::Error>> {
    let mut count = 0;
    for row in store
        .open_jobs(account_id)
        .await
        .map_err(ReconcileError::Store)?
    {
        let age = now.saturating_sub(row.stored_at);
        if age <= STALE_SECONDS {
            continue;
        }
        let expired = age as u64 > server.retain_days.saturating_mul(86400);
        let reason = if expired {
            "expired"
        } else {
            match poll(client, &row.job_id).await {
                Ok(data) => {
                    if data["status"] == "running" && row.status == OpenStatus::Queued {
                        store
                            .attach(row.row_id, &row.job_id, OpenStatus::Running)
                            .await
                            .map_err(ReconcileError::Store)?;
                    } else if let Some(outcome) = job_outcome(&data, server.version()) {
                        // Only a submitted key or the job's metadata can identify
                        // twins. An archive hash alone is not a delivery key.
                        let key = if row.content_hash.is_empty() {
                            metadata_hash(&data).unwrap_or_default()
                        } else {
                            &row.content_hash
                        };
                        count += finish_job(store, row.row_id, key, &row.job_id, &outcome)
                            .await
                            .map_err(ReconcileError::Store)?;
                    }
                    continue;
                }
                Err(e) if e.stops_reconciliation() => return Err(e.into()),
                Err(e) if e.reason == "not_found" => "not_found",
                Err(_) => continue,
            }
        };
        let failure = Outcome::Failed {
            source: Provider::Akou,
            engine_name: None,
            engine_version: None,
            error: reason.into(),
        };
        count += usize::from(
            store
                .finish(row.row_id, Some(&row.job_id), &failure)
                .await
                .map_err(ReconcileError::Store)?,
        );
    }
    Ok(count)
}
