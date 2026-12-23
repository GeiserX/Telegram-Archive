mod common;
use async_trait::async_trait;
use common::*;
use serde_json::json;
use std::{
    collections::{BTreeMap, HashSet},
    sync::Mutex,
};
use ta_transcription::*;
use wiremock::MockServer;

#[derive(Default)]
struct Memory {
    rows: Mutex<Rows>,
    media: Vec<Media>,
    copy: Option<CopyCandidate>,
    earlier: usize,
}
#[derive(Default)]
struct Rows {
    cursor: Option<String>,
    claims: Vec<(i64, String, RequestIdentity)>,
    jobs: Vec<OpenJob>,
    outcomes: BTreeMap<i64, Outcome>,
    applied: HashSet<String>,
    skipped: Vec<String>,
    limits: Vec<usize>,
    reject: Option<String>,
    copied: Vec<(i64, i64)>,
}
#[async_trait]
impl Store for Memory {
    type Error = &'static str;
    async fn fill_open(
        &self,
        hash: &str,
        id: Option<&str>,
        outcome: &Outcome,
    ) -> Result<Vec<i64>, Self::Error> {
        let mut db = self.rows.lock().unwrap();
        if db.reject.as_deref() == Some(hash) {
            return Err("write failed");
        }
        if id.is_some_and(|j| db.applied.contains(j)) {
            return Ok(vec![]);
        }
        let ids: Vec<_> = db
            .claims
            .iter()
            .filter(|(row, h, _)| {
                h == hash
                    && !db.outcomes.contains_key(row)
                    && !db
                        .jobs
                        .iter()
                        .any(|j| j.row_id == *row && Some(j.job_id.as_str()) != id)
            })
            .map(|r| r.0)
            .collect();
        if !ids.is_empty()
            && let Some(id) = id
        {
            db.applied.insert(id.to_owned());
        }
        for row in &ids {
            db.outcomes.insert(*row, outcome.clone());
        }
        Ok(ids)
    }
    async fn fill_job(&self, id: &str, outcome: &Outcome) -> Result<Vec<i64>, Self::Error> {
        let mut db = self.rows.lock().unwrap();
        if db.reject.as_deref() == Some(id) {
            return Err("write failed");
        }
        if db.applied.contains(id) {
            return Ok(vec![]);
        }
        let ids: Vec<_> = db
            .jobs
            .iter()
            .filter(|j| j.job_id == id && !db.outcomes.contains_key(&j.row_id))
            .map(|j| j.row_id)
            .collect();
        if !ids.is_empty() {
            db.applied.insert(id.to_owned());
        }
        for row in &ids {
            db.outcomes.insert(*row, outcome.clone());
        }
        Ok(ids)
    }
    async fn finish(
        &self,
        row: i64,
        id: Option<&str>,
        outcome: &Outcome,
    ) -> Result<bool, Self::Error> {
        let mut db = self.rows.lock().unwrap();
        if db.outcomes.contains_key(&row) {
            return Ok(false);
        }
        if let Some(id) = id {
            db.applied.insert(id.into());
        }
        db.outcomes.insert(row, outcome.clone());
        Ok(true)
    }
    async fn attach(&self, row: i64, id: &str, status: OpenStatus) -> Result<(), Self::Error> {
        let mut db = self.rows.lock().unwrap();
        if let Some(job) = db.jobs.iter_mut().find(|j| j.row_id == row) {
            job.status = status;
            return Ok(());
        }
        let hash = db.claims.iter().find(|r| r.0 == row).unwrap().1.clone();
        db.jobs.push(OpenJob {
            row_id: row,
            job_id: id.into(),
            content_hash: hash,
            status,
            stored_at: 0,
        });
        Ok(())
    }
    async fn open_jobs(&self, _: i64) -> Result<Vec<OpenJob>, Self::Error> {
        let db = self.rows.lock().unwrap();
        Ok(db
            .jobs
            .iter()
            .filter(|j| !db.outcomes.contains_key(&j.row_id))
            .cloned()
            .collect())
    }
    async fn cursor(&self) -> Result<Option<String>, Self::Error> {
        Ok(self.rows.lock().unwrap().cursor.clone())
    }
    async fn set_cursor(&self, c: &str) -> Result<(), Self::Error> {
        self.rows.lock().unwrap().cursor = Some(c.into());
        Ok(())
    }
}
#[async_trait]
impl Queue for Memory {
    async fn waiting(
        &self,
        _: i64,
        _: &DrainSettings,
        limit: usize,
        _: i64,
    ) -> Result<Vec<Media>, Self::Error> {
        self.rows.lock().unwrap().limits.push(limit);
        Ok(self.media.clone())
    }
    async fn enqueue(
        &self,
        _: i64,
        m: &Media,
        identity: &RequestIdentity,
    ) -> Result<Option<Claim>, Self::Error> {
        let mut db = self.rows.lock().unwrap();
        let row_id = db.claims.len() as i64 + 1;
        db.claims.push((
            row_id,
            m.content_hash.clone().unwrap_or_default(),
            identity.clone(),
        ));
        Ok(Some(Claim {
            row_id,
            earlier_attempts: self.earlier,
        }))
    }
    async fn skip(&self, _: i64, _: &Media, reason: &str) -> Result<(), Self::Error> {
        self.rows.lock().unwrap().skipped.push(reason.into());
        Ok(())
    }
    async fn find_copy(
        &self,
        _: i64,
        _: &Media,
        _: &RequestIdentity,
    ) -> Result<Option<CopyCandidate>, Self::Error> {
        Ok(self.copy.clone())
    }
    async fn copy(&self, row: i64, from: i64, outcome: &Outcome) -> Result<(), Self::Error> {
        self.rows.lock().unwrap().copied.push((row, from));
        self.finish(row, None, outcome).await.map(|_| ())
    }
}
fn akou() -> ServerInfo {
    ServerInfo {
        name: "akou".into(),
        version: "3".into(),
        jobs: true,
        retain_days: 1,
    }
}
fn media(path: &std::path::Path, id: usize) -> Media {
    Media {
        id: id.to_string(),
        path: path.into(),
        kind: "voice".into(),
        duration: Some(1.),
        content_hash: Some(format!("h{id}")),
        last_error: None,
    }
}
fn fixture(n: usize) -> (tempfile::NamedTempFile, Memory) {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), b"synthetic").unwrap();
    let queue = Memory {
        media: (1..=n).map(|i| media(file.path(), i)).collect(),
        ..Default::default()
    };
    (file, queue)
}
async fn detect(s: &MockServer) {
    reply(
        s,
        "GET",
        "/v1/server",
        200,
        json!({"name":"akou","version":"3","capabilities":{"jobs":true}}),
    )
    .await;
    reply(s, "GET", "/v1/events", 200, json!({"events":[]})).await;
}
#[tokio::test]
async fn feed_replays_only_unstored_rows_and_follows_local_result_route() {
    let s = MockServer::start().await;
    let c = client(&s, json!({}));
    let (_file, q) = fixture(3);
    for i in [1, 1, 2] {
        q.enqueue(1, &q.media[i - 1], &c.identity(&akou()))
            .await
            .unwrap();
    }
    for (row, job) in [(1, "job/a"), (2, "job/a"), (3, "b")] {
        q.attach(row, job, OpenStatus::Running).await.unwrap();
    }
    q.rows.lock().unwrap().reject = Some("b".into());
    let page = json!({"events":[{"type":"other"},{"type":"transcription.completed","data":{"deleted":true,"job_id":"gone"}},
        {"type":"transcription.completed","data":{"job_id":"job/a","metadata":{"content_hash":"h1"},"result_url":"https://ignored.invalid"}},
        {"type":"transcription.cancelled","data":{"job_id":"b","metadata":{"content_hash":"h2"}},"cursor":8}]});
    for _ in 0..2 {
        reply(&s, "GET", "/v1/events", 200, page.clone()).await;
        reply(
            &s,
            "GET",
            "/v1/jobs/job%2Fa/result",
            200,
            json!({"text":"ok","words":42}),
        )
        .await;
    }
    reply(
        &s,
        "GET",
        "/v1/events",
        200,
        json!({"cursor":8,"events":[]}),
    )
    .await;
    assert!(matches!(
        reconcile_events(&q, &c, &akou()).await,
        Err(ReconcileError::Store("write failed"))
    ));
    assert_eq!(q.cursor().await.unwrap(), None);
    q.rows.lock().unwrap().reject = None;
    q.enqueue(2, &q.media[0], &c.identity(&akou()))
        .await
        .unwrap();
    assert_eq!(reconcile_events(&q, &c, &akou()).await.unwrap(), 1);
    assert_eq!(q.cursor().await.unwrap().as_deref(), Some("8"));
    assert_eq!(
        s.received_requests()
            .await
            .unwrap()
            .last()
            .unwrap()
            .url
            .query(),
        Some("after=8")
    );
    let rows = q.rows.lock().unwrap();
    assert_eq!(rows.outcomes.len(), 3);
    assert_eq!(json!(rows.outcomes[&1])["text"], "ok");
    assert_eq!(rows.outcomes[&1], rows.outcomes[&2]);
    assert_eq!(json!(rows.outcomes[&3])["error"], "cancelled");
}
#[tokio::test]
async fn transient_result_error_preserves_cursor() {
    let s = MockServer::start().await;
    let c = client(&s, json!({}));
    reply(
        &s,
        "GET",
        "/v1/events",
        200,
        json!({"cursor":2,"events":[{"type":"transcription.completed","data":{"job_id":"j"}}]}),
    )
    .await;
    reply(&s, "GET", "/v1/jobs/j/result", 401, json!({})).await;
    let q = Memory::default();
    assert!(
        matches!(reconcile_events(&q,&c,&akou()).await,Err(ReconcileError::Request(e)) if e.refused())
    );
    assert!(q.cursor().await.unwrap().is_none());
}

