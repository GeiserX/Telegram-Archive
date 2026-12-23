use crate::{
    Outcome, Preset, Provider, ReconcileError, STALE_SECONDS, ServerInfo, Store, Submission,
    Transcript, TranscriptionClient, TranscriptionError, Upload, extract_audio, file_sha256,
    options_tag, poll_stragglers, probe_audio, real_speaker_label, reconcile_events,
    store::finish_job,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{LazyLock, Mutex},
    time::SystemTime,
};

#[derive(Debug, Clone)]
pub struct Media {
    pub id: String,
    /// Local path resolved by the archive adapter.
    pub path: PathBuf,
    pub kind: String,
    pub duration: Option<f64>,
    pub content_hash: Option<String>,
    /// Reason on the newest row, only when that row failed.
    pub last_error: Option<String>,
}
impl Media {
    // A successful open can still be followed by a read error. Recheck
    // every block before retrying, even if the archive already has a hash.
    async fn prepare_digest(&mut self) -> bool {
        let recheck = self.last_error.as_deref() == Some("file_unreadable");
        if recheck || self.content_hash.is_none() {
            match file_sha256(&self.path).await {
                Ok(hash) => {
                    self.content_hash.get_or_insert(hash);
                }
                // A first failure still needs a row. A failed recheck is free.
                Err(_) => return !recheck,
            }
        }
        true
    }

    fn file_check(&self) -> bool {
        matches!(
            self.last_error.as_deref(),
            Some("file_missing" | "file_unreadable")
        )
    }
}

