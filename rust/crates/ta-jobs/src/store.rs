use crate::{
    Runner,
    db::{Tx, read, rows, run},
};
use async_trait::async_trait;
use chrono::{NaiveDateTime, Utc};
use ta_db::{Error, Result, Stamp};
use ta_transcription::{OpenJob, OpenStatus, Outcome, Store};

const CURSOR: &str = "transcription.events_cursor";
pub(crate) const SERVER: &str = "transcription.server";

impl Runner {
    pub(crate) async fn setting(&self, key: &str) -> Result<Option<String>> {
        let row: Option<(String,)> = read!(
            self.db,
            fetch_optional,
            "SELECT value FROM app_settings WHERE key=$1",
            key
        );
        Ok(row.map(|(s,)| s))
    }

    pub(crate) async fn save(&self, key: &str, value: &str) -> Result<()> {
        run!(
            self.db,
            "INSERT INTO app_settings (key,value,updated_at) VALUES ($1,$2,$3)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at",
            key,
            value,
            Stamp(Utc::now().naive_utc())
        );
        Ok(())
    }

    // Shared delivery uses the original digest across accounts. A direct
    // answer is scoped to a single transcript, including the fallback when a
    // provider reuses an earlier job ID for this same media. A callback or
    // feed event names neither: it fills only the open rows holding its job.
    pub(crate) async fn complete(
        &self,
        row: Option<i64>,
        hash: Option<&str>,
        job: Option<&str>,
        outcome: &Outcome,
        copied_from: Option<i64>,
    ) -> Result<Vec<i64>> {
        let mut tx = Tx::begin(&self.db).await?;
        let mut job = job.filter(|id| !id.is_empty());
        if let Some(id) = job {
            tx.lock_job(id).await?;
            if let Some(row) = row {
                let (taken,): (bool,) = rows!(
                    tx,
                    fetch_one,
                    "SELECT EXISTS(SELECT 1 FROM media_transcripts a JOIN media_transcripts b
                     ON a.account_id=b.account_id AND a.media_id=b.media_id
                     WHERE a.id=$1 AND b.id<>a.id AND b.job_id=$2)",
                    row,
                    id
                );
                if taken {
                    job = None;
                }
            } else {
                let (replay,): (bool,) = rows!(
                    tx,
                    fetch_one,
                    "SELECT EXISTS(SELECT 1 FROM media_transcripts WHERE job_id=$1
                     AND status IN ('done','failed','skipped'))",
                    id
                );
                if replay {
                    tx.commit().await?;
                    return Ok(vec![]);
                }
            }
        }

        let (status, source, error, engine, version, answer) = match outcome {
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
                engine_version.as_ref(),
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
                engine_name.as_ref(),
                engine_version.as_ref(),
                None,
            ),
        };
        let models = answer
            .map(|a| serde_json::to_string(&a.models))
            .transpose()
            .map_err(|_| Error::Sql)?;
        let words = answer
            .map(|a| serde_json::to_string(&a.words))
            .transpose()
            .map_err(|_| Error::Sql)?;
        let segments = answer
            .map(|a| serde_json::to_string(&a.segments))
            .transpose()
            .map_err(|_| Error::Sql)?;
        let changed: Vec<(i64,)> = rows!(tx, fetch_all,
            "UPDATE media_transcripts SET
                status=$1, source=COALESCE(source,$2), error=COALESCE(error,$3),
                engine_name=COALESCE(engine_name,$4), engine_version=COALESCE(engine_version,$5),
                text=COALESCE(text,$6), language=COALESCE(language,$7),
                language_confidence=COALESCE(language_confidence,$8),
                confidence=COALESCE(confidence,$9), duration_s=COALESCE(duration_s,$10),
                models=COALESCE(models,$11), words=COALESCE(words,$12), segments=COALESCE(segments,$13),
                copied_from_id=COALESCE(copied_from_id,CAST($14 AS INTEGER)),
                job_stored_at=CASE WHEN job_id IS NULL AND $15 IS NOT NULL THEN $16 ELSE job_stored_at END,
                job_id=COALESCE(job_id,$15), completed_at=COALESCE(completed_at,$16)
             WHERE status IN ('queued','running') AND (job_id IS NULL OR job_id=$15)
               AND (id=$17 OR ($17 IS NULL AND idempotency_key=$18)
                    OR ($17 IS NULL AND $18 IS NULL AND job_id=$15))
             RETURNING CAST(id AS BIGINT)",
            status, source.as_str(), error, engine, version, answer.map(|a| &a.text),
            answer.and_then(|a| a.language.as_ref()), answer.and_then(|a| a.language_confidence),
            answer.and_then(|a| a.confidence), answer.and_then(|a| a.duration_s),
            models, words, segments, copied_from, job, Stamp(Utc::now().naive_utc()), row, hash
        );
        tx.commit().await?;
        let mut ids: Vec<_> = changed.into_iter().map(|(id,)| id).collect();
        ids.sort_unstable();
        for id in &ids {
            let _ = self.notify(*id).await;
        }
        Ok(ids)
    }
}

