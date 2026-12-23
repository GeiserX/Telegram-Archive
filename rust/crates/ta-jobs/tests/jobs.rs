use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqlitePool};
use std::{
    fs,
    sync::{Arc, Mutex},
    time::Duration,
};
use ta_db::Database;
use ta_jobs::{Ask, CallbackError, LocalUpdates, Runner};
use ta_notify::realtime::{Notification, NotificationType};
use ta_transcription::*;
use tempfile::TempDir;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path, query_param},
};

const AUDIO: &[u8] = b"OggS synthetic voice";
const NOW: i64 = 1_800_000_000;

#[derive(Default)]
struct Updates(Mutex<Vec<Value>>);

#[async_trait]
impl LocalUpdates for Updates {
    async fn publish(&self, event: Notification) {
        assert_eq!(event.kind, NotificationType::Transcript);
        self.0.lock().unwrap().push(event.data);
    }
}

struct Archive {
    dir: TempDir,
    db: Database,
    updates: Arc<Updates>,
}

impl Archive {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Self::open(&dir).await;
        db.migrate().await.unwrap();
        Self {
            dir,
            db,
            updates: Arc::default(),
        }
    }
    async fn open(dir: &TempDir) -> Database {
        Database::connect(&format!("sqlite:///{}/archive.db", dir.path().display()))
            .await
            .unwrap()
    }
    fn pool(&self) -> &SqlitePool {
        let Database::Sqlite(pool) = &self.db else {
            unreachable!()
        };
        pool
    }
    fn runner(&self) -> Runner {
        Runner::new(self.db.clone(), self.dir.path().join("media"))
            .with_local_updates(self.updates.clone())
    }
    async fn seed(&self, account: i64, chat: i64, id: &str, kind: &str, hash: Option<&str>) {
        sqlx::query("INSERT OR IGNORE INTO accounts(id) VALUES ($1)")
            .bind(account)
            .execute(self.pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT OR IGNORE INTO chats(account_id,id,ref,type,last_synced_message_id)
          VALUES ($1,$2,$3,'private',1)",
        )
        .bind(account)
        .bind(chat)
        .bind(format!("c{account}_{chat}"))
        .execute(self.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT OR IGNORE INTO messages(account_id,id,chat_id,date,is_outgoing,is_pinned)
          VALUES ($1,1,$2,CURRENT_TIMESTAMP,0,0)",
        )
        .bind(account)
        .bind(chat)
        .execute(self.pool())
        .await
        .unwrap();
        sqlx::query("INSERT INTO media(account_id,chat_id,message_id,id,type,file_path,content_hash,
            downloaded,duration,download_attempts,download_date) VALUES ($1,$2,1,$3,$4,$5,$6,1,8,3,'2026-01-01 00:00:00')")
            .bind(account).bind(chat).bind(id).bind(kind).bind(format!("{account}/{id}.ogg")).bind(hash)
            .execute(self.pool()).await.unwrap();
    }
    fn file(&self, account: i64, id: &str) -> std::path::PathBuf {
        let dir = self.dir.path().join(format!("media/{account}"));
        fs::create_dir_all(&dir).unwrap();
        dir.join(format!("{id}.ogg"))
    }
    async fn fail(&self, id: &str, error: &str, hash: &str, at: i64) {
        sqlx::query(
            "INSERT INTO media_transcripts(account_id,media_id,status,error,idempotency_key,
            requested_at,created_at,completed_at) VALUES (1,$1,'failed',$2,$3,$4,$4,$4)",
        )
        .bind(id)
        .bind(error)
        .bind(hash)
        .bind(stamp(at))
        .execute(self.pool())
        .await
        .unwrap();
    }
}

// Archive times are stored as 9.x writes them: six fractional digits on SQLite.
fn stamp(at: i64) -> ta_db::Stamp {
    ta_db::Stamp(DateTime::from_timestamp(at, 0).unwrap().naive_utc())
}
fn identity() -> RequestIdentity {
    RequestIdentity {
        source: Provider::Akou,
        engine_name: "akou".into(),
        preset: Preset::Auto,
        diarize: false,
        options_tag: "004f8bdc16fb".into(),
    }
}
fn done() -> Outcome {
    job_outcome(
        &json!({"status":"done","text":"synthetic","language":"eng","duration_s":1.5,
         "engine":{"models":["demo"]},"segments":[{"text":"test","speaker":"A"}]}),
        Some("2"),
    )
    .unwrap()
}
async fn list(r: &Runner, settings: &DrainSettings, limit: usize, now: i64) -> Vec<String> {
    r.waiting(1, settings, limit, now - STALE_SECONDS)
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect()
}