#[tokio::test]
async fn stragglers_expire_poll_and_fetch_flat_results() {
    let s = MockServer::start().await;
    let c = client(&s, json!({}));
    let (_file, q) = fixture(5);
    for (index, age) in [600, 86401, 601, 601, 601].into_iter().enumerate() {
        let row = index as i64 + 1;
        q.enqueue(1, &q.media[index], &c.identity(&akou()))
            .await
            .unwrap();
        q.attach(row, &row.to_string(), OpenStatus::Queued)
            .await
            .unwrap();
        q.rows.lock().unwrap().jobs[index].stored_at = 100000 - age;
    }
    reply(&s, "GET", "/v1/jobs/3", 404, json!({})).await;
    reply(&s, "GET", "/v1/jobs/4", 200, json!({"status":"running"})).await;
    reply(&s, "GET", "/v1/jobs/5", 200, json!({"status":"done"})).await;
    reply(
        &s,
        "GET",
        "/v1/jobs/5/result",
        200,
        json!({"status":"done","text":"five"}),
    )
    .await;
    assert_eq!(
        poll_stragglers(&q, &c, &akou(), 1, 100000).await.unwrap(),
        3
    );
    let rows = q.rows.lock().unwrap();
    assert_eq!(json!(rows.outcomes[&2])["error"], "expired");
    assert_eq!(json!(rows.outcomes[&3])["error"], "not_found");
    assert_eq!(rows.jobs[3].status, OpenStatus::Running);
    assert_eq!(json!(rows.outcomes[&5])["text"], "five");
    assert_eq!(rows.outcomes.len(), 3);
}