#[async_trait]
impl Store for Runner {
    type Error = Error;

    async fn fill_open(
        &self,
        hash: &str,
        job: Option<&str>,
        outcome: &Outcome,
    ) -> Result<Vec<i64>> {
        if hash.is_empty() {
            return Ok(vec![]);
        }
        self.complete(None, Some(hash), job, outcome, None).await
    }

    async fn fill_job(&self, job: &str, outcome: &Outcome) -> Result<Vec<i64>> {
        if job.is_empty() {
            return Ok(vec![]);
        }
        self.complete(None, None, Some(job), outcome, None).await
    }

    async fn finish(&self, row: i64, job: Option<&str>, outcome: &Outcome) -> Result<bool> {
        Ok(!self
            .complete(Some(row), None, job, outcome, None)
            .await?
            .is_empty())
    }

    async fn attach(&self, row: i64, job: &str, status: OpenStatus) -> Result<()> {
        if job.is_empty() {
            return Ok(());
        }
        let status = match status {
            OpenStatus::Running => "running",
            OpenStatus::Queued => "queued",
        };
        run!(self.db, "UPDATE media_transcripts AS t SET status=$1, job_id=$2,
            job_stored_at=CASE WHEN job_id IS NULL THEN $3 ELSE job_stored_at END
            WHERE id=$4 AND (status='queued' OR (status='running' AND $1='running'))
              AND (job_id IS NULL OR job_id=$2)
              AND NOT EXISTS(SELECT 1 FROM media_transcripts s
                  WHERE s.account_id=t.account_id AND s.media_id=t.media_id AND s.id<>t.id AND s.job_id=$2)",
            status, job, Stamp(Utc::now().naive_utc()), row);
        Ok(())
    }

    async fn open_jobs(&self, account: i64) -> Result<Vec<OpenJob>> {
        let rows: Vec<(i64, String, String, String, NaiveDateTime)> = read!(
            self.db,
            fetch_all,
            "SELECT CAST(id AS BIGINT), COALESCE(idempotency_key, ''), job_id, status,
                    COALESCE(job_stored_at,requested_at)
             FROM media_transcripts WHERE account_id=$1 AND job_id IS NOT NULL
             AND status IN ('queued','running') ORDER BY id",
            account
        );
        Ok(rows
            .into_iter()
            .map(|(row_id, content_hash, job_id, status, time)| OpenJob {
                row_id,
                content_hash,
                job_id,
                stored_at: time.and_utc().timestamp(),
                status: if status == "running" {
                    OpenStatus::Running
                } else {
                    OpenStatus::Queued
                },
            })
            .collect())
    }

    async fn cursor(&self) -> Result<Option<String>> {
        Ok(self
            .setting(CURSOR)
            .await?
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())))
    }

    async fn set_cursor(&self, cursor: &str) -> Result<()> {
        if cursor.is_empty() || !cursor.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Incompatible);
        }
        self.save(CURSOR, cursor).await
    }
}