#[tokio::test]
async fn asks_are_scoped_atomic_and_resume_strictly_after_ten_minutes() {
    let a = Archive::new().await;
    a.seed(1, 11, "clip", "video", Some("h")).await;
    a.seed(2, 22, "clip", "voice", None).await;
    a.seed(1, 11, "doc", "document", None).await;
    a.seed(1, 11, "auto", "voice", None).await;
    let r = a.runner();
    assert_eq!(r.ask(1, 22, "clip", false, 1).await.unwrap(), Ask::Missing);
    assert_eq!(
        r.ask(1, 11, "doc", false, 1).await.unwrap(),
        Ask::Unavailable
    );
    let (one, two) = tokio::join!(r.ask(1, 11, "clip", true, 1), r.ask(1, 11, "clip", true, 1));
    let answers = [one.unwrap(), two.unwrap()];
    assert!(answers.contains(&Ask::Queued(1)) && answers.contains(&Ask::Existing(1)));
    assert_eq!(r.ask(2, 22, "clip", false, 1).await.unwrap(), Ask::Full);
    let s = DrainSettings::default();
    let media = r.waiting(1, &s, 1, 0).await.unwrap().remove(0);
    assert_eq!(media.id, "clip");
    let before: String = sqlx::query_scalar("SELECT requested_at FROM media_transcripts")
        .fetch_one(a.pool())
        .await
        .unwrap();
    assert_eq!(
        r.enqueue(1, &media, &identity())
            .await
            .unwrap()
            .unwrap()
            .row_id,
        1
    );
    let after: String = sqlx::query_scalar("SELECT requested_at FROM media_transcripts")
        .fetch_one(a.pool())
        .await
        .unwrap();
    assert_eq!(before, after);
    sqlx::query("UPDATE media_transcripts SET requested_at=$1")
        .bind(stamp(NOW))
        .execute(a.pool())
        .await
        .unwrap();
    assert_eq!(list(&r, &s, 1, NOW + 600).await, ["auto"]);
    assert_eq!(list(&r, &s, 1, NOW + 601).await, ["clip"]);
    assert_eq!(
        r.ask(2, 22, "clip", false, 1).await.unwrap(),
        Ask::Queued(2)
    );
}

#[tokio::test]
async fn retries_count_changed_bytes_and_order_checks_and_due_probes() {
    let a = Archive::new().await;
    for id in [
        "normal", "check", "changed", "capped", "later", "due", "other",
    ] {
        a.seed(
            1,
            if matches!(id, "check" | "changed" | "later") {
                20
            } else {
                10
            },
            id,
            "voice",
            Some("new"),
        )
        .await;
    }
    for _ in 0..3 {
        a.fail("changed", "decode", "old", NOW - 100).await;
        a.fail("capped", "decode", "new", NOW - 100).await;
    }
    a.fail("check", "file_missing", "new", NOW - 200).await;
    for _ in 0..2 {
        a.fail("later", "invalid_job", "new", NOW - 3599).await;
        a.fail("due", "expired", "new", NOW - 3600).await;
    }
    a.fail("other", "models_missing", "new", NOW - 10).await;
    let r = a.runner();
    let settings = DrainSettings {
        priority_chat_ids: vec![20, 10, 20],
        ..Default::default()
    };
    assert_eq!(
        list(&r, &settings, 2, NOW).await,
        ["changed", "check", "normal"]
    );
    assert_eq!(
        list(&r, &settings, 3, NOW).await,
        ["changed", "check", "normal", "due"]
    );
    assert_eq!(
        list(&r, &settings, 3, NOW + 1).await,
        ["changed", "check", "normal", "later"]
    );
    for _ in 0..7 {
        a.fail("changed", "file_missing", "new", NOW - 50).await;
    }
    assert!(
        !list(&r, &settings, 10, NOW)
            .await
            .contains(&"changed".to_string())
    );
    assert!(matches!(
        r.ask(1, 20, "changed", true, 0).await.unwrap(),
        Ask::Queued(_)
    ));
    assert_eq!(list(&r, &settings, 1, NOW).await[0], "changed");
    assert!(
        list(
            &r,
            &DrainSettings {
                types: vec!["bad".into()],
                ..settings
            },
            10,
            NOW
        )
        .await
        .is_empty()
    );
}

