use crate::{Runner, db::read};
use chrono::{DateTime, Duration};
use std::path::Path;
use ta_db::{Database, Error, Result};
use ta_media::layout::resolve_stored_media_path;
use ta_transcription::{
    DrainSettings, Media, STALE_SECONDS, TRANSCRIBABLE_TYPES, is_transcribable,
};

type Candidate = (
    String,
    Option<String>,
    String,
    Option<f64>,
    Option<String>,
    Option<String>,
);

// Keep the type index usable. Requests outside the automatic set are read
// separately via the much smaller set of open transcript rows.
macro_rules! automatic {
    ($priority:literal) => {concat!("WITH priority AS (", $priority, "),
    candidates AS (
        SELECT m.id,m.file_path,m.type,CAST(m.duration AS DOUBLE PRECISION) AS duration,
               m.content_hash,m.download_date,t.error,t.id AS attempt,
               COALESCE(t.completed_at,t.requested_at) AS failed_at,
               (SELECT MIN(tier) FROM priority WHERE chat=m.chat_id) AS tier,
               CASE WHEN t.id IS NULL THEN 0 ELSE
                 (SELECT COUNT(*) FROM media_transcripts f WHERE f.account_id=m.account_id
                  AND f.media_id=m.id AND f.status='failed') END AS failures
        FROM media m LEFT JOIN media_transcripts t ON t.id=(
            SELECT MAX(x.id) FROM media_transcripts x WHERE x.account_id=m.account_id AND x.media_id=m.id)
        WHERE m.account_id=$1 AND m.downloaded=1 AND m.type IN ($2,$3,$4,$5,$6)
          AND (m.type<>'document' OR LOWER(m.mime_type) LIKE 'audio/%' OR LOWER(m.mime_type) LIKE 'video/%')
          AND (t.id IS NULL OR (t.status='failed' AND
            (SELECT COUNT(*) FROM media_transcripts f WHERE f.account_id=m.account_id AND f.media_id=m.id
             AND f.status='failed' AND COALESCE(f.error,'') NOT IN
                ('file_missing','file_unreadable','engine_unavailable','models_missing','model_download_failed',
                 'not_found','expired','invalid_job','invalid_json')
             AND (m.content_hash IS NULL OR COALESCE(f.content_hash,f.idempotency_key) IS NULL
                  OR COALESCE(f.content_hash,f.idempotency_key)=m.content_hash)) < 3))
    ), eligible AS (
        SELECT *, CASE WHEN error IN ('file_missing','file_unreadable') THEN 1
            WHEN error IN ('engine_unavailable','models_missing','model_download_failed',
                           'not_found','expired','invalid_job','invalid_json')
            AND NOT COALESCE((SELECT MAX(d.completed_at) FROM media_transcripts d
                WHERE d.account_id=$1 AND d.status='done' AND d.copied_from_id IS NULL)>failed_at,FALSE)
            THEN 2 ELSE 0 END AS category
        FROM candidates WHERE failures<10
    ), ordinary AS (
        SELECT * FROM eligible WHERE category=0
        ORDER BY tier NULLS LAST,download_date DESC NULLS LAST,id DESC LIMIT $8
    ), checks AS (
        SELECT * FROM eligible WHERE category=1
        ORDER BY tier NULLS LAST,download_date DESC NULLS LAST,id DESC LIMIT $9
    ), probe AS (
        SELECT * FROM eligible WHERE category=2 AND (SELECT COUNT(*) FROM ordinary)<$8
          AND failed_at <= CASE failures WHEN 2 THEN $10 WHEN 3 THEN $11 WHEN 4 THEN $12
             WHEN 5 THEN $13 WHEN 6 THEN $14 WHEN 7 THEN $15 WHEN 8 THEN $16 WHEN 9 THEN $17 ELSE $18 END
        ORDER BY tier NULLS LAST,failed_at,attempt LIMIT 1
    )
    SELECT id,file_path,type,duration,content_hash,error FROM (
        SELECT * FROM ordinary UNION ALL SELECT * FROM checks UNION ALL SELECT * FROM probe
    ) picked ORDER BY (category=2),tier NULLS LAST,category,download_date DESC NULLS LAST,id DESC")};
}

impl Runner {
    fn media(&self, (id, path, kind, duration, content_hash, last_error): Candidate) -> Media {
        let path = path
            .as_deref()
            .and_then(|p| resolve_stored_media_path(&self.root, Path::new(p)))
            .unwrap_or_default();
        Media {
            id,
            path,
            kind,
            duration,
            content_hash,
            last_error,
        }
    }

    pub(crate) async fn downloaded(
        &self,
        account: i64,
        id: &str,
        settings: &DrainSettings,
    ) -> Result<Option<Media>> {
        type Download = (
            String,
            Option<String>,
            String,
            Option<f64>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let row: Option<Download> = read!(self.db,fetch_optional,
            "SELECT m.id,m.file_path,COALESCE(m.type,''),CAST(m.duration AS DOUBLE PRECISION),
                    m.content_hash,CASE WHEN t.status='failed' THEN t.error END,m.mime_type
             FROM media m LEFT JOIN media_transcripts t ON t.account_id=m.account_id AND t.media_id=m.id
             WHERE m.account_id=$1 AND m.id=$2 AND m.downloaded=1 ORDER BY t.id DESC LIMIT 1",account,id);
        Ok(
            row.and_then(|(id, path, kind, duration, hash, error, mime)| {
                (settings.types.contains(&kind) && is_transcribable(&kind, mime.as_deref()))
                    .then(|| self.media((id, path, kind, duration, hash, error)))
            }),
        )
    }

    pub(crate) async fn candidates(
        &self,
        account: i64,
        settings: &DrainSettings,
        limit: usize,
        stale_before: i64,
    ) -> Result<Vec<Media>> {
        let types = TRANSCRIBABLE_TYPES
            .map(|kind| settings.types.iter().any(|t| t == kind).then_some(kind));
        if limit == 0 || types.iter().all(Option::is_none) {
            return Ok(vec![]);
        }
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let stale = DateTime::from_timestamp(stale_before, 0)
            .ok_or(Error::Incompatible)?
            .naive_utc();
        let mut found: Vec<Candidate> = read!(self.db,fetch_all,
            "SELECT m.id,m.file_path,COALESCE(m.type,''),CAST(m.duration AS DOUBLE PRECISION),m.content_hash,CAST(NULL AS TEXT)
             FROM media_transcripts t JOIN media m ON t.account_id=m.account_id AND t.media_id=m.id
             WHERE t.account_id=$1 AND t.status='queued' AND t.job_id IS NULL
             AND (t.preset IS NULL OR t.requested_at<$2) AND m.downloaded=1
             AND t.id=(SELECT MAX(x.id) FROM media_transcripts x WHERE x.account_id=m.account_id AND x.media_id=m.id)
             ORDER BY m.download_date DESC NULLS LAST,m.id DESC LIMIT $3",account,ta_db::Stamp(stale),limit);
        let remaining = limit - found.len() as i64;
        let priority =
            serde_json::to_string(&settings.priority_chat_ids).map_err(|_| Error::Sql)?;
        let sql = match self.db {
            Database::Sqlite(_) => {
                automatic!("SELECT value AS chat,key AS tier FROM json_each($7)")
            }
            Database::Postgres(_) => automatic!(
                "SELECT CAST(value AS BIGINT) AS chat,ordinality AS tier FROM json_array_elements_text(CAST($7 AS JSON)) WITH ORDINALITY"
            ),
        };
        // Use the worker's clock for both stale submissions and exponential
        // backoff. The timer and the drain must agree on when a probe is due.
        let now = stale
            .checked_add_signed(Duration::seconds(STALE_SECONDS))
            .ok_or(Error::Incompatible)?;
        let cutoff = |hours| {
            ta_db::Stamp(
                now.checked_sub_signed(Duration::hours(hours))
                    .unwrap_or(chrono::NaiveDateTime::MIN),
            )
        };
        let rest: Vec<Candidate> = read!(
            self.db,
            fetch_all,
            sql,
            account,
            types[0],
            types[1],
            types[2],
            types[3],
            types[4],
            priority,
            remaining,
            limit,
            cutoff(1),
            cutoff(2),
            cutoff(4),
            cutoff(8),
            cutoff(16),
            cutoff(32),
            cutoff(64),
            cutoff(128),
            ta_db::Stamp(now)
        );
        found.extend(rest);
        Ok(found.into_iter().map(|row| self.media(row)).collect())
    }
}