#[tokio::test]
async fn job_drain_pending_mismatch_and_completed_replay() {
    let s = MockServer::start().await;
    let mut c = client(&s, json!({}));
    let (_file, mut q) = fixture(3);
    q.earlier = 2;
    q.rows.lock().unwrap().applied.insert("old".into());
    detect(&s).await;
    reply(
        &s,
        "POST",
        "/v1/jobs",
        202,
        json!({"id":"j","status":"running","preset":"fast"}),
    )
    .await;
    reply(
        &s,
        "POST",
        "/v1/jobs",
        200,
        json!({"id":"k","status":"done","diarize":true}),
    )
    .await;
    reply(
        &s,
        "POST",
        "/v1/jobs",
        200,
        json!({"id":"old","status":"done","result":{"text":"ok"}}),
    )
    .await;
    let stats = drain_transcriptions(&q, 1, &mut c, &DrainSettings::default())
        .await
        .unwrap();
    assert_eq!((stats.submitted, stats.failed, stats.done), (1, 1, 1));
    let requests = s.received_requests().await.unwrap();
    assert_eq!(requests[2].headers["idempotency-key"], "h1.004f8bdc16fb.2");
    let rows = q.rows.lock().unwrap();
    assert_eq!(rows.jobs[0].status, OpenStatus::Running);
    assert_eq!(json!(rows.outcomes[&2])["error"], "options_mismatch");
    assert_eq!(json!(rows.outcomes[&3])["text"], "ok");
}
#[tokio::test]
async fn open_jobs_reduce_budget_and_5xx_leaves_job_queued() {
    let s = MockServer::start().await;
    let mut c = client(&s, json!({}));
    let (_file, q) = fixture(4);
    q.rows.lock().unwrap().jobs.push(OpenJob {
        row_id: 42,
        job_id: "j".into(),
        content_hash: "h".into(),
        stored_at: i64::MAX,
        status: OpenStatus::Running,
    });
    detect(&s).await;
    for _ in 0..3 {
        reply(&s, "POST", "/v1/jobs", 503, json!({})).await;
    }
    let settings = DrainSettings {
        per_run: 3,
        ..Default::default()
    };
    let stats = drain_transcriptions(&q, 2, &mut c, &settings)
        .await
        .unwrap();
    assert_eq!(stats.refused, 1);
    let rows = q.rows.lock().unwrap();
    assert_eq!(rows.limits, [2]);
    assert!(rows.outcomes.is_empty());
    assert_eq!(rows.claims.len(), 1);
}