#[tokio::test]
async fn signed_callback_fans_out_once_and_cannot_consume_a_repeat_press() {
    let a = Archive::new().await;
    let r = a.runner();
    let s = DrainSettings::default();
    r.record_server(&ServerInfo {
        name: "akou".into(),
        version: "2".into(),
        jobs: true,
        ..Default::default()
    })
    .await
    .unwrap();
    r.set_cursor("009").await.unwrap();
    for account in 1..=3 {
        a.seed(account, 10, "shared", "voice", Some("digest")).await;
        let media = r.waiting(account, &s, 1, 0).await.unwrap().remove(0);
        let claim = r
            .enqueue(account, &media, &identity())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.row_id, account);
    }
    r.attach(1, "j1", OpenStatus::Running).await.unwrap();
    r.attach(3, "j2", OpenStatus::Queued).await.unwrap();
    let key = WebhookKey::parse(&format!("whsec_{}", STANDARD.encode(b"fixture"))).unwrap();
    let body = serde_json::to_vec(&json!({"type":"transcription.completed","data":{
        "job_id":"j1","text":"hello","metadata":{"content_hash":"digest"},
        "language":"eng","engine":{"models":["demo"]},"confidence":0.5}}))
    .unwrap();
    let mut mac = Hmac::<Sha256>::new_from_slice(b"fixture").unwrap();
    mac.update(format!("event.{NOW}.").as_bytes());
    mac.update(&body);
    let signature = format!("v1,{}", STANDARD.encode(mac.finalize().into_bytes()));
    let time = NOW.to_string();
    assert!(matches!(
        r.callback(&key, "event", &time, &signature, b"{}", NOW)
            .await,
        Err(CallbackError::Webhook(WebhookError::BadSignature))
    ));
    let deliver = || r.callback(&key, "event", &time, &signature, &body, NOW);
    let (first, second) = tokio::join!(deliver(), deliver());
    let mut ids = first.unwrap();
    ids.extend(second.unwrap());
    assert_eq!(ids, [1]);
    // Row 2 shares the audio but holds no job, so it may be a later attempt:
    // the delivery leaves it open for its own submission to answer.
    assert!(r.open_jobs(2).await.unwrap().is_empty());
    r.attach(2, "j1", OpenStatus::Running).await.unwrap();
    assert!(deliver().await.unwrap().is_empty());
    assert_eq!(r.open_jobs(2).await.unwrap()[0].job_id, "j1");
    assert!(r.finish(2, Some("j1"), &done()).await.unwrap());
    assert!(r.open_jobs(2).await.unwrap().is_empty());
    assert_eq!(r.open_jobs(3).await.unwrap()[0].job_id, "j2");
    assert_eq!(r.cursor().await.unwrap().unwrap(), "009");
    assert!(!r.finish(1, Some("j1"), &done()).await.unwrap());
    assert_eq!(
        r.ask(1, 10, "shared", false, 1).await.unwrap(),
        Ask::Existing(1)
    );
    assert_eq!(
        r.ask(1, 10, "shared", true, 1).await.unwrap(),
        Ask::Queued(4)
    );
    let media = r.waiting(1, &s, 1, 0).await.unwrap().remove(0);
    assert!(r.find_copy(1, &media, &identity()).await.unwrap().is_none());
    let claim = r.enqueue(1, &media, &identity()).await.unwrap().unwrap();
    assert_eq!(claim.earlier_attempts, 1);
    assert!(deliver().await.unwrap().is_empty());
    r.attach(4, "j1", OpenStatus::Running).await.unwrap();
    assert!(r.open_jobs(1).await.unwrap().is_empty());
    assert!(r.finish(4, Some("j1"), &done()).await.unwrap());
    let rows:Vec<(i64,String,String,Option<String>)>=sqlx::query_as("SELECT id,text,engine_version,job_id FROM media_transcripts WHERE status='done' ORDER BY id")
        .fetch_all(a.pool()).await.unwrap();
    assert_eq!(
        rows,
        [
            (1, "hello".into(), "2".into(), Some("j1".into())),
            (2, "synthetic".into(), "2".into(), Some("j1".into())),
            (4, "synthetic".into(), "2".into(), None)
        ]
    );
    let events = a.updates.0.lock().unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(
        events[1],
        json!({"account_id":2,"chat_id":10,"message_id":1,"media_id":"shared","transcript_id":2,"status":"done"})
    );
}

async fn reply(server: &MockServer, verb: &str, route: &str, body: Value) {
    Mock::given(method(verb))
        .and(path(route))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .up_to_n_times(1)
        .expect(1)
        .mount(server)
        .await;
}

fn client(server: &MockServer) -> TranscriptionClient {
    TranscriptionClient::new(&server.uri(), "", ProviderOptions::default()).unwrap()
}

