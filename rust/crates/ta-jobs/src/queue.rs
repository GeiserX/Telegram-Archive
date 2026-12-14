use crate::{
    Runner,
    db::{Tx, read, rows, run},
    store::SERVER,
};
use async_trait::async_trait;
use chrono::Utc;
use serde_json::json;
use std::path::PathBuf;
use ta_db::{Error, Result};
use ta_media::{
    MediaKey, MediaRow, WriteOutcome,
    integrity::{RepairOutcome, TWIN_LIMIT, repair_media_row},
};
use ta_transcription::{
    Claim, CopyCandidate, DrainSettings, Media, Outcome, Preset, Queue, RequestIdentity,
    ServerInfo, Transcript,
};

impl Tx {
    async fn pickup(
        &mut self,
        account: i64,
        media: &Media,
        skipping: bool,
        now: chrono::NaiveDateTime,
    ) -> Result<Option<(i64, Option<String>)>> {
        self.lock_media(account, &media.id).await?;
        // The worker may have computed a digest. Use it as a key only, never
        // as the archive's stored hash. Recheck ownership after file I/O.
        let current: Option<(Option<String>,)> = rows!(
            *self,
            fetch_optional,
            "SELECT NULLIF(content_hash,'') FROM media WHERE account_id=$1 AND id=$2 AND downloaded=1",
            account,
            &media.id
        );
        let Some((hash,)) = current else {
            return Ok(None);
        };
        if hash.is_some() && hash != media.content_hash {
            return Ok(None);
        }
        let previous = self.latest(account, &media.id).await?;
        let row = match previous {
            Some((id, status)) if status == "queued" || (skipping && status == "running") => id,
            Some((_, status)) if status != "failed" => return Ok(None),
            _ => match self.insert(account, &media.id, now).await? {
                Some(row) => row,
                None => self.latest(account, &media.id).await?.ok_or(Error::Sql)?.0,
            },
        };
        Ok(Some((row, hash)))
    }
}

#[async_trait]
impl Queue for Runner {
    async fn waiting(
        &self,
        account: i64,
        settings: &DrainSettings,
        limit: usize,
        stale_before: i64,
    ) -> Result<Vec<Media>> {
        self.candidates(account, settings, limit, stale_before)
            .await
    }

    async fn reserve_download(&self, account: i64, media: &Media, preset: Preset) -> Result<bool> {
        let mut tx = Tx::begin(&self.db).await?;
        let Some((row, hash)) = tx
            .pickup(account, media, false, Utc::now().naive_utc())
            .await?
        else {
            return Ok(false);
        };
        // The preset releases an ask from the global quota and starts the
        // stale-row rule. Do not guess the source or tag before detection.
        let reserved: Option<(i64,)> = rows!(
            tx,
            fetch_optional,
            "UPDATE media_transcripts SET content_hash=COALESCE(content_hash,$1),
             idempotency_key=COALESCE(idempotency_key,$1), preset=COALESCE(preset,$2)
             WHERE id=$3 AND status='queued' AND job_id IS NULL RETURNING CAST(id AS BIGINT)",
            hash,
            preset.as_str(),
            row
        );
        tx.commit().await?;
        Ok(reserved.is_some())
    }

    async fn enqueue(
        &self,
        account: i64,
        media: &Media,
        identity: &RequestIdentity,
    ) -> Result<Option<Claim>> {
        let mut tx = Tx::begin(&self.db).await?;
        let Some((row, hash)) = tx
            .pickup(account, media, false, Utc::now().naive_utc())
            .await?
        else {
            return Ok(None);
        };
        let claimed: Option<(i64,)> = rows!(tx,fetch_optional,
            "UPDATE media_transcripts SET content_hash=COALESCE(content_hash,$1),
             idempotency_key=COALESCE(idempotency_key,$2), preset=COALESCE(preset,$3),
             source=COALESCE(source,$4), diarize=COALESCE(diarize,$5), options_tag=COALESCE(options_tag,$6)
             WHERE id=$7 AND status='queued' AND job_id IS NULL RETURNING CAST(id AS BIGINT)",
            hash,&media.content_hash,identity.preset.as_str(),identity.source.as_str(),identity.diarize,
            &identity.options_tag,row);
        let Some((row_id,)) = claimed else {
            return Ok(None);
        };
        let (earlier,): (i64,) = rows!(
            tx,
            fetch_one,
            "SELECT COUNT(*) FROM media_transcripts WHERE account_id=$1 AND media_id=$2
             AND id<$3 AND status IN ('done','failed')",
            account,
            &media.id,
            row_id
        );
        tx.commit().await?;
        Ok(Some(Claim {
            row_id,
            earlier_attempts: earlier as usize,
        }))
    }

    async fn skip(&self, account: i64, media: &Media, reason: &str) -> Result<()> {
        let mut tx = Tx::begin(&self.db).await?;
        let now = Utc::now().naive_utc();
        let Some((row, hash)) = tx.pickup(account, media, true, now).await? else {
            return Ok(());
        };
        let changed: Option<(i64,)> = rows!(
            tx,
            fetch_optional,
            "UPDATE media_transcripts SET status='skipped', error=COALESCE(error,$1),
             content_hash=COALESCE(content_hash,$2), duration_s=COALESCE(duration_s,$3),
             completed_at=COALESCE(completed_at,$4)
             WHERE id=$5 AND status IN ('queued','running') RETURNING CAST(id AS BIGINT)",
            reason,
            hash,
            media.duration,
            ta_db::Stamp(now),
            row
        );
        tx.commit().await?;
        if let Some((id,)) = changed {
            let _ = self.notify(id).await;
        }
        Ok(())
    }