#[derive(Clone, Debug)]
pub struct DrainSettings {
    pub enabled: bool,
    pub types: Vec<String>,
    pub priority_chat_ids: Vec<i64>,
    pub per_run: usize,
    pub max_seconds: Option<u64>,
    /// None selects the provider default. Zero disables the limit.
    pub max_upload_mb: Option<u64>,
}
impl Default for DrainSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            types: vec!["voice".into()],
            priority_chat_ids: vec![],
            per_run: 50,
            max_seconds: Some(1800),
            max_upload_mb: None,
        }
    }
}
impl DrainSettings {
    pub fn upload_limit(&self, provider: Provider) -> Option<u64> {
        let mb = self
            .max_upload_mb
            .unwrap_or(if provider == Provider::OpenAi {
                25
            } else {
                500
            });
        (mb > 0).then(|| mb.saturating_mul(1024 * 1024))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestIdentity {
    pub source: Provider,
    pub engine_name: String,
    pub preset: Preset,
    pub diarize: bool,
    pub options_tag: String,
}
impl TranscriptionClient {
    pub fn identity(&self, server: &ServerInfo) -> RequestIdentity {
        RequestIdentity {
            source: self.answer_source(server),
            engine_name: server.engine().into(),
            preset: self.options.preset,
            diarize: self.options.diarize && self.diarizes(server),
            options_tag: options_tag(&self.request_options(server)),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Claim {
    pub row_id: i64,
    /// Number of earlier done or failed rows of this account and media.
    pub earlier_attempts: usize,
}

#[derive(Debug, Clone)]
pub struct CopyCandidate {
    pub row_id: i64,
    pub transcript: Transcript,
    pub engine_version: Option<String>,
}

/// The adapter selects work and owns database-specific repair and copy operations.
/// Stale times are Unix seconds. IDs of media are scoped by account.
#[async_trait]
pub trait Queue: Store {
    /// Return ask-now rows first (even outside settings.types), stale unassigned
    /// rows, then eligible downloads/retries in priority order. File checks may
    /// be returned in addition to the limit. See retry_decision.
    async fn waiting(
        &self,
        account: i64,
        settings: &DrainSettings,
        limit: usize,
        stale_before: i64,
    ) -> Result<Vec<Media>, Self::Error>;
    /// Persist a listener pickup before network discovery, leaving provider
    /// fields unset. Return false if another job already owns the media.
    async fn reserve_download(
        &self,
        _account: i64,
        _media: &Media,
        _preset: Preset,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }
    /// Insert or reuse a queued, unassigned row and record its preset, source,
    /// options and original hash as idempotency_key. None means already handled.
    async fn enqueue(
        &self,
        account: i64,
        media: &Media,
        identity: &RequestIdentity,
    ) -> Result<Option<Claim>, Self::Error>;
    async fn skip(&self, account: i64, media: &Media, reason: &str) -> Result<(), Self::Error>;
    /// Restore a missing file at its path if possible. True means handed back
    /// for download, permissible only when refetch is enabled.
    async fn repair(
        &self,
        _account: i64,
        _media: &Media,
        _refetch: bool,
    ) -> Result<bool, Self::Error> {
        Ok(false)
    }
    /// Only return a done twin matching hash and every identity field, and
    /// only if this media has never had a done row of its own.
    async fn find_copy(
        &self,
        _account: i64,
        _media: &Media,
        _identity: &RequestIdentity,
    ) -> Result<Option<CopyCandidate>, Self::Error> {
        Ok(None)
    }
    /// Persist copied_from_id without copying the job ID.
    async fn copy(&self, row_id: i64, from: i64, outcome: &Outcome) -> Result<(), Self::Error>;
    async fn record_server(&self, _server: &ServerInfo) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    Retire,
    Retry,
    FileCheck,
    ProbeAfter(u64),
}
/// Counts cover previous failures. Content failures exclude environment
/// errors and failures for old bytes. Only one due probe is taken per drain.
pub fn retry_decision(
    reason: &str,
    all: usize,
    content: usize,
    server_recovered: bool,
) -> RetryDecision {
    if all >= 10 || content >= 3 {
        return RetryDecision::Retire;
    }
    match reason {
        "file_missing" | "file_unreadable" => RetryDecision::FileCheck,
        "engine_unavailable"
        | "models_missing"
        | "model_download_failed"
        | "not_found"
        | "expired"
        | "invalid_job"
        | "invalid_json"
            if !server_recovered =>
        {
            RetryDecision::ProbeAfter(if all < 2 { 0 } else { 3600 << (all - 2) })
        }
        _ => RetryDecision::Retry,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Disposition {
    Done,
    Failed,
    Skipped,
    Submitted,
    Refused,
    Unreachable,
    Stalled,
    Noop,
    Copied,
    Refetch,
}
impl Disposition {
    pub fn stops_run(self) -> bool {
        matches!(self, Self::Refused | Self::Unreachable | Self::Stalled)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DrainStats {
    pub done: usize,
    pub failed: usize,
    pub skipped: usize,
    pub submitted: usize,
    pub refused: usize,
    pub unreachable: usize,
    pub stalled: usize,
    pub noop: usize,
    pub copied: usize,
    pub refetch: usize,
    pub reconciled: usize,
    pub polled: usize,
    pub file_refusals: usize,
}
impl DrainStats {
    fn count(&mut self, d: Disposition) {
        use Disposition::*;
        let n = match d {
            Done => &mut self.done,
            Failed => &mut self.failed,
            Skipped => &mut self.skipped,
            Submitted => &mut self.submitted,
            Refused => &mut self.refused,
            Unreachable => &mut self.unreachable,
            Stalled => &mut self.stalled,
            Noop => &mut self.noop,
            Copied => &mut self.copied,
            Refetch => &mut self.refetch,
        };
        *n += 1;
    }

    /// One info line for a drain that did something, a debug line for one
    /// that only looked: the timer runs one every few minutes.
    fn log_summary(&self, media: usize) {
        let idle = Self {
            noop: self.noop,
            ..Self::default()
        };
        let line = format!(
            "Transcription drain: {} done, {} copied, {} failed, {} skipped, {} submitted, {} refused, {} unreachable, {} sent back to download of {media} media; {} filled from the event feed, {} from the poll",
            self.done,
            self.copied,
            self.failed + self.stalled,
            self.skipped,
            self.submitted,
            self.refused,
            self.unreachable,
            self.refetch,
            self.reconciled,
            self.polled
        );
        if *self == idle {
            ta_say::say!(Debug, "transcription", "{line}");
        } else {
            ta_say::say!(Info, "transcription", "{line}");
        }
    }
}

#[derive(Debug, Default)]
pub struct RunState {
    pub answered: bool,
    pub file_refusals: usize,
}

const NOT_AKOU: &str = "Transcription: TRANSCRIPTION_PROVIDER=akou but the server did not answer as akou with jobs; nothing sent, the media stays queued";

type FlightKey = (i64, String);
static IN_FLIGHT: LazyLock<Mutex<HashSet<FlightKey>>> = LazyLock::new(Mutex::default);
static DRAIN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
struct Flight(FlightKey);
impl Flight {
    fn acquire(account: i64, media: &Media) -> Option<Self> {
        let key = (account, media.id.clone());
        if !IN_FLIGHT.lock().unwrap().insert(key.clone()) {
            return None;
        }
        Some(Self(key))
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        IN_FLIGHT.lock().unwrap().remove(&self.0);
    }
}

/// Process a listener download under the same in-flight guard as the drain.
/// Discovery can outlive a timer tick or fail before a provider is known.
pub async fn transcribe_download<Q: Queue>(
    queue: &Q,
    account: i64,
    media: Media,
    client: &mut TranscriptionClient,
    settings: &DrainSettings,
) -> Result<Disposition, Q::Error> {
    if !settings.enabled {
        return Ok(Disposition::Noop);
    }
    let Some(_flight) = Flight::acquire(account, &media) else {
        return Ok(Disposition::Noop);
    };
    if matches!(client.options.provider, Provider::Auto | Provider::Akou)
        && !media.file_check()
        && !queue
            .reserve_download(account, &media, client.options.preset)
            .await?
    {
        return Ok(Disposition::Noop);
    }
    let server = match client.detect_server().await {
        Ok(server) => server,
        Err(e) => {
            unreachable_server(&e);
            return Ok(Disposition::Unreachable);
        }
    };
    Worker {
        queue,
        account,
        client,
        settings,
        server: &server,
        state: RunState::default(),
    }
    .process(media, false)
    .await
}

fn unreachable_server(e: &TranscriptionError) {
    ta_say::say!(
        Warn,
        "transcription",
        "Transcription server unreachable ({e}); the media stays queued"
    );
}

/// The error's reason is one of our own codes or a checked code of the server.
fn refused_server(e: &TranscriptionError, job: bool) {
    if job && e.reason == "callback_not_allowed" {
        ta_say::say!(
            Warn,
            "transcription",
            "Transcription: akou refused TRANSCRIPTION_CALLBACK_URL (callback_not_allowed); add its host to the key's callback-host allowlist or unset it. Ending this run"
        );
        return;
    }
    let what = if job { "job" } else { "request" };
    ta_say::say!(
        Warn,
        "transcription",
        "Transcription server refused the {what} ({e}); the media stays queued"
    );
}

fn failed_file(e: &TranscriptionError, job: bool) {
    match e.reason.as_str() {
        "options_mismatch" if job => ta_say::say!(
            Warn,
            "transcription",
            "Transcription job answered with other options than asked; stored as failed"
        ),
        _ if job => ta_say::say!(Warn, "transcription", "Transcription job refused ({e})"),
        _ => ta_say::say!(Warn, "transcription", "Transcription failed ({e})"),
    }
}

pub struct Worker<'a, Q> {
    pub queue: &'a Q,
    pub client: &'a mut TranscriptionClient,
    pub server: &'a ServerInfo,
    pub settings: &'a DrainSettings,
    pub account: i64,
    pub state: RunState,
}

impl<Q: Queue> Worker<'_, Q> {
    async fn fail(&self, row: i64, reason: &str) -> Result<Disposition, Q::Error> {
        self.record_failure(row, reason, false).await
    }
    async fn record_failure(
        &self,
        row: i64,
        reason: &str,
        synchronous: bool,
    ) -> Result<Disposition, Q::Error> {
        self.queue
            .finish(
                row,
                None,
                &Outcome::Failed {
                    source: self.client.answer_source(self.server),
                    engine_name: synchronous.then(|| self.server.engine().to_owned()),
                    engine_version: self
                        .server
                        .version()
                        .filter(|_| synchronous)
                        .map(str::to_owned),
                    error: reason.into(),
                },
            )
            .await?;
        Ok(Disposition::Failed)
    }
    async fn skip(&self, media: &Media, reason: &str) -> Result<Disposition, Q::Error> {
        self.queue.skip(self.account, media, reason).await?;
        Ok(Disposition::Skipped)
    }
    async fn send(
        &mut self,
        claim: Claim,
        upload: &Upload,
        filename: &str,
        hash: &str,
        upload_hash: &str,
    ) -> Result<Submission, TranscriptionError> {
        if self.server.job_path() {
            return self
                .client
                .submit_attempt(
                    self.server,
                    upload,
                    filename,
                    hash,
                    upload_hash,
                    claim.earlier_attempts,
                )
                .await;
        }
        let transcript = self
            .client
            .transcribe(self.server, upload, filename)
            .await?;
        Ok(Submission::Finished {
            job_id: None,
            outcome: Box::new(Outcome::Done {
                source: self.client.answer_source(self.server),
                engine_name: self.server.engine().into(),
                engine_version: self.server.version().map(str::to_owned),
                transcript,
            }),
        })
    }
    async fn store_answer(
        &mut self,
        row: i64,
        hash: &str,
        result: Result<Submission, TranscriptionError>,
    ) -> Result<Disposition, Q::Error> {
        use Disposition::*;
        let job = self.server.job_path();
        match result {
            Ok(Submission::Pending { job_id, status }) => {
                self.state.answered = true;
                self.queue.attach(row, &job_id, status).await?;
                Ok(Submitted)
            }
            Ok(Submission::Finished { job_id, outcome }) => {
                self.state.answered = true;
                if let Some(job_id) = job_id {
                    finish_job(self.queue, row, hash, &job_id, &outcome).await?;
                } else {
                    self.queue.finish(row, None, &outcome).await?;
                }
                Ok(if matches!(*outcome, Outcome::Done { .. }) {
                    Done
                } else {
                    Failed
                })
            }
            Err(e) if e.transient && (job || !e.stalled) => {
                unreachable_server(&e);
                Ok(Unreachable)
            }
            Err(e)
                if e.refused() || (job && e.server_failed()) || (!job && e.status == Some(404)) =>
            {
                refused_server(&e, job);
                Ok(Refused)
            }
            Err(e) => {
                if job && matches!(e.reason.as_str(), "invalid_job" | "options_mismatch") {
                    self.state.answered = true
                }
                if matches!(e.status, Some(400..=499)) {
                    self.state.file_refusals += 1
                }
                self.record_failure(row, &e.reason, !job).await?;
                failed_file(&e, job);
                Ok(if e.stalled || e.server_failed() {
                    Stalled
                } else {
                    Failed
                })
            }
        }
    }

    /// Handle one local media file. A listener can reuse this entry point after
    /// detection. Set refetch only when a download sweep cannot be in progress.
    pub async fn transcribe_media(
        &mut self,
        media: Media,
        refetch: bool,
    ) -> Result<Disposition, Q::Error> {
        if !self.settings.enabled {
            return Ok(Disposition::Noop);
        }
        let Some(_flight) = Flight::acquire(self.account, &media) else {
            return Ok(Disposition::Noop);
        };
        self.process(media, refetch).await
    }

    async fn process(&mut self, mut media: Media, refetch: bool) -> Result<Disposition, Q::Error> {
        use Disposition::*;
        if self.client.options.provider == Provider::Akou && !self.server.job_path() {
            ta_say::say!(Warn, "transcription", "{NOT_AKOU}");
            return Ok(Refused);
        }
        let identity = self.client.identity(self.server);
        let mut file = tokio::fs::metadata(&media.path)
            .await
            .ok()
            .filter(|m| m.is_file());
        if file.is_none() {
            if self.queue.repair(self.account, &media, refetch).await? && refetch {
                return Ok(Refetch);
            }
            file = tokio::fs::metadata(&media.path)
                .await
                .ok()
                .filter(|m| m.is_file());
        }
        media.content_hash = media.content_hash.filter(|s| !s.is_empty());
        // Repair can leave the file absent on a timer or listener drain.
        // An exact match against the archived digest still needs no upload.
        if media.content_hash.is_some()
            && let Some(copy) = self
                .queue
                .find_copy(self.account, &media, &identity)
                .await?
            && (!identity.diarize
                || copy
                    .transcript
                    .segments
                    .iter()
                    .any(|s| s.speaker.as_deref().and_then(real_speaker_label).is_some()))
        {
            let Some(claim) = self.queue.enqueue(self.account, &media, &identity).await? else {
                return Ok(Noop);
            };
            let outcome = Outcome::Done {
                source: identity.source,
                engine_name: identity.engine_name,
                engine_version: copy.engine_version,
                transcript: copy.transcript,
            };
            self.queue.copy(claim.row_id, copy.row_id, &outcome).await?;
            return Ok(Copied);
        }
        let too_long = |duration: Option<f64>| {
            self.settings
                .max_seconds
                .filter(|&max| duration.is_some_and(|n| n > max as f64))
        };
        if too_long(media.duration).is_none()
            && file.is_some()
            && !(media.kind == "voice" && media.duration.is_some())
            && let Some(probe) = probe_audio(&media.path).await
        {
            media.duration = media.duration.or(probe.duration);
            if !probe.has_audio {
                return self.skip(&media, "no_audio_track").await;
            }
        }
        if let Some(max) = too_long(media.duration) {
            return self
                .skip(&media, &format!("longer than the {max} second limit"))
                .await;
        }
        if file.is_none() && media.last_error.as_deref() == Some("file_missing") {
            return Ok(Noop);
        }
        if file.is_some() && !media.prepare_digest().await {
            return Ok(Noop);
        }
        let Some(claim) = self.queue.enqueue(self.account, &media, &identity).await? else {
            return Ok(Noop);
        };
        let Some(file) = file else {
            return self.fail(claim.row_id, "file_missing").await;
        };
        let Some(hash) = media.content_hash.as_deref() else {
            return self.fail(claim.row_id, "file_unreadable").await;
        };
        self.upload_media(&media, claim, hash, file.len()).await
    }

    async fn upload_media(
        &mut self,
        media: &Media,
        claim: Claim,
        hash: &str,
        file_size: u64,
    ) -> Result<Disposition, Q::Error> {
        let limit = self.settings.upload_limit(self.client.options.provider);
        let over = |size| limit.is_some_and(|cap| size > cap);
        let mut track = if !matches!(media.kind.as_str(), "voice" | "audio") || over(file_size) {
            extract_audio(&media.path).await
        } else {
            None
        };
        loop {
            let (path, upload_hash, filename) = if let Some(track) = &track {
                let Ok(meta) = tokio::fs::metadata(track).await else {
                    return self.fail(claim.row_id, "file_unreadable").await;
                };
                if over(meta.len()) {
                    return self.skip(media, "too_large").await;
                }
                let Ok(key) = file_sha256(track).await else {
                    return self.fail(claim.row_id, "file_unreadable").await;
                };
                (track.to_path_buf(), key, media.path.with_extension("ogg"))
            } else {
                if over(file_size) {
                    return self.skip(media, "too_large").await;
                }
                (media.path.clone(), hash.to_owned(), media.path.clone())
            };
            let filename = filename.file_name().unwrap_or_default().to_string_lossy();
            let result = self
                .send(claim, &Upload::File(path), &filename, hash, &upload_hash)
                .await;
            if !matches!(&result, Err(e) if e.status == Some(413)) {
                return self.store_answer(claim.row_id, hash, result).await;
            }
            if track.is_none() {
                track = extract_audio(&media.path).await;
                if track.is_some() {
                    continue;
                }
            }
            self.state.file_refusals += 1;
            let cap = limit.map_or("no limit".into(), |n| format!("{} MB", n / (1024 * 1024)));
            ta_say::say!(
                Warn,
                "transcription",
                "Transcription server refused a file as too large (HTTP 413) even as its audio track; skipped. Its limit, or a proxy's, is below TRANSCRIPTION_MAX_UPLOAD_MB ({cap}): lower the setting so such files are skipped before they are sent"
            );
            return self.skip(media, "too_large").await;
        }
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub async fn transcription_waiting<Q: Queue>(
    queue: &Q,
    account: i64,
    settings: &DrainSettings,
) -> Result<bool, Q::Error> {
    if !queue.open_jobs(account).await?.is_empty() {
        return Ok(true);
    }
    let sending: HashSet<_> = IN_FLIGHT
        .lock()
        .unwrap()
        .iter()
        .filter(|(owner, _)| *owner == account)
        .map(|(_, id)| id.clone())
        .collect();
    let rows = queue
        .waiting(account, settings, 1 + sending.len(), now() - STALE_SECONDS)
        .await?;
    Ok(rows
        .iter()
        .any(|m| !m.file_check() && !sending.contains(&m.id)))
}

/// Timer entry point. Skip a busy or idle tick and never mark files for download.
pub async fn drain_if_waiting<Q: Queue>(
    queue: &Q,
    account: i64,
    client: &mut TranscriptionClient,
    settings: &DrainSettings,
) -> Result<Option<DrainStats>, Q::Error> {
    let Ok(_guard) = DRAIN.try_lock() else {
        ta_say::say!(
            Debug,
            "transcription",
            "Transcription: a drain is already running; the timer skips this tick"
        );
        return Ok(None);
    };
    if !settings.enabled || !transcription_waiting(queue, account, settings).await? {
        return Ok(None);
    }
    drain(queue, account, client, settings, false)
        .await
        .map(Some)
}

/// Backup entry point. Serialize drains, collect outstanding jobs, then send
/// up to the remaining budget. Store errors propagate to the caller.
pub async fn drain_transcriptions<Q: Queue>(
    queue: &Q,
    account: i64,
    client: &mut TranscriptionClient,
    settings: &DrainSettings,
) -> Result<DrainStats, Q::Error> {
    let _guard = DRAIN.lock().await;
    drain(queue, account, client, settings, true).await
}

async fn drain<Q: Queue>(
    queue: &Q,
    account: i64,
    client: &mut TranscriptionClient,
    settings: &DrainSettings,
    refetch: bool,
) -> Result<DrainStats, Q::Error> {
    let mut stats = DrainStats::default();
    if !settings.enabled {
        return Ok(stats);
    }
    client.verbose = true;
    let skipped = |what: &str, e: &TranscriptionError| {
        ta_say::say!(
            Warn,
            "transcription",
            "Transcription server {what} ({e}); skipping this run"
        );
    };
    let server = match client.detect_server().await {
        Ok(server) => server,
        Err(e) => {
            skipped("unreachable", &e);
            return Ok(stats);
        }
    };
    if client.options.provider == Provider::Akou && !server.job_path() {
        ta_say::say!(Warn, "transcription", "{NOT_AKOU}");
        return Ok(stats);
    }
    let _ = queue.record_server(&server).await;
    let mut limit = settings.per_run.max(1);
    if server.job_path() {
        let collected = async {
            stats.reconciled = reconcile_events(queue, client, &server).await?;
            stats.polled = poll_stragglers(queue, client, &server, account, now()).await?;
            Ok::<_, ReconcileError<Q::Error>>(())
        }
        .await;
        match collected {
            Err(ReconcileError::Store(e)) => return Err(e),
            Err(ReconcileError::Request(e)) if e.stops_reconciliation() => {
                let refused = "refused the feed or the poll";
                skipped(if e.transient { "unreachable" } else { refused }, &e);
                return Ok(stats);
            }
            // An answer this client cannot use; the submit step still runs.
            Err(ReconcileError::Request(e)) => {
                ta_say::say!(
                    Warn,
                    "transcription",
                    "Transcription reconcile stopped ({e})"
                );
            }
            Ok(()) => {}
        }
        limit = limit.saturating_sub(queue.open_jobs(account).await?.len());
        if limit == 0 {
            stats.log_summary(0);
            return Ok(stats);
        }
    }
    let rows = queue
        .waiting(account, settings, limit, now() - STALE_SECONDS)
        .await?;
    let mut worker = Worker {
        queue,
        account,
        client,
        server: &server,
        settings,
        state: RunState::default(),
    };
    let found = rows.len();
    for media in rows {
        let disposition = worker.transcribe_media(media, refetch).await?;
        stats.count(disposition);
        if disposition != Disposition::Noop {
            limit -= 1
        }
        let refusals = worker.state.file_refusals;
        if !worker.state.answered && refusals >= 2 {
            ta_say::say!(
                Warn,
                "transcription",
                "Transcription server refused {refusals} files and answered none this run; ending the run. Check TRANSCRIPTION_MODEL and TRANSCRIPTION_LANGUAGE"
            );
            break;
        }
        if limit == 0 || disposition.stops_run() {
            break;
        }
    }
    stats.log_summary(found);
    stats.file_refusals = worker.state.file_refusals;
    Ok(stats)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_failed_read_after_open_is_a_free_recheck() {
        let dir = tempfile::tempdir().unwrap();
        // A synthetic directory opens as a file on Unix but fails on read.
        let mut media = Media {
            id: "read-error".into(),
            path: dir.path().into(),
            kind: "voice".into(),
            duration: Some(1.0),
            content_hash: Some("stored".into()),
            last_error: Some("file_unreadable".into()),
        };
        assert!(tokio::fs::File::open(&media.path).await.is_ok());
        assert!(!media.prepare_digest().await);
        media.content_hash = None;
        assert!(!media.prepare_digest().await);
        media.last_error = None;
        assert!(media.prepare_digest().await);
        assert!(media.content_hash.is_none());

        media.path = dir.path().join("restored");
        std::fs::write(&media.path, b"synthetic").unwrap();
        media.last_error = Some("file_unreadable".into());
        assert!(media.prepare_digest().await);
        assert_eq!(media.content_hash.unwrap().len(), 64);
    }
}