#[tokio::test]
async fn restart_reconciles_the_persisted_job_then_copies_without_resubmitting() {
    let mut a = Archive::new().await;
    let server = MockServer::start().await;
    let digest = hex::encode(Sha256::digest(AUDIO));
    a.seed(1, 10, "original", "voice", None).await;
    fs::write(a.file(1, "original"), AUDIO).unwrap();
    let settings = DrainSettings {
        per_run: 1,
        ..Default::default()
    };
    let info = json!({"name":"akou","version":"9","capabilities":{"jobs":true}});
    reply(&server, "GET", "/v1/server", info.clone()).await;
    reply(
        &server,
        "GET",
        "/v1/events",
        json!({"events":[],"cursor":"12"}),
    )
    .await;
    reply(
        &server,
        "POST",
        "/v1/jobs",
        json!({"id":"queued-job","status":"queued"}),
    )
    .await;
    let first = a
        .runner()
        .drain(1, &mut client(&server), &settings)
        .await
        .unwrap();
    assert_eq!(first.submitted, 1);
    let row = sqlx::query("SELECT * FROM media_transcripts")
        .fetch_one(a.pool())
        .await
        .unwrap();
    assert_eq!(row.get::<Option<String>, _>("content_hash"), None);
    assert_eq!(row.get::<String, _>("idempotency_key"), digest);
    assert_eq!(row.get::<String, _>("options_tag"), identity().options_tag);
    assert!(a.updates.0.lock().unwrap().is_empty());
    a.db.close().await;
    a.db = Archive::open(&a.dir).await;
    let r = a.runner();
    assert_eq!(r.cursor().await.unwrap().as_deref(), Some("12"));
    assert_eq!(r.open_jobs(1).await.unwrap()[0].job_id, "queued-job");
    reply(&server, "GET", "/v1/server", info.clone()).await;
    Mock::given(method("GET")).and(path("/v1/events")).and(query_param("after","12"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"cursor":13,"events":[
        {"type":"transcription.completed","data":{"job_id":"queued-job","metadata":{"content_hash":digest},
         "text":"completed","segments":[{"text":"speech","speaker":"B"}],"engine":{"models":["test"]}}}
    ]}))).expect(1).mount(&server).await;
    reply(&server, "GET", "/v1/events", json!({"events":[]})).await;
    let second = r.drain(1, &mut client(&server), &settings).await.unwrap();
    assert_eq!(second.reconciled, 1);
    assert_eq!(r.cursor().await.unwrap().as_deref(), Some("13"));
    assert!(r.open_jobs(1).await.unwrap().is_empty());
    a.seed(2, 20, "twin", "voice", Some(&digest)).await;
    fs::write(a.file(2, "twin"), AUDIO).unwrap();
    reply(&server, "GET", "/v1/server", info).await;
    assert_eq!(
        r.download(2, "twin", &mut client(&server), &settings)
            .await
            .unwrap(),
        Disposition::Copied
    );
    let copy = sqlx::query("SELECT * FROM media_transcripts WHERE account_id=2")
        .fetch_one(a.pool())
        .await
        .unwrap();
    assert_eq!(copy.get::<i64, _>("copied_from_id"), 1);
    assert_eq!(copy.get::<Option<String>, _>("job_id"), None);
    assert_eq!(copy.get::<String, _>("text"), "completed");
    assert_eq!(copy.get::<String, _>("models"), r#"["test"]"#);
    assert_eq!(a.updates.0.lock().unwrap().len(), 2);
    assert_eq!(server.received_requests().await.unwrap().len(), 7);

    // Neither previous file is available for repair, but the exact digest
    // and provider identity still select the completed transcript.
    fs::remove_file(a.file(1, "original")).unwrap();
    fs::remove_file(a.file(2, "twin")).unwrap();
    a.seed(2, 20, "lost", "voice", Some(&digest)).await;
    reply(
        &server,
        "GET",
        "/v1/server",
        json!({"name":"akou","version":"9","capabilities":{"jobs":true}}),
    )
    .await;
    assert_eq!(
        r.download(2, "lost", &mut client(&server), &settings)
            .await
            .unwrap(),
        Disposition::Copied
    );
    assert!(!a.file(2, "lost").exists());
    let lost: (String, i64) = sqlx::query_as(
        "SELECT text, copied_from_id FROM media_transcripts WHERE account_id=2 AND media_id='lost'",
    )
    .fetch_one(a.pool())
    .await
    .unwrap();
    assert_eq!(lost.0, "completed");
    assert!(lost.1 > 0);
    assert_eq!(server.received_requests().await.unwrap().len(), 8);
}

#[tokio::test]
async fn synchronous_file_refusal_preserves_engine_identity() {
    let a = Archive::new().await;
    let server = MockServer::start().await;
    a.seed(1, 7, "refused", "voice", None).await;
    fs::write(a.file(1, "refused"), AUDIO).unwrap();
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(ResponseTemplate::new(422))
        .expect(1)
        .mount(&server)
        .await;
    let mut c = TranscriptionClient::new(
        &server.uri(),
        "",
        ProviderOptions {
            provider: Provider::OpenAi,
            ..Default::default()
        },
    )
    .unwrap();
    a.runner()
        .drain(1, &mut c, &DrainSettings::default())
        .await
        .unwrap();
    let row: (String, String, Option<String>) = sqlx::query_as("SELECT status, engine_name, engine_version FROM media_transcripts WHERE media_id='refused'")
        .fetch_one(a.pool()).await.unwrap();
    assert_eq!(row, ("failed".into(), "openai".into(), None));
}

#[tokio::test]
async fn repair_restores_verified_twins_and_only_refetches_when_permitted() {
    let a = Archive::new().await;
    let r = a.runner();
    let digest = hex::encode(Sha256::digest(AUDIO));
    a.seed(1, 1, "missing", "voice", Some(&digest)).await;
    a.seed(2, 2, "missing", "voice", Some(&digest)).await;
    let media = r
        .waiting(1, &DrainSettings::default(), 1, 0)
        .await
        .unwrap()
        .remove(0);
    assert!(!r.repair(1, &media, true).await.unwrap());
    let source = a.file(2, "missing");
    let target = a.file(1, "missing");
    fs::write(&source, AUDIO).unwrap();
    assert!(!r.repair(1, &media, false).await.unwrap());
    assert_eq!(fs::read(&target).unwrap(), AUDIO);
    fs::remove_file(target).unwrap();
    fs::write(source, b"different bytes").unwrap();
    assert!(!r.repair(1, &media, false).await.unwrap());
    assert_eq!(
        r.ask(1, 1, "missing", false, 0).await.unwrap(),
        Ask::Queued(1)
    );
    assert!(r.repair(1, &media, true).await.unwrap());
    let rows:Vec<(i64,i64,bool,String)>=sqlx::query_as("SELECT downloaded,download_attempts,download_date IS NULL,file_path FROM media ORDER BY account_id")
        .fetch_all(a.pool()).await.unwrap();
    assert_eq!(
        rows,
        [
            (0, 0, true, "1/missing.ogg".into()),
            (1, 3, false, "2/missing.ogg".into())
        ]
    );
    let status: String = sqlx::query_scalar("SELECT status FROM media_transcripts")
        .fetch_one(a.pool())
        .await
        .unwrap();
    assert_eq!(status, "queued");
}

