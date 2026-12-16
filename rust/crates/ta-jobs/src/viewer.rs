use crate::{
    Runner,
    db::{Tx, rows},
    store::SERVER,
};
use chrono::{Duration, Utc};
use serde_json::Value;
use ta_db::Result;
use ta_transcription::{WebhookError, WebhookKey, apply_job_outcome, is_transcribable};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedServer {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ask {
    /// New row. Only this case consumes a viewer request.
    Queued(i64),
    Existing(i64),
    Missing,
    Unavailable,
    Full,
}

#[derive(Debug, thiserror::Error)]
pub enum CallbackError {
    #[error(transparent)]
    Webhook(#[from] WebhookError),
    #[error(transparent)]
    Storage(#[from] ta_db::Error),
}

impl Runner {
    /// Queue an entitled current media row without contacting a provider.
    /// The caller checks enabled state, download permission and per-client quota.
    /// Only authenticated requests should set force. Zero disables the global cap.
    pub async fn ask(
        &self,
        account: i64,
        chat: i64,
        id: &str,
        force: bool,
        max_open: usize,
    ) -> Result<Ask> {
        let mut tx = Tx::begin(&self.db).await?;
        tx.lock_media(account, id).await?;
        let media: Option<(String, Option<String>, bool)> = rows!(
            tx,
            fetch_optional,
            "SELECT COALESCE(type,''),mime_type,downloaded=1 FROM media
             WHERE account_id=$1 AND chat_id=$2 AND id=$3",
            account,
            chat,
            id
        );
        let Some((kind, mime, downloaded)) = media else {
            return Ok(Ask::Missing);
        };
        if !downloaded || !is_transcribable(&kind, mime.as_deref()) {
            return Ok(Ask::Unavailable);
        }
        if let Some((row, status)) = tx.latest(account, id).await?
            && (matches!(status.as_str(), "queued" | "running")
                || (!force && matches!(status.as_str(), "done" | "skipped")))
        {
            return Ok(Ask::Existing(row));
        }
        if max_open > 0 {
            if let Tx::Pg(pg) = &mut tx {
                sqlx::query("SELECT pg_advisory_xact_lock(74103, 0)")
                    .execute(&mut **pg)
                    .await?;
            }
            let (count,): (i64,) = rows!(
                tx,
                fetch_one,
                "SELECT COUNT(*) FROM media_transcripts t JOIN media m
                 ON t.account_id=m.account_id AND t.media_id=m.id
                 WHERE m.downloaded=1 AND t.status='queued' AND t.job_id IS NULL
                 AND t.preset IS NULL AND t.requested_at >= $1",
                ta_db::Stamp(Utc::now().naive_utc() - Duration::hours(24))
            );
            if count as usize >= max_open {
                return Ok(Ask::Full);
            }
        }
        let result = match tx.insert(account, id, Utc::now().naive_utc()).await? {
            Some(row) => Ask::Queued(row),
            None => Ask::Existing(tx.latest(account, id).await?.ok_or(ta_db::Error::Sql)?.0),
        };
        tx.commit().await?;
        Ok(result)
    }

    pub async fn server(&self) -> Result<Option<SavedServer>> {
        let Some(Value::Object(map)) = self
            .setting(SERVER)
            .await?
            .and_then(|s| serde_json::from_str(&s).ok())
        else {
            return Ok(None);
        };
        let field = |key| {
            map.get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        Ok(Some(SavedServer {
            name: field("name"),
            version: field("version"),
        }))
    }

    /// Verify exact request bytes before parsing. Unknown events and URL-only
    /// completions are acknowledged with no writes. Only local updates are sent.
    pub async fn callback(
        &self,
        key: &WebhookKey,
        id: &str,
        timestamp: &str,
        signature: &str,
        body: &[u8],
        now: i64,
    ) -> std::result::Result<Vec<i64>, CallbackError> {
        let Some(data) = key.callback(id, timestamp, signature, body, now)? else {
            return Ok(vec![]);
        };
        let version = self
            .server()
            .await?
            .filter(|s| s.name == "akou")
            .map(|s| s.version);
        let local = Self {
            notifier: None,
            ..self.clone()
        };
        Ok(apply_job_outcome(&local, &data, version.as_deref()).await?)
    }
}
