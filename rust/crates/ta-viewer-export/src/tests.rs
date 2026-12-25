use super::*;
use axum::{body::to_bytes, http::Request};
use serde_json::Value;
use std::{fs, path::Path as FilePath, process::Command};
use ta_scope::ChatScope;
use tower::ServiceExt;

const SEED: &str = r#"
INSERT INTO accounts(id,label) VALUES(2,'second');
INSERT INTO chats(account_id,id,ref,type,title,last_synced_message_id,phone) VALUES
 (1,-7,'other','private','Other',0,'hidden'),
 (2,-7,'mine','private','Café Room!',0,'hidden'),
 (2,-8,'sibling','private','Sibling',0,'hidden');
INSERT INTO chats(account_id,id,ref,type,first_name,last_name,username,last_synced_message_id) VALUES
 (2,4,'sender','private','Test','Sender','handle',0);
INSERT INTO users(id,first_name,last_name,username,is_bot) VALUES(4,'Test','Sender','handle',0);
INSERT INTO users(id,is_bot) VALUES(5,0),(6,0);
INSERT INTO messages(account_id,chat_id,id,sender_id,sender_name,date,text,is_outgoing,is_pinned,created_at,raw_data) VALUES
 (1,-7,1,NULL,NULL,'2025-02-01 12:00:00','hidden',0,0,'2025-02-01 12:00:00',NULL),
 (1,-7,2,NULL,NULL,'2025-02-01 12:00:00','hidden',0,0,'2025-02-01 12:00:00',NULL),
 (2,-8,1,NULL,NULL,'2025-02-01 12:00:00','hidden',0,0,'2025-02-01 12:00:00',NULL),
 (2,-7,2,4,NULL,'2025-02-01 12:00:00.123400','second',0,0,'2025-02-01 12:00:00',NULL),
 (2,-7,1,4,'  Former  ','2025-02-01 12:00:00.123400','first & last',1,1,'2025-02-01 12:00:00','{"geo":{"lat":1},"private":"hidden"}'),
 (2,-7,3,NULL,NULL,'2025-02-02 00:00:00','later',0,0,'2025-02-02 00:00:00',NULL);
UPDATE messages SET edit_hide=1,is_deleted=1,deleted_at='2025-02-02 12:00:00' WHERE id=1;
INSERT INTO media(account_id,chat_id,message_id,id,type,file_name,file_path,downloaded) VALUES
 (1,-7,1,'current','video','hidden','hidden',1),
 (2,-8,1,'other','video','hidden','hidden',1),
 (2,-7,1,'pending','photo','pending.jpg','hidden',0),
 (2,-7,1,'current','video','clip.mp4','-7/clip.mp4',1),
 (2,-7,1,'unsafe','photo','unsafe.jpg','../outside.jpg',1);
INSERT INTO message_versions(account_id,chat_id,message_id,date,change_hash,text,entities,captured_at) VALUES
 (1,-7,1,'2025-02-01 12:00:00','other','hidden',NULL,'2025-03-10 00:00:00'),
 (2,-7,1,'2025-02-01 12:00:00','old','draft','[]','2025-02-01 12:01:00'),
 (2,-7,1,'2025-02-01 12:00:00','new','revised','[{"type":"bold"}]','2025-02-01 12:03:00');
INSERT INTO media_versions(account_id,chat_id,message_id,media_id,date,captured_at,downloaded,file_path) VALUES
 (2,-7,1,'before','2025-01-01 00:00:00','2025-01-01 00:00:01',1,'hidden'),
 (2,-7,1,'prior','2025-02-01 12:00:00','2025-02-01 12:03:00',1,'hidden');
INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at,text,words,diarize,copied_from_id) VALUES
 (2,'prior','done','2025-02-01 12:00:00','2025-02-01 12:00:00','older','bad',NULL,22),
 (2,'current','done','2025-02-01 12:01:00','2025-02-01 12:01:00','newest','[1]',TRUE,22),
 (1,'current','done','2025-02-01 12:01:00','2025-02-01 12:01:00','hidden','[]',NULL,NULL);