#[tokio::test]
async fn old_request_age_does_not_expire_a_recent_assignment() {
    let a = Archive::new().await;
    let r = a.runner();
    let server = MockServer::start().await;
    let s = DrainSettings::default();
    a.seed(1, 1, "old", "voice", Some("hash")).await;
    let media = r.waiting(1, &s, 1, 0).await.unwrap().remove(0);
    let row = r
        .enqueue(1, &media, &identity())
        .await
        .unwrap()
        .unwrap()
        .row_id;
    sqlx::query("UPDATE media_transcripts SET requested_at='2001-01-01 00:00:00'")
        .execute(a.pool())
        .await
        .unwrap();
    r.attach(row, "late", OpenStatus::Queued).await.unwrap();
    let initial = r.open_jobs(1).await.unwrap().remove(0);
    assert!(initial.stored_at.abs_diff(Utc::now().timestamp()) < 10);
    let info = ServerInfo {
        name: "akou".into(),
        jobs: true,
        retain_days: 1,
        ..Default::default()
    };
    let c = client(&server);
    assert_eq!(
        poll_stragglers(&r, &c, &info, 1, initial.stored_at + 600)
            .await
            .unwrap(),
        0
    );
    reply(
        &server,
        "GET",
        "/v1/jobs/late",
        json!({"id":"late","status":"running"}),
    )
    .await;
    assert_eq!(
        poll_stragglers(&r, &c, &info, 1, initial.stored_at + 601)
            .await
            .unwrap(),
        0
    );
    r.attach(row, "late", OpenStatus::Queued).await.unwrap();
    let job = r.open_jobs(1).await.unwrap().remove(0);
    assert_eq!(job.status, OpenStatus::Running);
    assert_eq!(job.stored_at, initial.stored_at);
    assert_eq!(
        poll_stragglers(&r, &c, &info, 1, initial.stored_at + 86401)
            .await
            .unwrap(),
        1
    );
    let reason: String = sqlx::query_scalar("SELECT error FROM media_transcripts")
        .fetch_one(a.pool())
        .await
        .unwrap();
    assert_eq!(reason, "expired");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert_eq!(
        r.enqueue(1, &media, &identity())
            .await
            .unwrap()
            .unwrap()
            .earlier_attempts,
        1
    );
}

/// Reads the pushed transcript row over its own connection when the push
/// arrives, records (pushed status, stored status, completed), answers 503.
struct TerminalAtPush {
    db: std::path::PathBuf,
    seen: Arc<Mutex<Vec<(String, String, bool)>>>,
}

impl wiremock::Respond for TerminalAtPush {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let push: Value = serde_json::from_slice(&request.body).unwrap();
        let id = push["data"]["transcript_id"].as_i64().unwrap();
        let url = format!("sqlite://{}?mode=ro", self.db.display());
        // The mock server answers synchronously; read on a thread of our own.
        let (stored, completed): (String, bool) = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    use sqlx::Connection;
                    let mut conn = sqlx::SqliteConnection::connect(&url).await.unwrap();
                    sqlx::query_as(
                        "SELECT status, completed_at IS NOT NULL FROM media_transcripts WHERE id=$1",
                    )
                    .bind(id)
                    .fetch_one(&mut conn)
                    .await
                    .unwrap()
                })
        })
        .join()
        .unwrap();
        let pushed = push["data"]["status"].as_str().unwrap().to_owned();
        self.seen.lock().unwrap().push((pushed, stored, completed));
        ResponseTemplate::new(503)
    }
}