#[tokio::test]
async fn sync_stalls_charge_row_and_refusals_stop_at_two_until_answered() {
    for (codes, expected) in [
        (vec![503, 503, 503], (0, 0, 1, 0)),
        (vec![422, 422], (0, 2, 0, 0)),
        (vec![200, 422, 422, 402], (1, 2, 0, 1)),
        (vec![404], (0, 0, 0, 1)),
    ] {
        let s = MockServer::start().await;
        let (_file, q) = fixture(5);
        let mut c = client(&s, json!({"provider":"deepgram"}));
        for code in codes {
            reply(&s, "POST", "/v1/listen", code, json!({})).await;
        }
        let stats = drain_transcriptions(&q, 1, &mut c, &DrainSettings::default())
            .await
            .unwrap();
        assert_eq!(
            (stats.done, stats.failed, stats.stalled, stats.refused),
            expected
        );
        assert_eq!(stats.file_refusals, stats.failed);
        assert_eq!(
            q.rows.lock().unwrap().outcomes.len(),
            stats.done + stats.failed + stats.stalled
        );
    }
}

#[tokio::test]
async fn copy_requires_actual_speakers_and_file_checks_cost_no_budget() {
    let s = MockServer::start().await;
    let (_file, mut q) = fixture(4);
    q.media[0].path = q.media[0].path.with_extension("absent");
    q.media[0].last_error = Some("file_missing".into());
    q.media[1].duration = Some(2000.);
    q.media[2].content_hash = None;
    q.copy = Some(CopyCandidate {
        row_id: 25,
        engine_version: None,
        transcript: Transcript {
            segments: vec![Segment {
                speaker: Some("s?".into()),
                ..Default::default()
            }],
            ..Default::default()
        },
    });
    let mut c = client(&s, json!({"provider":"deepgram","diarize":true}));
    for _ in 0..2 {
        reply(&s, "POST", "/v1/listen", 200, json!({})).await;
    }
    let stats = drain_transcriptions(
        &q,
        2,
        &mut c,
        &DrainSettings {
            per_run: 3,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!((stats.noop, stats.skipped, stats.done), (1, 1, 2));
    assert_eq!(q.rows.lock().unwrap().claims[0].1.len(), 64);
    q.media.truncate(2);
    q.copy.as_mut().unwrap().transcript.segments[0].speaker = Some("A".into());
    let stats = drain_transcriptions(&q, 2, &mut c, &DrainSettings::default())
        .await
        .unwrap();
    // With a genuine speaker both digests can reuse the transcript,
    // including the missing file. Neither requires another upload.
    assert_eq!((stats.copied, stats.failed), (2, 0));
    let rows = q.rows.lock().unwrap();
    assert_eq!(rows.copied, [(3, 25), (4, 25)]);
    assert_eq!(rows.claims[2].1, "h1");
    assert_eq!(rows.claims[3].1, "h2");
}
#[tokio::test]
async fn timer_avoids_server_when_only_checking_missing_files() {
    let s = MockServer::start().await;
    let mut c = client(&s, json!({}));
    let (_file, mut q) = fixture(1);
    q.media[0].last_error = Some("file_missing".into());
    assert!(
        !transcription_waiting(&q, 42, &DrainSettings::default())
            .await
            .unwrap()
    );
    assert!(
        drain_if_waiting(&q, 42, &mut c, &DrainSettings::default())
            .await
            .unwrap()
            .is_none()
    );
    assert!(s.received_requests().await.unwrap().is_empty());
}

// A quarter second of silent PCM. The integration test exercises local
// ffprobe and ffmpeg when installed, with no fixture downloads.
fn wav() -> Vec<u8> {
    let mut bytes = b"RIFF".to_vec();
    bytes.extend(8036_u32.to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16_u32.to_le_bytes());
    bytes.extend(1_u16.to_le_bytes());
    bytes.extend(1_u16.to_le_bytes());
    bytes.extend(16000_u32.to_le_bytes());
    bytes.extend(32000_u32.to_le_bytes());
    bytes.extend(2_u16.to_le_bytes());
    bytes.extend(16_u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(8000_u32.to_le_bytes());
    bytes.resize(8044, 0);
    bytes
}

#[tokio::test]
async fn oversized_upload_is_retried_as_opus_under_its_own_key() {
    if ["ffmpeg", "ffprobe"].iter().any(|tool| {
        std::process::Command::new(tool)
            .arg("-version")
            .output()
            .is_err()
    }) {
        return;
    }
    let s = MockServer::start().await;
    let mut c = client(&s, json!({}));
    let file = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
    std::fs::write(file.path(), wav()).unwrap();
    let probe = probe_audio(file.path()).await.unwrap();
    assert!(probe.has_audio);
    assert_eq!(probe.duration, Some(0.25));
    let track = extract_audio(file.path()).await.unwrap();
    let temp_name = track.to_path_buf();
    let upload_hash = file_sha256(&track).await.unwrap();
    drop(track);
    assert!(!temp_name.exists());
    let q = Memory {
        media: vec![media(file.path(), 1)],
        ..Default::default()
    };
    detect(&s).await;
    reply(&s, "POST", "/v1/jobs", 413, json!({})).await;
    reply(
        &s,
        "POST",
        "/v1/jobs",
        202,
        json!({"id":"ok","status":"queued"}),
    )
    .await;
    let stats = drain_transcriptions(&q, 1, &mut c, &DrainSettings::default())
        .await
        .unwrap();
    assert_eq!((stats.submitted, stats.file_refusals), (1, 0));
    let requests = s.received_requests().await.unwrap();
    assert_eq!(requests[2].headers["idempotency-key"], "h1.004f8bdc16fb");
    assert_eq!(
        requests[3].headers["idempotency-key"],
        format!("{upload_hash}.004f8bdc16fb")
    );
    let body = String::from_utf8_lossy(&requests[3].body);
    assert!(body.contains(".ogg\"") && body.contains("OggS") && body.contains("OpusHead"));
    assert!(body.contains("{\"content_hash\":\"h1\"}"));
}

#[tokio::test]
async fn configured_akou_never_sends_to_sync_server() {
    let s = MockServer::start().await;
    let mut c = client(&s, json!({"provider":"akou"}));
    let (_file, q) = fixture(1);
    reply(&s, "GET", "/v1/server", 404, json!({})).await;
    assert_eq!(
        drain_transcriptions(&q, 1, &mut c, &DrainSettings::default())
            .await
            .unwrap(),
        DrainStats::default()
    );
    assert!(q.rows.lock().unwrap().claims.is_empty());
    assert_eq!(s.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn signed_callback_fills_only_rows_holding_its_job() {
    let s = MockServer::start().await;
    let c = client(&s, json!({}));
    let (_file, q) = fixture(3);
    for (index, mut m) in q.media.clone().into_iter().enumerate() {
        m.content_hash = Some("h".into());
        q.enqueue(index as i64, &m, &c.identity(&akou()))
            .await
            .unwrap();
    }
    q.attach(3, "another-job", OpenStatus::Queued)
        .await
        .unwrap();
    let key = WebhookKey::parse("whsec_c3ludGhldGlj").unwrap();
    // Rows 1 and 2 share the audio but hold no job: they may be later
    // attempts. A jobless delivery and another job's outcome leave them open.
    let raw=br#"{"type":"transcription.completed","data":{"text":"ok","metadata":{"content_hash":"h"}}}"#;
    let data = key
        .callback(
            "msg",
            "1000",
            "v1,0SEJIEXl1Ujlcglee4Wuyf8zm+FAYwdmQCzvUp3q4hU=",
            raw,
            1000,
        )
        .unwrap()
        .unwrap();
    assert!(
        apply_job_outcome(&q, &data, Some("3"))
            .await
            .unwrap()
            .is_empty()
    );
    let mut other = data.clone();
    other["job_id"] = "earlier-job".into();
    assert!(
        apply_job_outcome(&q, &other, Some("3"))
            .await
            .unwrap()
            .is_empty()
    );
    let mut own = data.clone();
    own["job_id"] = "another-job".into();
    assert_eq!(apply_job_outcome(&q, &own, Some("3")).await.unwrap(), [3]);
    assert!(
        apply_job_outcome(&q, &own, Some("3"))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(q.open_jobs(2).await.unwrap().is_empty());
    let outcomes = q.rows.lock().unwrap().outcomes.len();
    assert_eq!(outcomes, 1);
    assert!(s.received_requests().await.unwrap().is_empty());
}

/// The lines since the last call, without those of ffprobe and ffmpeg,
/// which come once per process.
fn said(log: &ta_say::Captured) -> Vec<String> {
    let mut said = log.take();
    said.retain(|l| !l.contains("Transcription: ff"));
    said
}

/// A user sees why a voice note stays without text: the server's answer, one
/// line for a run that sent nothing, and the counts of a run.
#[tokio::test]
async fn a_drain_logs_what_the_server_did() {
    let summary = |counts: &str| {
        format!(
            "INFO - telegram_archive.transcription - Transcription drain: {counts}; 0 filled from the event feed, 0 from the poll"
        )
    };
    // Nothing answers: one line, and no summary of a run that never began.
    // No server uses port 1. macOS lets a port that is bound but does not
    // listen time out. An HTTP status, even a 503, is an answer.
    let (_file, q) = fixture(3);
    let mut c = TranscriptionClient::new(
        "http://127.0.0.1:1",
        "synthetic",
        serde_json::from_value(json!({})).unwrap(),
    )
    .unwrap();
    let log = ta_say::capture();
    drain_transcriptions(&q, 1, &mut c, &DrainSettings::default())
        .await
        .unwrap();
    assert_eq!(
        said(&log),
        [
            "WARNING - telegram_archive.transcription - Transcription server unreachable (connect_error); skipping this run"
        ]
    );
    // The configured provider is not the server that answers.
    let s = MockServer::start().await;
    let mut c = client(&s, json!({"provider":"akou"}));
    reply(&s, "GET", "/v1/server", 404, json!({})).await;
    drain_transcriptions(&q, 1, &mut c, &DrainSettings::default())
        .await
        .unwrap();
    assert_eq!(
        said(&log),
        [
            "WARNING - telegram_archive.transcription - Transcription: TRANSCRIPTION_PROVIDER=akou but the server did not answer as akou with jobs; nothing sent, the media stays queued"
        ]
    );
    // Two refused files end the run and name the settings to check.
    let s = MockServer::start().await;
    let (_file, q) = fixture(5);
    let mut c = client(&s, json!({"provider":"deepgram"}));
    for _ in 0..2 {
        reply(&s, "POST", "/v1/listen", 422, json!({})).await;
    }
    drain_transcriptions(&q, 1, &mut c, &DrainSettings::default())
        .await
        .unwrap();
    assert_eq!(
        said(&log),
        [
            "WARNING - telegram_archive.transcription - Transcription failed (HTTP 422)",
            "WARNING - telegram_archive.transcription - Transcription failed (HTTP 422)",
            "WARNING - telegram_archive.transcription - Transcription server refused 2 files and answered none this run; ending the run. Check TRANSCRIPTION_MODEL and TRANSCRIPTION_LANGUAGE",
            &summary(
                "0 done, 0 copied, 2 failed, 0 skipped, 0 submitted, 0 refused, 0 unreachable, 0 sent back to download of 5 media"
            ),
        ]
    );
    // A request the server refuses for the account ends the run at once.
    let s = MockServer::start().await;
    let (_file, q) = fixture(5);
    let mut c = client(&s, json!({"provider":"deepgram"}));
    reply(&s, "POST", "/v1/listen", 401, json!({})).await;
    drain_transcriptions(&q, 1, &mut c, &DrainSettings::default())
        .await
        .unwrap();
    assert_eq!(
        said(&log),
        [
            "WARNING - telegram_archive.transcription - Transcription server refused the request (HTTP 401); the media stays queued",
            &summary(
                "0 done, 0 copied, 0 failed, 0 skipped, 0 submitted, 1 refused, 0 unreachable, 0 sent back to download of 5 media"
            ),
        ]
    );
}

/// An answer that fits no request is named, and the drain goes on.
#[tokio::test]
async fn a_drain_logs_the_answers_it_cannot_use() {
    let s = MockServer::start().await;
    let (_file, q) = fixture(2);
    let mut c = client(&s, json!({}));
    let akou = json!({"name":"akou","version":"3","capabilities":{"jobs":true}});
    reply(&s, "GET", "/v1/server", 200, akou).await;
    reply(&s, "GET", "/v1/events", 400, json!({})).await;
    reply(&s, "POST", "/v1/jobs", 400, json!({})).await;
    let done = json!({"id":"k","status":"done"});
    reply(&s, "POST", "/v1/jobs", 200, done).await;
    reply(&s, "GET", "/v1/jobs/k/result", 400, json!({})).await;
    let log = ta_say::capture();
    drain_transcriptions(&q, 1, &mut c, &DrainSettings::default())
        .await
        .unwrap();
    assert_eq!(
        said(&log)[..3],
        [
            "WARNING - telegram_archive.transcription - Transcription reconcile stopped (HTTP 400)",
            "WARNING - telegram_archive.transcription - Transcription job refused (HTTP 400)",
            "WARNING - telegram_archive.transcription - Transcription result not read yet (HTTP 400)",
        ]
    );
}

/// The timer does not wait for a drain that is still running.
#[tokio::test]
async fn a_tick_during_a_drain_logs_a_debug_line() {
    let s = MockServer::start().await;
    let settings = DrainSettings::default();
    let q = Memory::default();
    let mut running = client(&s, json!({}));
    let mut timer = client(&s, json!({}));
    detect(&s).await;
    let log = ta_say::capture();
    // The first one waits for the server, or for another test's drain.
    let (_, skipped) = tokio::join!(
        biased;
        drain_transcriptions(&q, 1, &mut running, &settings),
        drain_if_waiting(&q, 1, &mut timer, &settings),
    );
    assert!(skipped.unwrap().is_none());
    assert_eq!(
        said(&log)[0],
        "DEBUG - telegram_archive.transcription - Transcription: a drain is already running; the timer skips this tick"
    );
}

/// A drain that only looked is a debug line: the timer runs one every few
/// minutes.
#[tokio::test]
async fn an_idle_drain_logs_only_a_debug_line() {
    let s = MockServer::start().await;
    let mut c = client(&s, json!({}));
    detect(&s).await;
    let log = ta_say::capture();
    drain_transcriptions(&Memory::default(), 1, &mut c, &DrainSettings::default())
        .await
        .unwrap();
    assert_eq!(
        said(&log),
        [
            "DEBUG - telegram_archive.transcription - Transcription drain: 0 done, 0 copied, 0 failed, 0 skipped, 0 submitted, 0 refused, 0 unreachable, 0 sent back to download of 0 media; 0 filled from the event feed, 0 from the poll"
        ]
    );
}

/// 9.16.0 names the callback setting when akou does not accept its host, and
/// the answer that fits no request.
#[tokio::test]
async fn a_refused_callback_and_a_wrong_answer_are_logged() {
    let s = MockServer::start().await;
    let mut c = client(&s, json!({}));
    let (_file, q) = fixture(3);
    detect(&s).await;
    let done = json!({"id":"k","status":"done","diarize":true});
    reply(&s, "POST", "/v1/jobs", 200, done).await;
    let refusal = json!({"error":{"code":"callback_not_allowed"}});
    reply(&s, "POST", "/v1/jobs", 403, refusal).await;
    let log = ta_say::capture();
    drain_transcriptions(&q, 1, &mut c, &DrainSettings::default())
        .await
        .unwrap();
    assert_eq!(
        said(&log)[..2],
        [
            "WARNING - telegram_archive.transcription - Transcription job answered with other options than asked; stored as failed",
            "WARNING - telegram_archive.transcription - Transcription: akou refused TRANSCRIPTION_CALLBACK_URL (callback_not_allowed); add its host to the key's callback-host allowlist or unset it. Ending this run",
        ]
    );
}

/// A file the server finds too large names the setting that avoids it.
#[tokio::test]
async fn a_file_too_large_for_the_server_names_the_setting() {
    let s = MockServer::start().await;
    let mut c = client(&s, json!({"provider":"deepgram"}));
    let (_file, q) = fixture(1);
    reply(&s, "POST", "/v1/listen", 413, json!({})).await;
    let settings = DrainSettings {
        max_upload_mb: Some(25),
        ..Default::default()
    };
    let log = ta_say::capture();
    drain_transcriptions(&q, 1, &mut c, &settings)
        .await
        .unwrap();
    let said = said(&log);
    assert!(
        said[0].starts_with(
            "WARNING - telegram_archive.transcription - Transcription server refused a file as too large (HTTP 413)"
        ) && said[0].contains("TRANSCRIPTION_MAX_UPLOAD_MB (25 MB)"),
        "{said:?}"
    );
}