INSERT INTO message_snapshots(account_id,chat_id,message_id,kind,payload,observed_at) VALUES
 (2,-7,1,'poll','{"votes":4}','2025-02-10 00:00:00'),
 (2,-8,1,'poll','{"hidden":true}','2025-03-10 00:00:00');
INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,observed_at) VALUES
 (2,-7,1,'👍',4,'2025-02-01 12:00:00.000001'),
 (2,-7,1,'👍',3,'2025-02-01 12:00:00'),
 (1,-7,2,'hidden',3,'2025-02-10 00:00:00');
INSERT INTO reactions(account_id,chat_id,message_id,emoji,user_id,count,removed_at) VALUES
 (2,-7,1,'👍',4,2,NULL),(2,-7,1,'👍',5,3,NULL),(2,-7,1,'gone',6,1,'2025-02-01 12:01:00');
"#;

async fn seed(db: &Database) {
    db.migrate().await.unwrap();
    match db {
        Database::Sqlite(pool) => {
            sqlx::raw_sql(SEED).execute(pool).await.unwrap();
        }
        Database::Postgres(pool) => {
            sqlx::raw_sql(SEED).execute(pool).await.unwrap();
        }
    }
}

fn viewer() -> Principal {
    Principal {
        username: "reader".into(),
        role: "viewer".into(),
        no_download: false,
        scope: ChatScope::from_columns([], Some("[2]"), Some(r#"["mine"]"#), false),
    }
}

fn limits() -> Limits {
    Limits {
        places: Arc::new(Semaphore::new(3)),
        wait: Duration::from_millis(100),
        piece: Duration::from_secs(60),
    }
}

fn app(db: &Database, root: &FilePath) -> Router {
    limited(db, root, limits())
}

fn limited(db: &Database, root: &FilePath, limits: Limits) -> Router {
    routes(
        db.clone(),
        media::Settings {
            root: root.join("media"),
            cache: Some(root.join("thumbs")),
            timezone: jiff::tz::TimeZone::UTC,
        },
        limits,
    )
}

async fn request(app: &Router, path: &str) -> Response {
    app.clone()
        .oneshot(
            Request::get(format!("/api/chats/{path}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn bytes(response: Response) -> Bytes {
    to_bytes(response.into_body(), 8 * ta_export::CHUNK)
        .await
        .unwrap()
}

async fn json_body(response: Response) -> Value {
    serde_json::from_slice(&bytes(response).await).unwrap()
}

#[tokio::test]
async fn errors_and_precedence() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let router = app(&db, FilePath::new("unused"));
    assert_eq!(request(&router, "mine/export").await.status(), 401);
    let allowed = router.clone().layer(Extension(viewer()));
    let failure = request(&allowed, "mine/export").await;
    assert_eq!(failure.status(), 500);
    assert_eq!(
        json_body(failure).await,
        json!({"detail":"Internal server error"})
    );
    seed(&db).await;
    for scope in [
        ChatScope::from_columns([], Some("[1]"), None, false),
        ChatScope::from_columns([], None, Some("[]"), false),
        ChatScope::from_columns([], Some("malformed"), None, false),
        ChatScope::from_columns([-8], None, None, false),
    ] {
        let restricted = router
            .clone()
            .layer(Extension(Principal { scope, ..viewer() }));
        assert_eq!(request(&restricted, "mine/export").await.status(), 404);
    }
    let blocked = router.layer(Extension(Principal {
        no_download: true,
        ..viewer()
    }));
    for path in [
        "missing/export",
        "other/export",
        "sibling/export",
        "Mine/export",
        "other/export?format=bad",
    ] {
        let response = request(&blocked, path).await;
        assert_eq!(response.status(), 404);
        assert_eq!(
            json_body(response).await,
            json!({"detail":"Chat not found"})
        );
    }
    let denied = request(&blocked, "mine/export?format=bad").await;
    assert_eq!(denied.status(), 403);
    assert_eq!(
        json_body(denied).await,
        json!({"detail":"Downloads disabled for this account"})
    );
    for (options, detail) in [
        (
            "media=",
            "media, max_file_mb and players apply to format=html only",
        ),
        ("format=HTML", "Invalid format. Use json or html."),
        (
            "format=html&max_file_mb=0",
            "max_file_mb must be a whole number from 1 to 3900",
        ),
        ("format=html&players=0", "players must be true or false"),
        (
            "format=html&media=audio",
            "Unknown media type 'audio'. Use any of: photo, video, voice, video_note, gif, sticker, file",
        ),
        ("from=bad", "Invalid from date. Use ISO 8601."),
        (
            "to=2025-01-01&from=2025-01-02",
            "'from' must be before 'to'",
        ),
        (
            "changed_since=",
            "Invalid changed_since timestamp. Use ISO 8601.",
        ),
    ] {
        let response = request(&allowed, &format!("mine/export?{options}")).await;
        assert_eq!(response.status(), 400);
        assert_eq!(json_body(response).await, json!({"detail":detail}));
    }
    db.close().await;
    assert_eq!(request(&allowed, "mine/export").await.status(), 503);
}

async fn exercise(db: Database) {
    seed(&db).await;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let router = app(&db, root).layer(Extension(viewer()));
    let response = request(
        &router,
        "mine/export?from=2025-02-01T13:00:00.123400%2B01:00&to=2025-02-01",
    )
    .await;
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"],
        "application/json; charset=utf-8"
    );
    assert_eq!(
        response.headers()["content-disposition"],
        "attachment; filename*=UTF-8''Caf%C3%A9%20Room_export.json"
    );
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    assert!(!response.headers().contains_key("content-length"));
    let body = bytes(response).await;
    let text = std::str::from_utf8(&body).unwrap();
    for field in [
        "hidden",
        "file_path",
        "downloaded",
        "copied_from_id",
        "reply_to_text",
        "raw_data",
        "is_pinned",
    ] {
        assert!(!text.contains(field), "{field}");
    }
    let data: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        data["chat"],
        json!({"id":-7,"ref":"mine","type":"private","title":"Café Room!","username":null})
    );
    let rows = data["messages"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], 1);
    assert_eq!(rows[0]["date"], "2025-02-01T12:00:00.123400");
    assert_eq!(
        rows[0]["sender"],
        json!({"name":"Former","username":"handle"})
    );
    assert_eq!(rows[1]["sender"]["name"], "Test Sender");
    assert_eq!(rows[0]["is_deleted"], true);
    assert_eq!(rows[0]["is_outgoing"], true);
    assert_eq!(rows[0]["edit_hide"], 1);
    assert_eq!(rows[0]["media_payload"], json!({"geo":{"lat":1}}));
    assert_eq!(rows[0]["media"][0]["media_id"], "current");
    assert_eq!(rows[0]["media"][2]["media_id"], "pending");
    let versions = &rows[0]["versions"];
    assert_eq!(versions[0]["media_only"], true);
    assert_eq!(versions[1]["media"], json!([]));
    assert_eq!(versions[2]["media"][0]["media_id"], "prior");
    assert_eq!(versions[2]["entities"][0]["type"], "bold");
    let transcripts = &rows[0]["transcripts"];
    assert_eq!(transcripts[0]["words"], json!([1]));
    assert_eq!(transcripts[0]["diarize"], true);
    assert_eq!(transcripts[1]["words"], json!([]));
    assert_eq!(transcripts[1]["text"], "older");
    assert_eq!(transcripts[1]["message_id"], 1);
    assert_eq!(rows[0]["snapshots"][0]["payload"], json!({"votes":4}));
    let history = &rows[0]["reaction_history"];
    assert_eq!(history[0]["count"], 3);
    assert_eq!(history[0]["observed_at"], "2025-02-01T12:00:00");
    assert_eq!(history[1]["observed_at"], "2025-02-01T12:00:00.000001");
    let delta = json_body(request(&router, "mine/export?changed_since=2025-02-10").await).await;
    assert_eq!(delta["filters"]["changed_since"], "2025-02-10T00:00:00");
    assert_eq!(delta["messages"], json!([rows[0]]));
    let empty = json_body(request(&router, "mine/export?changed_since=2025-02-11").await).await;
    assert_eq!(empty["messages"], json!([]));

    fs::create_dir_all(root.join("media/-7")).unwrap();
    fs::write(
        root.join("media/-7/clip.mp4"),
        vec![42; ta_export::CHUNK + 100],
    )
    .unwrap();
    fs::write(root.join("outside.jpg"), "hidden").unwrap();
    let scoped_thumbs =
        ta_export::media::thumbnail_cache_dir(&root.join("media"), Some(&root.join("thumbs")));
    fs::create_dir_all(scoped_thumbs.join("320/-7")).unwrap();
    fs::write(scoped_thumbs.join("320/-7/clip.mp4.webp"), "cached").unwrap();
    let response = request(&router, "mine/export?format=html&media=video,photo").await;
    assert_eq!(response.headers()["content-type"], "application/zip");
    assert_eq!(
        response.headers()["content-disposition"],
        "attachment; filename*=UTF-8''Caf%C3%A9%20Room_export.zip"
    );
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    let archive = root.join("archive.zip");
    fs::write(&archive, bytes(response).await).unwrap();
    let read = |entry: &str| zip_entry(&archive, entry).unwrap_or_else(|| panic!("{entry}"));
    let html = String::from_utf8(read("messages.html")).unwrap();
    let index = String::from_utf8(read("index.html")).unwrap();
    assert!(index.contains(&format!(
        " UTC by Archive-TG {}.</p>",
        ta_export::APP_VERSION
    )));
    assert!(html.contains("👍 5"));
    assert!(html.contains("first &amp; last"));
    assert!(!html.contains("hidden") && !html.contains("gone") && !html.contains("photos/1_2"));
    assert_eq!(
        read("video_files/1_1.mp4"),
        vec![42; ta_export::CHUNK + 100]
    );
    assert_eq!(read("video_files/1_1_thumb.webp"), b"cached");

    let limited = request(
        &router,
        "mine/export?format=html&media=video&max_file_mb=1&players=false",
    )
    .await;
    fs::write(&archive, bytes(limited).await).unwrap();
    let html = String::from_utf8(read("messages.html")).unwrap();
    assert!(html.contains("Larger than the 1 MB limit of this export"));
    assert!(!html.contains("video_files/"));

    // SQLite archives can contain timestamps written with fewer than six
    // fractional digits. The same instant must select the same rows.
    if let Database::Sqlite(pool) = &db {
        sqlx::query("UPDATE messages SET date='2025-02-01 12:00:00.1234' WHERE account_id=2 AND chat_id=-7 AND id=1")
            .execute(pool).await.unwrap();
    }
    for (bound, count) in [("from", 3), ("to", 0)] {
        let path = format!("mine/export?{bound}=2025-02-01T12:00:00.123400");
        let rows = json_body(request(&router, &path).await).await;
        assert_eq!(rows["messages"].as_array().unwrap().len(), count, "{bound}");
    }
    let more = "WITH RECURSIVE ids(n) AS (SELECT 4 UNION ALL SELECT n+1 FROM ids WHERE n<300)
        INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
        SELECT 2,-7,n,'2025-02-03 00:00:00','page',0,0 FROM ids";
    match &db {
        Database::Sqlite(pool) => {
            sqlx::query(more).execute(pool).await.unwrap();
        }
        Database::Postgres(pool) => {
            sqlx::query(more).execute(pool).await.unwrap();
        }
    }
    let all = json_body(request(&router, "mine/export?from=2025-02-01").await).await;
    let ids: Vec<_> = all["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, (1..=300).collect::<Vec<_>>());
    db.close().await;
}

#[tokio::test]
async fn html_export_reads_only_the_chats_own_legacy_folder() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    seed(&db).await;
    if let Database::Sqlite(pool) = &db {
        sqlx::raw_sql(
            "INSERT INTO chats(account_id,id,ref,type,title,last_synced_message_id)
              VALUES (2,7,'user','private','User',0);
             INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned) VALUES
              (2,-7,10,'2025-02-01 12:00:00','own',0,0),(2,-7,11,'2025-02-01 12:00:00','foreign',0,0),
              (2,-7,12,'2025-02-01 12:00:00','climb',0,0),(2,-7,13,'2025-02-01 12:00:00','same',0,0),
              (2,-7,14,'2025-02-01 12:00:00','size',0,0),(2,-7,15,'2025-02-01 12:00:00','hash',0,0),
              (2,7,1,'2025-02-01 12:00:00','user',0,0),(2,7,2,'2025-02-01 12:00:00','user',0,0);
             INSERT INTO media(account_id,chat_id,message_id,id,type,file_name,file_path,file_size,content_hash,downloaded) VALUES
              (2,-7,10,'own','document','own.bin','-7/512345678901_own.bin',3,NULL,1),
              (2,-7,11,'foreign','document','other.bin','-8/other.bin',5,NULL,1),
              (2,-7,12,'climb','document','user.bin','-7/../7/user.bin',NULL,NULL,1),
              (2,-7,13,'same','document','same.bin','-7/512345678902_same.bin',11,NULL,1),
              (2,-7,14,'size','document','size.bin','-7/512345678903_size.bin',99,NULL,1),
              (2,-7,15,'hash','document','legacy.bin','-7/legacy.bin',NULL,
               'c49fea7425fa7f8699897a97c159c6690267d9003bb78c53fafa8fc15c325d84',1),
              (2,7,1,'user','document','user.bin','7/user.bin',NULL,NULL,1),
              (2,7,2,'user_same','document','same.bin','7/512345678902_same.bin',11,NULL,1);",
        )
        .execute(pool)
        .await
        .unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (name, data) in [
        ("media/7/512345678901_own.bin", "own"),
        ("media/8/other.bin", "other"),
        ("media/7/user.bin", "user chat 7"),
        ("media/7/512345678902_same.bin", "user chat 7"),
        ("media/7/512345678903_size.bin", "own"),
        ("media/7/legacy.bin", "legacy"),
    ] {
        fs::create_dir_all(root.join(name).parent().unwrap()).unwrap();
        fs::write(root.join(name), data).unwrap();
    }
    let router = app(&db, root).layer(Extension(viewer()));
    let response = request(&router, "mine/export?format=html&media=file").await;
    assert_eq!(response.status(), 200);
    let archive = root.join("archive.zip");
    fs::write(&archive, bytes(response).await).unwrap();
    let read = |entry: &str| zip_entry(&archive, entry);
    // Chat -7 was once stored under `7/`. Migration 013 points its rows at
    // `-7/` and moved no file, so a file in `7/` that is bound to the row is
    // found there: by a Telegram file id name and the recorded size, or by
    // the recorded content hash.
    assert_eq!(read("files/10_1.bin").unwrap(), b"own");
    assert_eq!(read("files/15_1.bin").unwrap(), b"legacy");
    // `8/` belongs to another chat and must never fill a missing `-8/` row.
    assert!(read("files/11_1.bin").is_none());
    // A path that climbs out of `-7/` never reaches user chat 7's file.
    assert!(read("files/12_1.bin").is_none());
    // User chat 7 names a file of that name in `7/`, so it may be its own.
    assert!(read("files/13_1.bin").is_none());
    // A file of another size is not the row's file.
    assert!(read("files/14_1.bin").is_none());
    let html = String::from_utf8(read("messages.html").unwrap()).unwrap();
    assert!(html.contains("Missing from the archive") && !html.contains("files/11_1"));
    for entry in ["files/12_1", "files/13_1", "files/14_1"] {
        assert!(!html.contains(entry), "{entry}");
    }
    db.close().await;
}

#[tokio::test]
async fn sqlite_export() {
    exercise(Database::connect("sqlite::memory:").await.unwrap()).await;
}

#[tokio::test]
#[ignore = "requires initdb and pg_ctl on PATH for a disposable socket-only cluster"]
async fn postgres_export() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let data = dir.path().join("db");
    let socket = dir.path().to_str().unwrap();
    assert!(
        Command::new("initdb")
            .arg("-D")
            .arg(&data)
            .args(["-U", "fixture", "-A", "trust", "--no-locale", "-E", "UTF8"])
            .output()
            .unwrap()
            .status
            .success()
    );
    struct Cluster(std::path::PathBuf);
    impl Drop for Cluster {
        fn drop(&mut self) {
            let _ = Command::new("pg_ctl")
                .arg("-D")
                .arg(&self.0)
                .args(["-m", "fast", "-w", "stop"])
                .output();
        }
    }
    assert!(
        Command::new("pg_ctl")
            .arg("-D")
            .arg(&data)
            .arg("-l")
            .arg(dir.path().join("pg.log"))
            .arg("-o")
            .arg(format!("-h '' -k {socket}"))
            .args(["-w", "start"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let _cluster = Cluster(data);
    let db = Database::connect(&format!(
        "postgresql:///postgres?host={socket}&user=fixture"
    ))
    .await
    .unwrap();
    exercise(db).await;
}

#[tokio::test]
async fn late_failures_abort_body() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    seed(&db).await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::query("DROP TABLE message_snapshots")
        .execute(pool)
        .await
        .unwrap();
    let router = app(&db, FilePath::new("unused")).layer(Extension(viewer()));
    for path in ["mine/export", "mine/export?format=html"] {
        let response = request(&router, path).await;
        assert_eq!(response.status(), 200);
        assert!(
            to_bytes(response.into_body(), ta_export::CHUNK)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn bounded_writes_stop_on_disconnect() {
    let (tx, mut rx) = mpsc::channel(2);
    let writer = tokio::task::spawn_blocking(move || {
        let mut output = Output(tx, Duration::from_secs(60), false);
        output.write_all(&vec![1; ta_export::CHUNK * 5])
    });
    assert_eq!(rx.recv().await.unwrap().len(), PIECE);
    drop(rx);
    assert_eq!(
        writer.await.unwrap().unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
}

/// A file archive whose export is larger than what waits for a client. Its
/// texts do not compress.
async fn crowded(dir: &FilePath, limits: &Limits) -> (Database, Router) {
    let url = format!("sqlite:///{}", dir.join("archive.db").display());
    let db = Database::connect(&url).await.unwrap();
    seed(&db).await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::query(
        "WITH RECURSIVE n(id) AS (SELECT 10 UNION ALL SELECT id+1 FROM n WHERE id<400)
         INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
         SELECT 2,-7,id,'2025-02-03 00:00:00',hex(randomblob(500)),0,0 FROM n",
    )
    .execute(pool)
    .await
    .unwrap();
    let router = limited(&db, dir, limits.clone()).layer(Extension(viewer()));
    (db, router)
}

const JSON: &str = "mine/export";
const HTML: &str = "mine/export?format=html";

async fn piece(body: &mut Body) -> Option<Result<Bytes, axum::Error>> {
    use axum::body::HttpBody;
    let frame = std::future::poll_fn(|cx| std::pin::Pin::new(&mut *body).poll_frame(cx)).await?;
    Some(frame.map(|f| f.into_data().unwrap()))
}

/// Starts an export and takes only its first piece.
async fn stalled(router: &Router, path: &str) -> Body {
    let response = request(router, path).await;
    assert_eq!(response.status(), 200, "{path}");
    let mut body = response.into_body();
    piece(&mut body).await.unwrap().unwrap();
    body
}

async fn refused(router: &Router, path: &str) {
    let response = request(router, path).await;
    assert_eq!(response.status(), 503, "{path}");
    assert_eq!(response.headers()[header::RETRY_AFTER], "30");
    let kind = &response.headers()[header::CONTENT_TYPE];
    assert_eq!(kind, "text/plain; charset=utf-8");
    assert!(bytes(response).await.starts_with(b"Too many exports"));
}

async fn all_free(limits: &Limits) {
    timeout(Duration::from_secs(20), async {
        while limits.places.available_permits() < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("a place was not given back");
}

#[tokio::test]
async fn json_and_html_exports_share_three_places() {
    let dir = tempfile::tempdir().unwrap();
    let limits = limits();
    let (db, router) = crowded(dir.path(), &limits).await;
    let mut open = Vec::new();
    for path in [JSON, HTML, JSON] {
        open.push(stalled(&router, path).await);
    }
    for path in [JSON, HTML] {
        refused(&router, path).await;
    }
    // A client that leaves gives its place back.
    open.pop();
    let free = timeout(Duration::from_secs(20), limits.places.acquire());
    drop(free.await.unwrap().unwrap());
    drop(open);
    all_free(&limits).await;
    // So does an export that ends, and a request that gets no export.
    for path in [JSON, HTML] {
        let response = request(&router, path).await;
        assert!(to_bytes(response.into_body(), usize::MAX).await.is_ok());
        all_free(&limits).await;
    }
    assert_eq!(request(&router, "other/export").await.status(), 404);
    all_free(&limits).await;
    db.close().await;
}

#[tokio::test]
async fn an_export_ends_when_its_client_takes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits {
        piece: Duration::from_secs(3),
        ..limits()
    };
    let (db, router) = crowded(dir.path(), &limits).await;
    for path in [JSON, HTML] {
        let start = std::time::Instant::now();
        let mut body = stalled(&router, path).await;
        all_free(&limits).await;
        // One limit, not a second one for what was still in a buffer.
        let waited = start.elapsed();
        assert!(waited < limits.piece * 2, "{path}: {waited:?}");
        // The client sees that the file is not complete.
        let end = loop {
            match piece(&mut body).await {
                Some(Ok(_)) => {}
                end => break end,
            }
        };
        assert!(matches!(end, Some(Err(_))), "{path}");
    }
    db.close().await;
}

/// The limit is for one piece, so the export can last much longer.
#[tokio::test]
async fn a_slow_client_that_keeps_reading_gets_the_whole_file() {
    let dir = tempfile::tempdir().unwrap();
    let limits = Limits {
        piece: Duration::from_secs(2),
        ..limits()
    };
    let (db, router) = crowded(dir.path(), &limits).await;
    let whole = to_bytes(request(&router, JSON).await.into_body(), usize::MAX)
        .await
        .unwrap();
    let mut body = request(&router, JSON).await.into_body();
    let (mut slow, start) = (Vec::new(), std::time::Instant::now());
    while let Some(piece) = piece(&mut body).await {
        slow.extend_from_slice(&piece.unwrap());
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    assert!(start.elapsed() > limits.piece, "{:?}", start.elapsed());
    let messages = |b: &[u8]| serde_json::from_slice::<Value>(b).unwrap()["messages"].clone();
    assert_eq!(messages(&slow), messages(&whole));
    db.close().await;
}

#[tokio::test]
#[ignore = "requires ffmpeg for a synthetic video"]
async fn generates_poster_on_cache_miss() {
    use ta_export::media::MediaSource;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    fs::create_dir(root.join("-7")).unwrap();
    let video = root.join("-7/fixture.mp4");
    assert!(
        Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=green:s=64x64:d=2",
                "-c:v",
                "mpeg4"
            ])
            .arg(&video)
            .status()
            .unwrap()
            .success()
    );
    let poster = tokio::task::spawn_blocking(move || {
        let settings = media::Settings {
            root,
            cache: None,
            timezone: jiff::tz::TimeZone::UTC,
        };
        let db = tokio::runtime::Handle::current()
            .block_on(Database::connect("sqlite::memory:"))
            .unwrap();
        let mut files = media::Files(&settings, &db);
        let info = json!({"file_path":"-7/fixture.mp4"});
        assert!(files.poster(&info, &video, false).unwrap().is_none());
        files.poster(&info, &video, true).unwrap().unwrap()
    })
    .await
    .unwrap();
    assert_eq!(&poster[8..12], b"WEBP");
}

/// One entry of the export zip, found under its top-level folder.
fn zip_entry(archive: &FilePath, entry: &str) -> Option<Vec<u8>> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(archive).unwrap()).unwrap();
    let name = zip
        .file_names()
        .map(Result::unwrap)
        .find(|name| name.split_once('/').is_some_and(|(_, rest)| rest == entry))?
        .into_owned();
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut zip.by_name(&name).unwrap(), &mut bytes).unwrap();
    Some(bytes)
}