#[tokio::test]
async fn sync_and_skip_notify_only_after_terminal_writes_even_when_push_fails() {
    use ta_notify::realtime::{RealtimeConfig, RealtimeNotifier};
    let a = Archive::new().await;
    let server = MockServer::start().await;
    let notifier = RealtimeNotifier::new(RealtimeConfig {
        viewer_host: server.address().ip().to_string(),
        viewer_port: server.address().port(),
        push_secret: Some("fixture".into()),
        ..Default::default()
    })
    .unwrap();
    let r = a.runner().with_notifier(Arc::new(notifier));
    let mut c = TranscriptionClient::new(
        &server.uri(),
        "",
        ProviderOptions {
            provider: Provider::OpenAi,
            ..Default::default()
        },
    )
    .unwrap();
    a.seed(1, 7, "long", "voice", None).await;
    a.seed(1, 7, "short", "voice", None).await;
    sqlx::query("UPDATE media SET duration=100 WHERE id='long'")
        .execute(a.pool())
        .await
        .unwrap();
    fs::write(a.file(1, "long"), AUDIO).unwrap();
    fs::write(a.file(1, "short"), AUDIO).unwrap();
    let settings = DrainSettings {
        max_seconds: Some(10),
        ..Default::default()
    };
    reply(
        &server,
        "POST",
        "/v1/audio/transcriptions",
        json!({"text":"synthetic speech","language":"eng"}),
    )
    .await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .and(path("/internal/push"))
        .respond_with(TerminalAtPush {
            db: a.dir.path().join("archive.db"),
            seen: seen.clone(),
        })
        .expect(2)
        .mount(&server)
        .await;
    let stats = r.drain(1, &mut c, &settings).await.unwrap();
    assert_eq!((stats.done, stats.skipped), (1, 1));
    // Each push found its row already terminal through another connection.
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    for (pushed, stored, completed) in seen {
        assert_eq!(pushed, stored);
        assert!(!matches!(stored.as_str(), "queued" | "running"), "{stored}");
        assert!(completed);
    }
    assert!(r.tick(1, &mut c, &settings).await.unwrap().is_none());
    let reason: String =
        sqlx::query_scalar("SELECT error FROM media_transcripts WHERE media_id='long'")
            .fetch_one(a.pool())
            .await
            .unwrap();
    assert_eq!(reason, "longer than the 10 second limit");
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM media_transcripts_fts WHERE media_transcripts_fts MATCH 'synthetic'",
    )
    .fetch_one(a.pool())
    .await
    .unwrap();
    assert_eq!(count, 1);
    for req in server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/internal/push")
    {
        let data: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(data["type"], "transcript");
        assert_eq!(data["data"]["chat_id"], 7);
        assert!(data["data"].get("text").is_none());
    }
}

#[tokio::test]
async fn a_partial_feed_page_replays_without_a_second_notification() {
    let a = Archive::new().await;
    let r = a.runner();
    let s = DrainSettings::default();
    for id in ["one", "two"] {
        a.seed(1, 3, id, "voice", Some(id)).await;
    }
    for m in r.waiting(1, &s, 2, 0).await.unwrap() {
        let claim = r.enqueue(1, &m, &identity()).await.unwrap().unwrap();
        r.attach(claim.row_id, &m.id, OpenStatus::Queued)
            .await
            .unwrap();
    }
    let server = MockServer::start().await;
    let c = client(&server);
    let info = ServerInfo {
        name: "akou".into(),
        jobs: true,
        ..Default::default()
    };
    r.set_cursor("10").await.unwrap();
    let page = json!({"cursor":11,"events":[
        {"type":"transcription.completed","data":{"job_id":"one","metadata":{"content_hash":"one"},"text":"first"}},
        {"type":"transcription.completed","data":{"job_id":"two","metadata":{"content_hash":"two"}}}
    ]});
    reply(&server, "GET", "/v1/events", page.clone()).await;
    Mock::given(method("GET"))
        .and(path("/v1/jobs/two/result"))
        .respond_with(ResponseTemplate::new(403))
        .up_to_n_times(1)
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(
        reconcile_events(&r, &c, &info).await,
        Err(ReconcileError::Request(_))
    ));
    assert_eq!(r.cursor().await.unwrap().as_deref(), Some("10"));
    assert_eq!(r.open_jobs(1).await.unwrap().len(), 1);
    assert_eq!(a.updates.0.lock().unwrap().len(), 1);
    reply(&server, "GET", "/v1/events", page).await;
    reply(
        &server,
        "GET",
        "/v1/jobs/two/result",
        json!({"text":"second"}),
    )
    .await;
    reply(&server, "GET", "/v1/events", json!({"events":[]})).await;
    assert_eq!(reconcile_events(&r, &c, &info).await.unwrap(), 1);
    assert_eq!(r.cursor().await.unwrap().as_deref(), Some("11"));
    assert!(r.open_jobs(1).await.unwrap().is_empty());
    assert_eq!(a.updates.0.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn changed_media_is_not_claimed_or_skipped_and_copies_do_not_release_probes() {
    let a = Archive::new().await;
    let r = a.runner();
    let s = DrainSettings::default();
    a.seed(1, 1, "item", "voice", Some("old")).await;
    let media = r.waiting(1, &s, 1, 0).await.unwrap().remove(0);
    sqlx::query("UPDATE media SET content_hash='new'")
        .execute(a.pool())
        .await
        .unwrap();
    r.skip(1, &media, "no_audio_track").await.unwrap();
    assert!(r.enqueue(1, &media, &identity()).await.unwrap().is_none());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM media_transcripts")
            .fetch_one(a.pool())
            .await
            .unwrap(),
        0
    );
    let now = Utc::now().timestamp();
    for _ in 0..2 {
        a.fail("item", "engine_unavailable", "new", now - 100).await;
    }
    a.seed(2, 2, "donor", "voice", Some("same")).await;
    let donor = r.waiting(2, &s, 1, 0).await.unwrap().remove(0);
    let row = r
        .enqueue(2, &donor, &identity())
        .await
        .unwrap()
        .unwrap()
        .row_id;
    r.finish(row, None, &done()).await.unwrap();
    a.seed(1, 1, "copy", "voice", Some("same")).await;
    let copy = r.waiting(1, &s, 1, now - 600).await.unwrap().remove(0);
    let candidate = r.find_copy(1, &copy, &identity()).await.unwrap().unwrap();
    let target = r
        .enqueue(1, &copy, &identity())
        .await
        .unwrap()
        .unwrap()
        .row_id;
    r.copy(target, candidate.row_id, &done()).await.unwrap();
    assert!(list(&r, &s, 10, now).await.is_empty());
    a.seed(1, 1, "live", "voice", Some("new")).await;
    let live = r.waiting(1, &s, 1, now - 600).await.unwrap().remove(0);
    let row = r
        .enqueue(1, &live, &identity())
        .await
        .unwrap()
        .unwrap()
        .row_id;
    r.finish(row, None, &done()).await.unwrap();
    assert_eq!(list(&r, &s, 10, now).await, ["item"]);
}

