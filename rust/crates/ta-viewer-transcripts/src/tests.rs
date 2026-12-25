use super::*;
use axum::{
    Extension,
    body::{Body, to_bytes},
    http::HeaderMap,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::Utc;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use ta_scope::ChatScope;
use tokio::sync::broadcast;
use tower::ServiceExt;

const STORAGE: &str = "/api/media/shared/transcripts";
const CHAT: &str = "/api/chats/one/media/7_video_note/transcripts";
const AUDIO: &str = "/api/chats/one/media/8_document/transcripts";
const HISTORY: &str = "/api/chats/one/media/7_v1/transcripts";
const STATUS: &str = "/api/transcription/status";
const CALLBACK: &str = "/api/transcriptions/callback";

async fn sql(db: &Database, statement: &'static str) {
    let Database::Sqlite(pool) = db else {
        unreachable!()
    };
    sqlx::raw_sql(statement).execute(pool).await.unwrap();
}

async fn archive() -> Database {
    archive_at("sqlite::memory:").await
}

async fn archive_at(url: &str) -> Database {
    let db = Database::connect(url).await.unwrap();
    db.migrate().await.unwrap();
    sql(&db, r#"
        INSERT INTO app_settings (key,value) VALUES
            ('transcription.server','{"name":"akou","version":"1.2"}');
        INSERT INTO chats (account_id,id,ref,type,last_synced_message_id) VALUES
            (1,10,'one','private',0),(2,10,'two','private',0),(1,20,'other','group',0);
        INSERT INTO messages (account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES
            (1,10,7,CURRENT_TIMESTAMP,0,0),(2,10,7,CURRENT_TIMESTAMP,0,0),
            (1,10,8,CURRENT_TIMESTAMP,0,0),(1,20,9,CURRENT_TIMESTAMP,0,0);
        INSERT INTO media (account_id,chat_id,message_id,id,type,downloaded,mime_type,content_hash) VALUES
            (1,10,7,'shared','video_note',1,NULL,'digest'),
            (2,10,7,'shared','video_note',1,NULL,'digest'),
            (1,10,7,'duplicate','video_note',0,NULL,NULL),
            (1,10,7,'photo','photo',1,NULL,NULL),
            (1,10,8,'imported','document',1,'Audio/ogg','sound'),
            (1,20,9,'elsewhere','voice',1,NULL,NULL);
        INSERT INTO media_versions (account_id,chat_id,message_id,media_id,downloaded,date,captured_at) VALUES
            (1,10,7,'old-z',1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
            (1,10,7,'old-a',1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
    "#).await;
    db
}

fn user() -> Principal {
    Principal {
        username: "reader".into(),
        role: "viewer".into(),
        no_download: false,
        scope: ChatScope::from_columns([], None, None, false),
    }
}

fn settings() -> Settings {
    Settings::read(|_| String::new()).unwrap()
}

// With the raw flag on, a limit that is not an integer stops startup,
// even when a bad URL turns transcription off. With the flag off it is
// never read.
#[test]
fn invalid_ask_limits_fail_only_when_the_flag_is_on() {
    let read = |pairs: &[(&str, &str)]| {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Settings::read(move |key| {
            pairs
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        })
    };
    assert_eq!(
        read(&[("TRANSCRIPTION_ASK_RATE_LIMIT", "3o")])
            .err()
            .unwrap(),
        "TRANSCRIPTION_ASK_RATE_LIMIT must be an integer"
    );
    assert_eq!(
        read(&[
            ("TRANSCRIPTION_ENABLED", "true"),
            ("TRANSCRIPTION_URL", "ftp://bad"),
            ("TRANSCRIPTION_ASK_MAX_OPEN", "many"),
        ])
        .err()
        .unwrap(),
        "TRANSCRIPTION_ASK_MAX_OPEN must be an integer"
    );
    let off = read(&[
        ("TRANSCRIPTION_ENABLED", "false"),
        ("TRANSCRIPTION_ASK_RATE_LIMIT", "3o"),
    ])
    .unwrap();
    assert_eq!(off.rate_limit, 30);
    let ok = read(&[
        ("TRANSCRIPTION_ASK_RATE_LIMIT", "  "),
        ("TRANSCRIPTION_ASK_MAX_OPEN", "-5"),
    ])
    .unwrap();
    assert_eq!((ok.rate_limit, ok.max_open), (30, 0));
    let grouped = read(&[("TRANSCRIPTION_ASK_RATE_LIMIT", " 1_000 ")]).unwrap();
    assert_eq!(grouped.rate_limit, 1000);
    assert!(read(&[("TRANSCRIPTION_ASK_RATE_LIMIT", "1__0")]).is_err());
}

fn request(method: &str, uri: &str, user: Principal) -> Request {
    Request::builder()
        .uri(uri)
        .method(method)
        .extension(user)
        .body(Body::empty())
        .unwrap()
}

async fn send(app: &Router, request: Request, expected: u16) -> (HeaderMap, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 1 << 20).await.unwrap();
    assert_eq!(parts.status, expected, "{bytes:?}");
    if expected == 204 {
        assert!(bytes.is_empty());
    }
    (
        parts.headers,
        if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        },
    )
}

async fn call(app: &Router, method: &str, path: &str, user: Principal, expected: u16) -> Value {
    send(app, request(method, path, user), expected).await.1
}

#[tokio::test]
async fn status_checks_identity_hides_url_and_tolerates_unavailable_metadata() {
    let db = archive().await;
    let settings = Settings::read(|key| match key {
        "TRANSCRIPTION_URL" => "https://example.invalid/provider".into(),
        _ => String::new(),
    })
    .unwrap();
    let app = protected(db.clone(), settings);
    send(
        &app,
        Request::builder().uri(STATUS).body(Body::empty()).unwrap(),
        401,
    )
    .await;
    let mut reader = user();
    reader.no_download = true;
    assert_eq!(
        call(&app, "GET", STATUS, reader, 200).await,
        json!({"enabled":true,"configured":true,"server_name":"akou","server_version":"1.2"})
    );
    db.close().await;
    assert_eq!(
        call(&app, "GET", STATUS, user(), 200).await,
        json!({"enabled":true,"configured":true,"server_name":null,"server_version":null})
    );
    assert_eq!(
        call(&app, "GET", STORAGE, user(), 503).await["detail"],
        "Database temporarily unavailable"
    );
}

#[tokio::test]
async fn storage_combines_only_visible_accounts_and_queues_first_allowed_copy() {
    let db = archive().await;
    sql(
        &db,
        r#"INSERT INTO media_transcripts
        (account_id,media_id,status,requested_at,created_at,models,words,segments,diarize) VALUES
        (1,'shared','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,NULL,NULL,NULL,NULL),
        (2,'shared','failed','2025-01-01 12:34:56.123000',CURRENT_TIMESTAMP,'bad','{}','[]',1),
        (1,'shared','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,NULL,NULL,NULL,NULL)"#,
    )
    .await;
    let app = protected(db, settings());
    let all = call(&app, "GET", STORAGE, user(), 200).await;
    assert_eq!(
        all.as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_i64().unwrap())
            .collect::<Vec<_>>(),
        [3, 2, 1]
    );
    let mut reader = user();
    reader.scope = ChatScope::from_columns([10], Some("[2]"), Some(r#"["two"]"#), false);
    let allowed = call(&app, "GET", STORAGE, reader.clone(), 200).await;
    assert_eq!(allowed.as_array().unwrap().len(), 1);
    let row = &allowed[0];
    assert_eq!(row["requested_at"], "2025-01-01T12:34:56.123000");
    assert_eq!(row["diarize"], true);
    assert_eq!(row["words"], json!([]));
    assert_eq!(row["models"], json!([]));
    assert_eq!(row.as_object().unwrap().len(), 27);
    assert!(row.get("turns").is_none());
    assert_eq!(
        call(&app, "POST", STORAGE, reader, 200).await["account_id"],
        2
    );
    assert_eq!(
        call(&app, "POST", STORAGE, user(), 200).await["account_id"],
        1
    );
}

#[tokio::test]
async fn acl_and_download_denials_cover_both_route_pairs() {
    let app = protected(archive().await, settings());
    for method in ["GET", "POST"] {
        for scope in [
            ChatScope::from_columns([20], None, None, false),
            ChatScope::from_columns([], Some("[]"), None, false),
            ChatScope::from_columns([], None, Some(r#"["other"]"#), false),
        ] {
            let mut denied = user();
            denied.scope = scope;
            assert_eq!(
                call(&app, method, CHAT, denied.clone(), 404).await["detail"],
                "Chat not found"
            );
            assert_eq!(
                call(&app, method, STORAGE, denied, 404).await["detail"],
                "Media not found"
            );
        }
        for path in [STORAGE, CHAT] {
            let mut denied = user();
            denied.no_download = true;
            assert_eq!(
                call(&app, method, path, denied, 403).await["detail"],
                "Downloads disabled for this account"
            );
        }
        for key in ["bad", "9_voice", "7_v0", "7_v1000000000", "7_v3"] {
            let path = format!("/api/chats/one/media/{key}/transcripts");
            assert_eq!(
                call(&app, method, &path, user(), 404).await["detail"],
                "File not found"
            );
        }
    }
}

#[tokio::test]
async fn bubble_uses_same_account_done_twins_until_any_own_row_and_reads_history_in_order() {
    let db = archive().await;
    sql(&db, r#"INSERT INTO media_transcripts
        (account_id,media_id,status,idempotency_key,requested_at,created_at,segments) VALUES
        (1,'old-z','done','digest',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,
            '[{"text":" intro "},{"speaker":"B","text":"hi"},{"speaker":"unknown","text":"x"},
              {"speaker":"B","text":"there"},{"speaker":"A","text":"reply"},{"speaker":"B","text":"end"}]'),
        (1,'old-a','failed','digest',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,NULL),
        (2,'gone','done','digest',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,NULL)"#).await;
    let app = protected(db.clone(), settings());
    let rows = call(&app, "GET", CHAT, user(), 200).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0].as_object().unwrap().len(), 15);
    assert_eq!(
        rows[0]["turns"],
        json!([{"speaker":1,"text":"intro hi x there"},
        {"speaker":2,"text":"reply"},{"speaker":1,"text":"end"}])
    );
    for name in [
        "account_id",
        "media_id",
        "content_hash",
        "idempotency_key",
        "segments",
        "words",
        "job_id",
    ] {
        assert!(rows[0].get(name).is_none());
    }
    assert_eq!(call(&app, "GET", HISTORY, user(), 200).await, rows);
    call(&app, "POST", HISTORY, user(), 404).await;
    assert_eq!(call(&app, "GET", STORAGE, user(), 200).await, json!([]));
    let queued = call(&app, "POST", CHAT, user(), 200).await;
    assert_eq!(queued["status"], "queued");
    assert_eq!(call(&app, "GET", CHAT, user(), 200).await, json!([queued]));
}

#[tokio::test]
async fn twins_require_a_same_chat_owner_or_an_exact_deleted_message_prefix() {
    let db = archive().await;
    sql(
        &db,
        r#"INSERT INTO media_transcripts
        (account_id,media_id,status,idempotency_key,text,requested_at,created_at) VALUES
        (1,'elsewhere','done','digest','other chat',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
        (1,'vanished','done','digest','unknown owner',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
        (1,'20_7_audio','done','digest','other chat orphan',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
        (1,'10_70_audio','done','digest','other message',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
        (1,'1007_audio','done','digest','wrong delimiter',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP)"#,
    )
    .await;
    let app = protected(db.clone(), settings());
    let mut reader = user();
    reader.scope = ChatScope::from_columns([], None, Some(r#"["one"]"#), false);
    assert_eq!(
        call(&app, "GET", CHAT, reader.clone(), 200).await,
        json!([])
    );
    sql(
        &db,
        r#"INSERT INTO media_transcripts
        (account_id,media_id,status,idempotency_key,text,requested_at,created_at) VALUES
        (1,'old-z','done','digest','same chat',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP)"#,
    )
    .await;
    let rows = call(&app, "GET", CHAT, reader, 200).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["text"], "same chat");
}

#[tokio::test]
async fn live_twin_owner_overrides_a_matching_deleted_message_prefix() {
    let db = archive().await;
    sql(
        &db,
        "INSERT INTO media
         (account_id,chat_id,message_id,id,type,downloaded,mime_type,content_hash)
         VALUES (1,20,9,'10_7_audio_v9','voice',1,NULL,'digest');
         INSERT INTO media_transcripts
         (account_id,media_id,status,idempotency_key,requested_at,created_at)
         VALUES (1,'10_7_audio_v9','done','digest',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);",
    )
    .await;
    let media = db::chat_media(&db, 1, 10, "7_video_note", false)
        .await
        .unwrap();
    assert!(db::records(&db, &media, true).await.unwrap().is_empty());

    sql(
        &db,
        "DELETE FROM media WHERE account_id=1 AND id='10_7_audio_v9'",
    )
    .await;
    assert_eq!(db::records(&db, &media, true).await.unwrap().len(), 1);
}

#[tokio::test]
async fn deleted_audio_twin_lends_only_its_done_transcript_to_the_surviving_voice() {
    let db = archive().await;
    sql(
        &db,
        r#"INSERT INTO media
        (account_id,chat_id,message_id,id,type,downloaded,file_path,content_hash) VALUES
        (1,10,7,'10_7_voice','voice',1,'10/7.ogg','sound'),
        (1,10,7,'10_7_audio','audio',1,'10/7.ogg','sound');
        INSERT INTO media_transcripts
        (account_id,media_id,status,idempotency_key,text,requested_at,created_at) VALUES
        (1,'10_7_audio','done','sound','said once',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
        (1,'10_7_audio','failed','sound','failed',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
        (1,'10_7_audio','done','other','different audio',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
        (2,'10_7_audio','done','sound','other account',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
        DELETE FROM media WHERE account_id=1 AND id='10_7_audio';"#,
    )
    .await;
    let app = protected(db, settings());
    let path = "/api/chats/one/media/7_voice/transcripts";
    let rows = call(&app, "GET", path, user(), 200).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["text"], "said once");
    let queued = call(&app, "POST", path, user(), 200).await;
    assert_eq!(call(&app, "GET", path, user(), 200).await, json!([queued]));
}

#[tokio::test]
async fn disabled_reads_and_ask_eligibility_do_not_require_a_service() {
    let db = archive().await;
    let off = protected(
        db.clone(),
        Settings {
            enabled: false,
            ..settings()
        },
    );
    assert_eq!(
        call(&off, "GET", STATUS, user(), 200).await,
        json!({"enabled":false,"configured":false,"server_name":null,"server_version":null})
    );
    for path in [STORAGE, CHAT] {
        assert_eq!(
            call(&off, "POST", path, user(), 409).await["detail"],
            "Transcription is off"
        );
        assert_eq!(call(&off, "GET", path, user(), 200).await, json!([]));
    }
    let app = protected(db, settings());
    assert_eq!(
        call(&app, "POST", "/api/media/photo/transcripts", user(), 409).await["detail"],
        "Only voice, audio and video can be transcribed"
    );
    assert_eq!(
        call(
            &app,
            "POST",
            "/api/media/duplicate/transcripts",
            user(),
            409
        )
        .await["detail"],
        "Not downloaded yet"
    );
    assert_eq!(
        call(&app, "POST", AUDIO, user(), 200).await["status"],
        "queued"
    );
}

#[tokio::test]
async fn concurrent_asks_reuse_one_row_and_rate_limit_across_paths() {
    let db = archive().await;
    let app = protected(
        db.clone(),
        Settings {
            rate_limit: 1,
            ..settings()
        },
    );
    let (record, view) = tokio::join!(
        call(&app, "POST", STORAGE, user(), 200),
        call(&app, "POST", CHAT, user(), 200)
    );
    assert_eq!(record["id"], view["id"]);
    assert_eq!(record["created_at"], record["requested_at"]);
    assert!(record["job_id"].is_null() && record["preset"].is_null());
    assert_eq!(db::waiting(&db).await.unwrap(), 1);
    let (headers, body) = send(&app, request("POST", AUDIO, user()), 429).await;
    assert_eq!(headers["retry-after"], "600");
    assert_eq!(
        body["detail"],
        "Too many transcript requests. Try again in 10 minutes."
    );
    let mut session = request("POST", AUDIO, user());
    session.extensions_mut().insert(VerifiedSession {
        username: "different".into(),
        id: "abc".into(),
    });
    send(&app, session, 429).await;
    let mut session = request("POST", AUDIO, user());
    session.extensions_mut().insert(VerifiedSession {
        username: user().username,
        id: "abc".into(),
    });
    send(&app, session, 200).await;
}

/// Another program holds the lock of the archive. One wait of the viewer is
/// 100 ms here. A person waits for the answer, so a press waits no second time.
#[tokio::test]
async fn a_press_returns_after_one_wait_for_a_locked_archive() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:///{}/archive.db", dir.path().display());
    let Database::Sqlite(other) = archive_at(&url).await else {
        unreachable!()
    };
    let options = other.connect_options().as_ref().clone();
    let options = options.busy_timeout(std::time::Duration::from_millis(100));
    let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
    let app = protected(Database::Sqlite(pool), settings());
    let held = other.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let start = std::time::Instant::now();
    call(&app, "POST", STORAGE, user(), 503).await;
    let waited = start.elapsed().as_millis();
    // Six waits and their pauses take 3.7 seconds.
    assert!((100..2000).contains(&waited), "{waited} ms");
    held.rollback().await.unwrap();
    call(&app, "POST", STORAGE, user(), 200).await;
}

#[tokio::test]
async fn capacity_ignores_old_and_claimed_rows_refunds_refusals_and_exempts_master() {
    let db = archive().await;
    let app = protected(
        db.clone(),
        Settings {
            max_open: 1,
            rate_limit: 1,
            ..settings()
        },
    );
    let mut master = user();
    master.role = "master".into();
    call(&app, "POST", STORAGE, master.clone(), 200).await;
    let (headers, _) = send(&app, request("POST", AUDIO, user()), 429).await;
    assert_eq!(headers["retry-after"], "900");
    call(
        &app,
        "POST",
        "/api/media/elsewhere/transcripts",
        master,
        200,
    )
    .await;
    sql(
        &db,
        "UPDATE media_transcripts SET requested_at = '2000-01-01 00:00:00' WHERE media_id='shared';
        UPDATE media_transcripts SET preset = 'fast' WHERE media_id='elsewhere';",
    )
    .await;
    assert_eq!(db::waiting(&db).await.unwrap(), 0);
    call(&app, "POST", AUDIO, user(), 200).await;
}

#[tokio::test]
async fn anonymous_reuses_finished_rows_and_authenticated_retry_forces_a_new_row() {
    let db = archive().await;
    let app = protected(db.clone(), settings());
    let mut anon = user();
    anon.username = "anonymous".into();
    let row = call(&app, "POST", STORAGE, anon.clone(), 200).await;
    for statement in [
        "UPDATE media_transcripts SET status='running'",
        "UPDATE media_transcripts SET status='skipped'",
        "UPDATE media_transcripts SET status='done'",
    ] {
        sql(&db, statement).await;
        assert_eq!(
            call(&app, "POST", CHAT, anon.clone(), 200).await["id"],
            row["id"]
        );
    }
    assert_ne!(
        call(&app, "POST", STORAGE, user(), 200).await["id"],
        row["id"]
    );
    sql(
        &db,
        "UPDATE media_transcripts SET status='failed' WHERE status='queued'",
    )
    .await;
    assert_eq!(
        call(&app, "POST", CHAT, anon, 200).await["status"],
        "queued"
    );
}

const SYNTHETIC_KEY: &[u8] = b"offline fixture";

fn secret() -> String {
    format!("whsec_{}", STANDARD.encode(SYNTHETIC_KEY))
}

fn signed_at(body: &str, time: i64) -> Request {
    let mut mac = Hmac::<Sha256>::new_from_slice(SYNTHETIC_KEY).unwrap();
    mac.update(format!("event.{time}.").as_bytes());
    mac.update(body.as_bytes());
    let signature = STANDARD.encode(mac.finalize().into_bytes());
    Request::builder()
        .uri(CALLBACK)
        .method("POST")
        .header("webhook-id", "event")
        .header("webhook-timestamp", time)
        .header("webhook-signature", format!("v1,invalid v1,{signature}"))
        .body(Body::from(body.to_owned()))
        .unwrap()
}

fn signed(body: &str) -> Request {
    signed_at(body, Utc::now().timestamp())
}

#[tokio::test]
async fn callback_registration_header_and_raw_body_checks() {
    let db = archive().await;
    for (enabled, key) in [
        (false, secret()),
        (true, "whsec_!".into()),
        (true, String::new()),
    ] {
        send(
            &callback::routes(db.clone(), enabled, &key),
            signed("{}"),
            404,
        )
        .await;
    }
    // web/main.py logs the two refusals that a wrong secret or clock causes.
    let lines = ta_db::viewer_log::capture(|| async {
        let app = callback::routes(db, true, &secret());
        let mut absent = signed("{}");
        absent.headers_mut().remove("webhook-id");
        assert_eq!(
            send(&app, absent, 400).await.1["detail"],
            "Missing webhook headers"
        );
        for (declared, expected) in [("invalid", 400), ("262145", 413)] {
            let mut req = signed("{}");
            req.headers_mut()
                .insert("content-length", declared.parse().unwrap());
            send(&app, req, expected).await;
        }
        let mut oversized = signed("{}");
        *oversized.body_mut() = Body::from(vec![b' '; ta_transcription::CALLBACK_MAX_BYTES + 1]);
        send(&app, oversized, 413).await;
        send(&app, signed_at("{}", Utc::now().timestamp() - 301), 401).await;
        let mut changed = signed("{}");
        *changed.body_mut() = Body::from("{ }");
        assert_eq!(
            send(&app, changed, 401).await.1["detail"],
            "Invalid signature"
        );
        assert_eq!(
            send(&app, signed("["), 400).await.1["detail"],
            "Invalid JSON"
        );
        send(&app, signed("null"), 204).await;
    })
    .await;
    assert_eq!(
        lines,
        [
            "WARNING - Rejected transcription callback: stale",
            "WARNING - Rejected transcription callback: bad_signature",
        ]
    );
}

#[tokio::test]
async fn callback_fills_matching_open_rows_once_and_publishes_only_changes() {
    let db = archive().await;
    sql(
        &db,
        r#"INSERT INTO media_transcripts
        (account_id,media_id,status,idempotency_key,job_id,requested_at,created_at,source) VALUES
        (1,'shared','queued','digest','job',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'original'),
        (2,'shared','running','digest','job',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,NULL),
        (1,'imported','running','digest','other',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,NULL),
        (1,'elsewhere','done','digest',NULL,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,NULL),
        (1,'duplicate','queued','digest',NULL,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,NULL)"#,
    )
    .await;
    let (tx, mut rx) = broadcast::channel::<TranscriptChange>(8);
    let app = callback::routes(db.clone(), true, &secret()).layer(Extension(tx));
    let read = protected(db.clone(), settings());
    let event = json!({"type":"transcription.completed","data":{
        "job_id":"job","metadata":{"content_hash":"digest"},"text":"sample",
        "language":"English","duration_s":1.25,"confidence":0.9,"language_confidence":0.75,
        "engine":{"models":["model"]},"words":[{"w":"sample","s":0.5}],
        "segments":[{"speaker":"A","text":"sample"}]
    }});
    for ignored in [
        json!({"type":"unknown","data":event["data"]}),
        json!({"type":"transcription.failed","data":{"deleted":true,"metadata":{"content_hash":"digest"}}}),
        json!({"type":"transcription.completed","data":{"metadata":{"content_hash":"digest"},"result_url":"ignored"}}),
        json!({"type":"transcription.failed","data":{"metadata":{"content_hash":"missing"}}}),
    ] {
        send(&app, signed(&ignored.to_string()), 204).await;
    }
    assert!(rx.try_recv().is_err());
    let body = event.to_string();
    send(&app, signed(&body), 204).await;
    for account in 1..=2 {
        let change = rx.try_recv().unwrap();
        assert_eq!(
            (
                change.account_id,
                change.chat_id,
                change.message_id,
                change.transcript_id
            ),
            (account, 10, Some(7), account)
        );
        assert_eq!(change.status, "done");
        assert_eq!(change.media_id, "shared");
    }
    assert!(rx.try_recv().is_err());
    let rows = call(&read, "GET", STORAGE, user(), 200).await;
    for row in rows.as_array().unwrap() {
        assert_eq!(row["status"], "done");
        assert_eq!(row["job_id"], "job");
        assert_eq!(row["text"], "sample");
        assert_eq!(row["engine_name"], "akou");
        assert_eq!(row["engine_version"], "1.2");
        assert_eq!(row["language"], "en");
        assert_eq!(row["models"], json!(["model"]));
        assert_eq!(row["duration_s"], 1.25);
        assert_eq!(row["words"][0]["w"], "sample");
        assert_eq!(row["segments"][0]["speaker"], "A");
        assert!(row["completed_at"].is_string());
    }
    assert_eq!(rows[1]["source"], "original");
    // Same audio, no job yet: a later attempt the delivery must not answer.
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let unbound: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media_transcripts WHERE media_id='duplicate'
         AND status='queued' AND job_id IS NULL AND text IS NULL",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(unbound, 1);
    assert_eq!(
        call(&read, "GET", AUDIO, user(), 200).await[0]["status"],
        "running"
    );
    call(&read, "POST", STORAGE, user(), 200).await;
    sql(
        &db,
        "UPDATE media_transcripts SET idempotency_key='digest' WHERE status='queued'",
    )
    .await;
    send(&app, signed(&body), 204).await;
    assert_eq!(
        call(&read, "GET", CHAT, user(), 200).await[0]["status"],
        "queued"
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn deliveries_without_a_matching_job_leave_open_attempts_alone() {
    let db = archive().await;
    sql(
        &db,
        "INSERT INTO media_transcripts
        (account_id,media_id,status,idempotency_key,job_id,requested_at,created_at) VALUES
        (1,'shared','queued','digest',NULL,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
        (2,'shared','running','digest','remaining',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP)",
    )
    .await;
    let app = callback::routes(db.clone(), true, &secret()).merge(protected(db, settings()));
    // A jobless redelivery and another job's outcome for the same audio say
    // nothing about the open attempt that has no job yet.
    for body in [
        r#"{"type":"transcription.cancelled","data":{"metadata":{"content_hash":"digest"}}}"#,
        r#"{"type":"transcription.failed","data":{"job_id":"","metadata":{"content_hash":"digest"}}}"#,
        r#"{"type":"transcription.completed","data":{"job_id":"earlier","metadata":{"content_hash":"digest"},"text":"stale"}}"#,
    ] {
        send(&app, signed(body), 204).await;
    }
    let rows = call(&app, "GET", STORAGE, user(), 200).await;
    assert_eq!(rows[1]["status"], "queued");
    assert!(rows[1]["text"].is_null());
    assert!(rows[1]["job_id"].is_null());
    assert_eq!(rows[0]["status"], "running");
    send(&app,signed(r#"{"type":"transcription.failed","data":{"job_id":"remaining","metadata":{"content_hash":"digest"},"error":{"code":"no_audio"}}}"#),204).await;
    let rows = call(&app, "GET", STORAGE, user(), 200).await;
    assert_eq!(rows[0]["status"], "failed");
    assert_eq!(rows[0]["error"], "no_audio");
    assert!(rows[0]["engine_name"].is_null());
    assert_eq!(rows[1]["status"], "queued");
}

// F039: an edit can replace a message's media while its transcript is
// pending. The completion still signals the chat through the historical copy.
// F040: if that lookup fails, nothing commits and a redelivery signals.
#[tokio::test]
async fn completion_signals_historical_media_and_stays_retryable() {
    let db = archive().await;
    sql(
        &db,
        "INSERT INTO media_transcripts
        (account_id,media_id,status,idempotency_key,job_id,requested_at,created_at) VALUES
        (1,'old-z','running','digest','old-job',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP)",
    )
    .await;
    let (tx, mut rx) = broadcast::channel::<TranscriptChange>(8);
    let app = callback::routes(db.clone(), true, &secret()).layer(Extension(tx));
    let body = r#"{"type":"transcription.completed","data":{"job_id":"old-job",
        "metadata":{"content_hash":"digest"},"text":"sample"}}"#;
    sql(&db, "ALTER TABLE media_versions RENAME TO versions_gone").await;
    send(&app, signed(body), 500).await;
    assert!(rx.try_recv().is_err());
    sql(&db, "ALTER TABLE versions_gone RENAME TO media_versions").await;
    send(&app, signed(body), 204).await;
    let change = rx.try_recv().unwrap();
    assert_eq!(
        (change.account_id, change.chat_id, change.message_id),
        (1, 10, Some(7))
    );
    assert_eq!(
        (change.media_id.as_str(), change.status.as_str()),
        ("old-z", "done")
    );
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn anonymous_quota_uses_peer_unless_forwarded_addresses_are_trusted() {
    use axum::extract::ConnectInfo;
    use std::net::SocketAddr;
    let mut anon = user();
    anon.username = "anonymous".into();
    for trust_proxy in [false, true] {
        let app = protected(
            archive().await,
            Settings {
                rate_limit: 1,
                trust_proxy,
                ..settings()
            },
        );
        let forwarded = |path, address: &'static str| {
            let mut req = request("POST", path, anon.clone());
            req.extensions_mut()
                .insert(ConnectInfo("192.0.2.1:8000".parse::<SocketAddr>().unwrap()));
            req.headers_mut()
                .insert("x-forwarded-for", address.parse().unwrap());
            req
        };
        send(&app, forwarded(STORAGE, "192.0.2.2, 192.0.2.3"), 200).await;
        send(&app, forwarded(AUDIO, "192.0.2.2, 192.0.2.4"), 429).await;
        send(
            &app,
            forwarded(AUDIO, "192.0.2.5"),
            if trust_proxy { 200 } else { 429 },
        )
        .await;
    }
}

#[tokio::test]
async fn competing_inserts_share_the_winning_row_and_anonymous_terminal_race_does_not_enqueue() {
    let db = archive().await;
    let media = db::chat_media(&db, 1, 10, "7_video_note", true)
        .await
        .unwrap();
    let (left, right) = tokio::join!(
        db::enqueue(&db, &media, true),
        db::enqueue(&db, &media, true)
    );
    assert_eq!(left.unwrap().id, right.unwrap().id);
    sql(&db, "UPDATE media_transcripts SET status='done'").await;
    let Err(error) = db::enqueue(&db, &media, false).await else {
        panic!("queued over a completed row")
    };
    assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(error.detail, "Try again");
    assert_eq!(db::records(&db, &media, false).await.unwrap().len(), 1);
}