    async fn repair(&self, account: i64, media: &Media, refetch: bool) -> Result<bool> {
        type FileRow = (
            Option<i64>,
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<String>,
        );
        let stored: Option<FileRow> = read!(
            self.db,
            fetch_optional,
            "SELECT chat_id,file_path,file_name,file_size,content_hash FROM media
             WHERE account_id=$1 AND id=$2 AND downloaded=1",
            account,
            &media.id
        );
        let Some((chat, path, file_name, size, content_hash)) = stored else {
            return Ok(false);
        };
        if content_hash != media.content_hash {
            return Ok(false);
        }
        let twins: Vec<(String,)> = if let Some(hash) =
            content_hash.as_deref().filter(|s| !s.is_empty())
        {
            read!(self.db,fetch_all,
                "SELECT file_path FROM media WHERE content_hash=$1 AND file_path IS NOT NULL
                 AND NOT (account_id=$2 AND id=$3)
                 UNION SELECT file_path FROM media_versions WHERE content_hash=$1 AND file_path IS NOT NULL
                 LIMIT $4",hash,account,&media.id,TWIN_LIMIT as i64)
        } else {
            vec![]
        };
        let row = MediaRow {
            key: MediaKey {
                account_id: account,
                id: media.id.clone(),
            },
            chat_id: chat.unwrap_or_default(),
            kind: media.kind.clone(),
            file_name,
            file_path: path.as_ref().map(PathBuf::from),
            file_size: size.and_then(|s| s.try_into().ok()),
            content_hash,
            downloaded: true,
            skip_reason: None,
            width: None,
            height: None,
        };
        let root = self.root.clone();
        // The blocking inspector returns a proposed action. Only a successful
        // conditional update below actually hands the row to the downloader.
        let outcome = tokio::task::spawn_blocking(move || {
            repair_media_row(
                &root,
                &row,
                refetch,
                |_| twins.into_iter().map(|(p,)| PathBuf::from(p)).collect(),
                |_, _| WriteOutcome::Changed,
            )
        })
        .await
        .map_err(|_| Error::Sql)?;
        if outcome != RepairOutcome::Refetch {
            return Ok(false);
        }
        Ok(run!(
            self.db,
            "UPDATE media SET downloaded=0,download_date=NULL,download_attempts=0
                  WHERE account_id=$1 AND id=$2 AND file_path=$3 AND downloaded=1
                    AND (content_hash=$4 OR (content_hash IS NULL AND $4 IS NULL))",
            account,
            &media.id,
            path,
            &media.content_hash
        ) == 1)
    }

    async fn find_copy(
        &self,
        account: i64,
        media: &Media,
        identity: &RequestIdentity,
    ) -> Result<Option<CopyCandidate>> {
        let Some(hash) = media.content_hash.as_deref().filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        type Answer = (
            i64,
            Option<String>,
            String,
            Option<String>,
            Option<f64>,
            Option<f64>,
            Option<f64>,
            String,
            String,
            String,
        );
        let candidate: Option<Answer> = read!(self.db,fetch_optional,
            "SELECT CAST(id AS BIGINT),engine_version,COALESCE(text,''),language,language_confidence,
                    duration_s,confidence,COALESCE(models,'[]'),COALESCE(words,'[]'),COALESCE(segments,'[]')
             FROM media_transcripts WHERE status='done' AND idempotency_key=$1 AND preset=$2
               AND COALESCE(diarize,FALSE)=$3 AND source=$4 AND engine_name=$5 AND options_tag=$6
               AND NOT EXISTS(SELECT 1 FROM media_transcripts own
                              WHERE own.account_id=$7 AND own.media_id=$8 AND own.status='done')
             ORDER BY id DESC LIMIT 1",hash,identity.preset.as_str(),identity.diarize,
             identity.source.as_str(),&identity.engine_name,&identity.options_tag,account,&media.id);
        Ok(candidate.map(
            |(
                row_id,
                engine_version,
                text,
                language,
                language_confidence,
                duration_s,
                confidence,
                models,
                words,
                segments,
            )| {
                CopyCandidate {
                    row_id,
                    engine_version,
                    transcript: Transcript {
                        text,
                        language,
                        language_confidence,
                        duration_s,
                        confidence,
                        models: serde_json::from_str(&models).unwrap_or_default(),
                        words: serde_json::from_str(&words).unwrap_or_default(),
                        segments: serde_json::from_str(&segments).unwrap_or_default(),
                    },
                }
            },
        ))
    }

    async fn copy(&self, row: i64, from: i64, outcome: &Outcome) -> Result<()> {
        self.complete(Some(row), None, None, outcome, Some(from))
            .await?;
        Ok(())
    }

    async fn record_server(&self, server: &ServerInfo) -> Result<()> {
        self.save(
            SERVER,
            &json!({"name":server.engine(),"version":server.version}).to_string(),
        )
        .await
    }
}