#[tokio::test]
async fn refused_listener_discovery_preserves_the_press_and_releases_its_quota() {
    let a = Archive::new().await;
    let r = a.runner();
    let server = MockServer::start().await;
    let settings = DrainSettings::default();
    a.seed(11, 1, "press", "voice", Some("digest")).await;
    a.seed(12, 2, "press", "voice", Some("digest")).await;
    fs::write(a.file(11, "press"), AUDIO).unwrap();
    let Ask::Queued(id) = r.ask(11, 1, "press", true, 1).await.unwrap() else {
        panic!("expected a new ask");
    };
    assert_eq!(r.ask(12, 2, "press", true, 1).await.unwrap(), Ask::Full);
    let mut c = TranscriptionClient::new(
        &server.uri(),
        "",
        ProviderOptions {
            provider: Provider::Akou,
            ..Default::default()
        },
    )
    .unwrap();
    reply(&server, "GET", "/v1/server", json!({})).await;
    assert_eq!(
        r.download(11, "press", &mut c, &settings).await.unwrap(),
        Disposition::Refused
    );
    let row = sqlx::query("SELECT * FROM media_transcripts WHERE id=$1")
        .bind(id)
        .fetch_one(a.pool())
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("status"), "queued");
    assert_eq!(row.get::<String, _>("preset"), "auto");
    assert_eq!(row.get::<String, _>("idempotency_key"), "digest");
    for field in ["source", "options_tag", "job_id", "error"] {
        assert_eq!(row.get::<Option<String>, _>(field), None);
    }
    assert!(a.updates.0.lock().unwrap().is_empty());
    assert!(matches!(
        r.ask(12, 2, "press", true, 1).await.unwrap(),
        Ask::Queued(_)
    ));
    let at = row
        .get::<chrono::NaiveDateTime, _>("requested_at")
        .and_utc()
        .timestamp();
    assert!(r.waiting(11, &settings, 1, at).await.unwrap().is_empty());
    let media = r.waiting(11, &settings, 1, at + 1).await.unwrap().remove(0);
    let claim = r.enqueue(11, &media, &identity()).await.unwrap().unwrap();
    assert_eq!((claim.row_id, claim.earlier_attempts), (id, 0));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn polling_without_a_submission_key_only_shares_by_job_metadata() {
    let a = Archive::new().await;
    let r = a.runner();
    let server = MockServer::start().await;
    let c = client(&server);
    let settings = DrainSettings::default();
    let info = ServerInfo {
        name: "akou".into(),
        jobs: true,
        ..Default::default()
    };
    for (account, hash) in [
        (21, "archive"),
        (22, "archive"),
        (23, "submitted"),
        (24, "archive"),
    ] {
        a.seed(account, 1, "same", "voice", Some(hash)).await;
        let m = r.waiting(account, &settings, 1, 0).await.unwrap().remove(0);
        let claim = r.enqueue(account, &m, &identity()).await.unwrap().unwrap();
        if matches!(account, 21 | 24) {
            r.attach(
                claim.row_id,
                &format!("legacy-{account}"),
                OpenStatus::Running,
            )
            .await
            .unwrap();
        }
    }
    sqlx::query("UPDATE media_transcripts SET idempotency_key=NULL, job_stored_at=$1 WHERE job_id IS NOT NULL")
        .bind(stamp(NOW - STALE_SECONDS - 1)).execute(a.pool()).await.unwrap();
    reply(
        &server,
        "GET",
        "/v1/jobs/legacy-21",
        json!({"status":"done", "result":{"text":"direct"}}),
    )
    .await;
    assert_eq!(poll_stragglers(&r, &c, &info, 21, NOW).await.unwrap(), 1);
    reply(&server, "GET", "/v1/jobs/legacy-24",
        json!({"status":"done", "metadata":{"content_hash":"submitted"}, "result":{"text":"shared"}})).await;
    assert_eq!(poll_stragglers(&r, &c, &info, 24, NOW).await.unwrap(), 2);
    let rows: Vec<(i64, String, Option<String>)> =
        sqlx::query_as("SELECT account_id,status,text FROM media_transcripts ORDER BY account_id")
            .fetch_all(a.pool())
            .await
            .unwrap();
    assert_eq!(
        rows,
        [
            (21, "done".into(), Some("direct".into())),
            (22, "queued".into(), None),
            (23, "done".into(), Some("shared".into())),
            (24, "done".into(), Some("shared".into())),
        ]
    );
    assert_eq!(a.updates.0.lock().unwrap().len(), 3);
}

// F039: an edit can replace a message's media while its transcript waits.
// The completion still reaches the chat through the historical copy.
#[tokio::test]
async fn completion_of_replaced_media_still_names_its_chat() {
    let a = Archive::new().await;
    a.seed(1, 10, "current", "voice", Some("digest")).await;
    sqlx::raw_sql(
        "INSERT INTO media_versions(account_id,chat_id,message_id,media_id,downloaded,date,captured_at)
         VALUES (1,10,1,'replaced',1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
         INSERT INTO media_transcripts(account_id,media_id,status,idempotency_key,job_id,requested_at,created_at)
         VALUES (1,'replaced','running','digest','jv',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);",
    )
    .execute(a.pool())
    .await
    .unwrap();
    let r = a.runner();
    assert_eq!(r.fill_job("jv", &done()).await.unwrap(), [1]);
    let events = a.updates.0.lock().unwrap();
    assert_eq!(
        events.as_slice(),
        [
            json!({"account_id":1,"chat_id":10,"message_id":1,"media_id":"replaced","transcript_id":1,"status":"done"})
        ]
    );
}

/// Another program locks the archive while the provider works on the audio, for
/// longer than one lock wait (100 ms) after the answer. Ten minutes later the
/// worker runs again. Return how often the audio was sent, and what is stored.
async fn audio_sent_with_a_lock_at_the_answer(
    provider: Provider,
    route: &str,
    answer: Value,
) -> (usize, Vec<(String, Option<String>)>) {
    let a = Archive::new().await;
    a.seed(1, 7, "said", "voice", None).await;
    fs::write(a.file(1, "said"), AUDIO).unwrap();
    let server = MockServer::start().await;
    let info = json!({"name":"akou","version":"9","capabilities":{"jobs":true}});
    let finished = json!({"id":"job-1","status":"done","result":{"text":"said once"}});
    for (verb, at, body, delay) in [
        ("GET", "/v1/server", info, 0),
        ("GET", "/v1/events", json!({"events":[]}), 0),
        ("GET", "/v1/jobs/job-1", finished, 0),
        ("POST", route, answer, 500),
    ] {
        let reply = ResponseTemplate::new(200).set_body_json(body);
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(reply.set_delay(Duration::from_millis(delay)))
            .mount(&server)
            .await;
    }
    let sent = async || {
        let all = server.received_requests().await.unwrap();
        all.iter().filter(|r| r.url.path() == route).count()
    };
    let options = a.pool().connect_options().as_ref().clone();
    let options = options.busy_timeout(Duration::from_millis(100));
    let pool = SqlitePool::connect_with(options).await.unwrap();
    let worker = Runner::new(Database::Sqlite(pool), a.dir.path().join("media"));
    let options = ProviderOptions {
        provider,
        ..Default::default()
    };
    let mut client = TranscriptionClient::new(&server.uri(), "", options).unwrap();
    let settings = DrainSettings::default();
    let (first, ()) = tokio::join!(worker.drain(1, &mut client, &settings), async {
        let arrived = async {
            while sent().await == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), arrived)
            .await
            .unwrap();
        let held = a.pool().begin_with("BEGIN IMMEDIATE").await.unwrap();
        tokio::time::sleep(Duration::from_millis(1200)).await;
        held.rollback().await.unwrap();
    });
    println!("first run: {first:?}");
    sqlx::query("UPDATE media_transcripts SET requested_at=$1, job_stored_at=$1")
        .bind(stamp(Utc::now().timestamp() - STALE_SECONDS - 60))
        .execute(a.pool())
        .await
        .unwrap();
    worker.drain(1, &mut client, &settings).await.unwrap();
    let rows = sqlx::query_as("SELECT status, text FROM media_transcripts")
        .fetch_all(a.pool())
        .await
        .unwrap();
    (sent().await, rows)
}

#[tokio::test]
async fn a_long_lock_loses_no_answer_and_sends_no_audio_twice() {
    let answer = json!({"text":"said once"});
    let result =
        audio_sent_with_a_lock_at_the_answer(Provider::OpenAi, "/v1/audio/transcriptions", answer)
            .await;
    assert_eq!(result, (1, vec![("done".into(), Some("said once".into()))]));
}

#[tokio::test]
async fn a_long_lock_loses_no_job_and_submits_none_twice() {
    let answer = json!({"id":"job-1","status":"queued"});
    let result = audio_sent_with_a_lock_at_the_answer(Provider::Akou, "/v1/jobs", answer).await;
    assert_eq!(result, (1, vec![("done".into(), Some("said once".into()))]));
}
