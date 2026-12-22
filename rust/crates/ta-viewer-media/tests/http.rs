use axum::{
    Extension, Router,
    body::{Body, Bytes, to_bytes},
    http::{HeaderMap, Request},
};
use serde_json::{Value, json};
use std::{fs, path::Path};
use ta_db::Database;
use ta_scope::{ChatScope, Principal};
use ta_viewer_media::{Options, router_with_options};
use tower::ServiceExt;

const SEED: &str = r#"
INSERT INTO accounts (id,label) VALUES (2,'other');
INSERT INTO chats (account_id,id,ref,type,last_synced_message_id,avatar_photo_id)
 VALUES (1,7,'room','private',0,4),(2,7,'other','private',0,8),(1,9,'third','private',0,NULL),
 (1,-19,'group','group',0,NULL);
INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
 VALUES (1,7,1,7,'2024-01-02 12:00:00','a caption',0,0),
 (1,7,2,7,'2024-01-02 12:01:00','next',0,0),
 (2,7,1,7,'2024-01-02 12:02:00','other',0,0),
 (1,9,1,9,'2024-01-02 12:03:00','unrelated',0,0),
 (1,-19,1,9,'2024-01-02 12:04:00','group',0,0);
INSERT INTO media (account_id,chat_id,message_id,id,type,file_path,file_name,downloaded,content_hash)
 VALUES (1,7,1,'import_7_1','photo','7/photo.png','import_7_1_a name.png',1,NULL),
 (1,7,1,'voice_v2','voice','C:\old\media\7\sound.ogg','20_sound.ogg',1,'match'),
 (1,7,1,'doc','document','7/unsafe.svg','10_unsafe.svg',1,NULL),
 (1,7,2,'later','photo','7/photo.png','7_photo.png',1,NULL),
 (1,7,1,'bad','bad','7/../outside.jpg',NULL,0,NULL),
 (1,7,1,'link','link','7/link.jpg',NULL,0,NULL),
 (1,7,1,'legacy','video_note','19/legacy.mp4',NULL,0,NULL),
 (1,7,1,'absent','file',NULL,NULL,0,NULL),
 (2,7,1,'import_7_1','photo','7/other.png',NULL,1,NULL),
 (1,9,1,'third','sticker','7/other.png',NULL,1,NULL),
 (1,-19,1,'group_legacy','video_note','19/legacy.mp4',NULL,0,NULL);
INSERT INTO chats (account_id,id,ref,type,last_synced_message_id,avatar_photo_id)
 VALUES (1,19,'user19','private',0,NULL);
INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
 VALUES (1,-19,2,9,'2024-01-02 12:05:00','ok',0,0),(1,-19,3,9,'2024-01-02 12:06:00','same',0,0),
 (1,-19,4,9,'2024-01-02 12:07:00','size',0,0),(1,19,1,19,'2024-01-02 12:08:00','user',0,0);
INSERT INTO media (account_id,chat_id,message_id,id,type,file_path,file_size,downloaded)
 VALUES (1,-19,2,'g_ok','document','-19/512345678901_ok.bin',6,1),
 (1,-19,3,'g_same','document','-19/512345678902_same.bin',4,1),
 (1,-19,4,'g_size','document','-19/512345678903_size.bin',99,1),
 (1,19,1,'u_same','document','19/512345678902_same.bin',4,1);
INSERT INTO media_versions (account_id,chat_id,message_id,media_id,file_path,downloaded,date,captured_at)
 VALUES (2,7,1,'old','7/other.png',1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
 (1,7,1,'old','7/old.png',1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
 (1,7,2,'twin','7/twin.ogg',1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
INSERT INTO avatar_history (account_id,chat_id,photo_id,seen_at)
 VALUES (1,7,1,'2024-01-02 12:00:00'),(1,7,3,'2024-01-03 12:00:00'),
 (2,7,8,'2024-01-04 12:00:00'),(1,9,NULL,'2024-01-05 12:00:00');
INSERT INTO custom_emoji (document_id,file_name,downloaded,alt,text_color)
 VALUES (8,'8.webp',1,'ok',1),(9,'8.webp',1,NULL,0),(9007199254740993,'9007199254740993.tgs',1,NULL,0);
INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at,text,idempotency_key,segments)
 VALUES (2,'voice_v2','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'hidden','match',NULL),
 (1,'twin','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'spoken','match','[{"speaker":"s0","text":"a"},{"speaker":"s1","text":"b"}]');
"#;

fn fixtures(root: &Path) {
    for dir in [
        "7",
        "-19",
        "19",
        "avatars/users",
        "_emoji",
        ".thumbs/400/19",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap()
    }
    let image = image::RgbImage::from_pixel(640, 240, image::Rgb([11, 90, 123]));
    for name in [
        "7/photo.png",
        "avatars/users/7_4.jpg",
        "_emoji/8.webp",
        ".thumbs/400/19/legacy.webp",
    ] {
        image.save(root.join(name)).unwrap()
    }
    for (name, data) in [
        ("7/sound.ogg", "0123456789"),
        ("7/old.png", "earlier"),
        ("7/other.png", "other"),
        ("7/unsafe.svg", "<svg/>"),
        ("avatars/users/7_1.jpg", "previous"),
        ("avatars/users/7_8.jpg", "other avatar"),
        ("avatars/users/9.jpg", "removed"),
        ("-19/legacy.mp4", "legacy"),
        ("19/512345678901_ok.bin", "legacy"),
        ("19/512345678902_same.bin", "user"),
        ("19/512345678903_size.bin", "own"),
        ("_emoji/9007199254740993.tgs", "tgs-bytes"),
    ] {
        fs::write(root.join(name), data).unwrap()
    }
    #[cfg(unix)]
    {
        let outside = root.parent().unwrap().join("outside.jpg");
        fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("7/link.jpg")).unwrap();
    }
}
fn client(app: &Router, role: &str, restricted: bool, refs: &str) -> Router {
    app.clone().layer(Extension(Principal {
        username: "sample".to_string(),
        role: role.to_string(),
        no_download: restricted,
        scope: ChatScope::from_columns([], Some("[1]"), Some(refs), false),
    }))
}
async fn request(
    app: &Router,
    url: &str,
    headers: &[(&str, &str)],
    status: u16,
) -> (HeaderMap, Bytes) {
    let mut req = Request::builder()
        .uri(url)
        .method(if url.starts_with("/media/open") {
            "POST"
        } else {
            "GET"
        });
    for (name, value) in headers {
        req = req.header(*name, *value)
    }
    let response = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), status, "{url}");
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 2_000_000).await.unwrap();
    if let Some(len) = parts.headers.get("content-length") {
        assert_eq!(len.to_str().unwrap().parse::<usize>().unwrap(), bytes.len())
    }
    (parts.headers, bytes)
}
async fn get(app: &Router, url: &str) -> Bytes {
    request(app, url, &[], 200).await.1
}
async fn data(app: &Router, url: &str) -> Value {
    serde_json::from_slice(&get(app, url).await).unwrap()
}

async fn files(app: &Router, restricted: &Router) {
    let url = "/media/room/1_voice";
    let (headers, bytes) = request(app, url, &[], 200).await;
    assert_eq!(bytes, "0123456789");
    assert_eq!(headers["cache-control"], "private, no-cache");
    assert_eq!(headers["content-type"], "audio/ogg");
    assert!(!headers.contains_key("content-disposition"));
    let tag = headers["etag"].to_str().unwrap();
    let time = headers["last-modified"].to_str().unwrap();
    for (header, value) in [
        ("if-none-match", format!("W/{tag}")),
        ("if-modified-since", time.to_string()),
    ] {
        let (h, b) = request(app, url, &[(header, &value)], 304).await;
        assert_eq!(h["etag"], tag);
        assert!(b.is_empty())
    }
    request(
        app,
        url,
        &[("if-none-match", "bad"), ("if-modified-since", time)],
        200,
    )
    .await;
    let (partial, bytes) =
        request(app, url, &[("range", "bytes=2-5"), ("if-range", tag)], 206).await;
    assert_eq!(bytes, "2345");
    assert_eq!(partial["content-range"], "bytes 2-5/10");
    assert_eq!(
        request(app, url, &[("range", "bytes=-2")], 206).await.1,
        "89"
    );
    assert_eq!(
        request(app, url, &[("range", "bytes=5-"), ("if-range", "bad")], 200)
            .await
            .1,
        "0123456789"
    );
    let (h, b) = request(app, url, &[("range", "bytes=0-1,7-8")], 206).await;
    assert!(
        h["content-type"]
            .to_str()
            .unwrap()
            .starts_with("multipart/byteranges")
    );
    assert!(String::from_utf8_lossy(&b).contains("bytes 7-8/10"));
    request(app, url, &[("range", "bytes=bad")], 400).await;
    let (h, b) = request(app, url, &[("range", "bytes=15-20")], 416).await;
    assert_eq!(h["content-type"], "text/plain; charset=utf-8");
    assert_eq!(h["content-range"], "bytes */10");
    assert!(b.is_empty());
    let excessive = format!("bytes={}", ["1-2"; 101].join(","));
    request(app, url, &[("range", &excessive)], 200).await;
    request(restricted, url, &[("if-none-match", "*")], 403).await;
    request(restricted, "/media/thumb/320/room/1_photo", &[], 403).await;
    let (h, _) = request(app, "/media/room/1_photo?download=1", &[], 200).await;
    assert_eq!(
        h["content-disposition"],
        "attachment; filename*=utf-8''a%20name.png"
    );
    let (h, _) = request(app, "/media/room/1_document", &[], 200).await;
    assert_eq!(h["content-type"], "application/octet-stream");
    assert_eq!(
        h["content-disposition"],
        "attachment; filename=\"unsafe.svg\""
    );
    assert_eq!(get(app, "/media/room/1_v1").await, "earlier");
    // The group's row names its old folder `19/`; the file sits in `-19/`.
    assert_eq!(get(app, "/media/group/1_video_note").await, "legacy");
    for key in [
        "1_v2",
        "1_v01",
        "1_file",
        "1_bad",
        "1_link",
        "1_sticker",
        // The private chat 7 must not reach group -19's folder.
        "1_video_note",
        "oops",
    ] {
        request(app, &format!("/media/room/{key}"), &[], 404).await;
    }
    request(app, "/media/room/1_photo?download=invalid", &[], 422).await;
    request(app, "/media/thumb/111/room/1_photo", &[], 404).await;
    let (a, b) = tokio::join!(
        get(app, "/media/thumb/200/room/1_photo"),
        get(app, "/media/thumb/400/room/1_photo")
    );
    assert_eq!(a, b);
    assert_eq!(a, get(app, "/media/thumb/320/room/1_photo").await);
    let thumb = image::load_from_memory_with_format(&a, image::ImageFormat::WebP).unwrap();
    assert_eq!((thumb.width(), thumb.height()), (320, 120));
    request(app, "/media/thumb/320/room/1_video_note", &[], 404).await;
    let still = get(app, "/media/thumb/320/group/1_video_note").await;
    assert_eq!(still, a);
}

async fn images(app: &Router) {
    let avatar = get(app, "/media/avatar/room").await;
    assert_eq!(avatar, get(app, "/media/avatar/room/1").await);
    assert!(avatar.starts_with(&[255, 216]));
    assert_eq!(get(app, "/media/avatar/room?photo_id=1").await, "previous");
    request(app, "/media/avatar/room?photo_id=8", &[], 404).await;
    request(app, "/media/avatar/third", &[], 404).await;
    let history = data(app, "/api/chats/room/avatars").await;
    assert_eq!(
        history[0],
        json!({"photo_id":3,"url":"/media/avatar/room?photo_id=3","available":false,"seen_at":"2024-01-03T12:00:00"})
    );
    assert_eq!(history[1]["available"], true);
    let meta = data(app, "/api/custom-emoji?ids=8,9,12,9007199254740993").await;
    assert_eq!(
        meta["8"],
        json!({"kind":"image","ready":true,"alt":"ok","text_color":true})
    );
    assert_eq!(meta["9"]["ready"], false);
    assert!(meta.get("12").is_none());
    assert_eq!(meta["9007199254740993"]["kind"], "tgs");
    assert_eq!(
        request(app, "/media/emoji/8", &[], 200).await.0["cache-control"],
        "private, max-age=31536000, immutable"
    );
    request(app, "/media/emoji/9", &[], 404).await;
    request(app, "/api/custom-emoji?ids=0", &[], 400).await;
    request(app, "/api/custom-emoji", &[], 422).await;
}

async fn gallery(app: &Router, restricted: &Router) {
    assert_eq!(
        data(app, "/api/chats/room/media/counts").await,
        json!({"document":1,"voice":1,"photo":2})
    );
    let first = data(app, "/api/chats/room/media?limit=1").await;
    assert_eq!(first["has_more"], true);
    assert_eq!(first["items"][0]["id"], "2_photo");
    let decimal = data(app, "/api/chats/room/media?limit=1.0").await;
    assert_eq!(decimal["has_more"], true);
    assert_eq!(decimal["items"][0]["id"], "2_photo");
    let next = data(app, "/api/chats/room/media?before_id=2_photo").await;
    let voice = &next["items"][0];
    assert_eq!(voice["media_url"], "/media/room/1_voice?v=2");
    assert_eq!(voice["transcript"]["text"], "spoken");
    assert_eq!(voice["transcript"]["turns"][1]["speaker"], 2);
    let after = data(app, "/api/chats/room/media?after_id=1_photo&types=photo").await;
    assert_eq!(
        after["items"][0]["thumb_url"],
        "/media/thumb/320/room/2_photo"
    );
    for bad in ["1_sticker", "bad"] {
        assert_eq!(
            data(app, &format!("/api/chats/room/media?before_id={bad}")).await,
            json!({"items":[],"has_more":false})
        )
    }
    request(
        app,
        "/api/chats/room/media?before_id=a&after_id=b",
        &[],
        400,
    )
    .await;
    request(app, "/api/chats/room/media?limit=201", &[], 422).await;
    let hidden = data(restricted, "/api/chats/room/media").await;
    for row in hidden["items"].as_array().unwrap() {
        assert!(row["thumb_url"].is_null());
        for key in ["file_path", "media_url", "transcript", "transcripts"] {
            assert!(row.get(key).is_none())
        }
    }
}

async fn exercise(db: Database) {
    db.migrate().await.unwrap();
    match &db {
        Database::Sqlite(pool) => {
            sqlx::raw_sql(SEED).execute(pool).await.unwrap();
        }
        Database::Postgres(pool) => {
            sqlx::raw_sql(SEED).execute(pool).await.unwrap();
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    fixtures(&root);
    let router = router_with_options(
        db.clone(),
        Options {
            media_root: root,
            transcription_enabled: true,
            open_file: Some("test -f %PATH%".into()),
            open_path: Some("test -d %DIR%".into()),
            ..Options::default()
        },
    );
    let refs = r#"["room","third","other","group"]"#;
    let app = client(&router, "master", false, refs);
    let restricted = client(&router, "viewer", true, refs);
    files(&app, &restricted).await;
    images(&restricted).await;
    // A row of group -19 that migration 013 moved to `-19/` gets its file from
    // the old folder `19/` only when the file is bound to it: a Telegram file
    // id name and the recorded size, with no row of user chat 19 naming it.
    assert_eq!(get(&app, "/media/group/2_document").await, "legacy");
    request(&app, "/media/group/3_document", &[], 404).await;
    request(&app, "/media/group/4_document", &[], 404).await;
    gallery(&app, &restricted).await;
    for url in [
        "/media/other/1_photo",
        "/media/avatar/other",
        "/api/chats/other/media",
        "/media/unknown/1_photo",
    ] {
        let body = request(&app, url, &[("if-none-match", "*")], 404).await.1;
        assert_eq!(body, r#"{"detail":"Chat not found"}"#)
    }
    let denied = client(&router, "viewer", false, "broken");
    request(&denied, "/media/emoji/8", &[], 403).await;
    request(&denied, "/api/custom-emoji?ids=8", &[], 403).await;
    request(&denied, "/media/room/1_photo", &[], 404).await;
    request(&restricted, "/media/open/room/1_photo", &[], 403).await;
    request(
        &app,
        "/media/open/room/1_photo",
        &[("x-viewer-only", "TRUE")],
        403,
    )
    .await;
    request(&app, "/media/open/room/1_document", &[], 415).await;
    #[cfg(unix)]
    {
        assert_eq!(
            data(&app, "/media/open/room/1_photo").await,
            json!({"ok":true})
        );
        assert_eq!(
            data(&app, "/media/open-path/room/1_document").await,
            json!({"ok":true})
        );
    }
    db.close().await;
}

#[tokio::test]
async fn sqlite_http() {
    exercise(Database::connect("sqlite::memory:").await.unwrap()).await
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires local initdb and pg_ctl binaries, no external database"]
async fn postgres_http() {
    use std::process::Command;
    struct Cluster(tempfile::TempDir);
    impl Drop for Cluster {
        fn drop(&mut self) {
            let _ = Command::new("pg_ctl")
                .arg("-D")
                .arg(self.0.path().join("data"))
                .args(["-m", "immediate", "-w", "stop"])
                .output();
        }
    }
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let dir = tmp.path().join("data");
    assert!(
        Command::new("initdb")
            .arg("-D")
            .arg(&dir)
            .args([
                "-U",
                "fixture",
                "-A",
                "trust",
                "--no-sync",
                "--no-locale",
                "-E",
                "UTF8"
            ])
            .output()
            .unwrap()
            .status
            .success()
    );
    let flags = format!("-F -k {} -h ''", tmp.path().display());
    assert!(
        Command::new("pg_ctl")
            .arg("-D")
            .arg(&dir)
            .arg("-l")
            .arg(tmp.path().join("log"))
            .arg("-o")
            .arg(flags)
            .args(["-w", "start"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let cluster = Cluster(tmp);
    let url = format!(
        "postgresql:///postgres?host={}&user=fixture",
        cluster.0.path().display()
    );
    exercise(Database::connect(&url).await.unwrap()).await;
}

async fn sqlite(seed: &'static str) -> Database {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    run(&db, seed).await;
    db
}
async fn run(db: &Database, sql: &'static str) {
    let Database::Sqlite(pool) = db else {
        unreachable!()
    };
    sqlx::raw_sql(sql).execute(pool).await.unwrap();
}
async fn post(app: &Router, url: &str) -> (u16, Value) {
    let req = Request::builder().uri(url).method("POST");
    let response = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), 100_000).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn avatar_fallback_stays_within_the_accounts_own_photos() {
    let db = sqlite(
        "INSERT INTO accounts (id,label) VALUES (2,'other');
        INSERT INTO chats (account_id,id,ref,type,last_synced_message_id,avatar_photo_id)
         VALUES (1,7,'room','private',0,4),(2,7,'other','private',0,8);
        INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
         VALUES (1,7,1,7,'2024-01-02 12:00:00','hi',0,0);
        INSERT INTO avatar_history (account_id,chat_id,photo_id,seen_at)
         VALUES (1,7,3,'2024-01-03 12:00:00'),(2,7,8,'2024-01-04 12:00:00');",
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    let avatars = root.join("avatars/users");
    fs::create_dir_all(&avatars).unwrap();
    // Account 1 recorded photo 4 and saw photo 3; neither file is here yet.
    // Only account 2 saw photo 8, and the legacy file has no photo id.
    fs::write(avatars.join("7_8.jpg"), "other account").unwrap();
    fs::write(avatars.join("7.jpg"), "legacy").unwrap();
    let router = router_with_options(
        db,
        Options {
            media_root: root,
            ..Options::default()
        },
    );
    let app = client(&router, "viewer", false, r#"["room"]"#);
    for url in ["/media/avatar/room", "/media/avatar/room/1"] {
        request(&app, url, &[], 404).await;
    }
    fs::write(avatars.join("7_3.jpg"), "seen by account 1").unwrap();
    for url in ["/media/avatar/room", "/media/avatar/room/1"] {
        assert_eq!(get(&app, url).await, "seen by account 1");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn open_commands_run_in_the_shell_with_quoted_values() {
    let name = "a$(touch pwned)'b.jpg";
    let db = sqlite(String::leak(format!(
        "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id) VALUES (1,7,'room','private',0);
        INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
         VALUES (1,7,1,7,'2024-01-02 12:00:00','hi',0,0);
        INSERT INTO media (account_id,chat_id,message_id,id,type,file_path,downloaded)
         VALUES (1,7,1,'q','photo','7/{}',1);",
        name.replace('\'', "''")
    )))
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    fs::create_dir_all(root.join("7")).unwrap();
    fs::write(root.join("7").join(name), "photo").unwrap();
    let router = router_with_options(
        db,
        Options {
            media_root: root.clone(),
            // Shell syntax an operator may already use: a cd, &&, an env prefix.
            open_file: Some("cd %DIR% && touch %FILENAME%.seen".into()),
            open_path: Some("FOO=1 true %PATH%".into()),
            ..Options::default()
        },
    );
    let app = client(&router, "master", false, r#"["room"]"#);
    assert_eq!(
        post(&app, "/media/open-path/room/1_photo").await,
        (200, json!({"ok":true}))
    );
    assert_eq!(
        post(&app, "/media/open/room/1_photo").await,
        (200, json!({"ok":true}))
    );
    let seen = root.join("7").join(format!("{name}.seen"));
    for _ in 0..100 {
        if seen.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(seen.exists());
    assert!(!root.join("7/pwned").exists());
}

#[tokio::test]
async fn transcript_twins_stay_inside_the_served_chat() {
    let db = sqlite(
        "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
         VALUES (1,7,'room','private',0),(1,9,'third','private',0);
        INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
         VALUES (1,7,1,7,'2024-01-02 12:00:00','a',0,0),(1,7,2,7,'2024-01-02 12:01:00','c',0,0),
         (1,9,1,9,'2024-01-02 12:00:00','b',0,0);
        INSERT INTO media (account_id,chat_id,message_id,id,type,file_path,downloaded,content_hash)
         VALUES (1,7,1,'a','voice','7/a.ogg',1,'h'),(1,9,1,'b','voice','9/b.ogg',1,'h');
        INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at,text,idempotency_key)
         VALUES (1,'b','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'other chat','h');",
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    fs::create_dir_all(&root).unwrap();
    let router = router_with_options(
        db.clone(),
        Options {
            media_root: root,
            transcription_enabled: true,
            ..Options::default()
        },
    );
    // The viewer may read chat 7 only; the same audio was transcribed in chat 9.
    let app = client(&router, "viewer", false, r#"["room"]"#);
    let item = &data(&app, "/api/chats/room/media").await["items"][0];
    assert_eq!(item["id"], "1_voice");
    assert!(item["transcript"].is_null());
    assert_eq!(item["transcripts"], json!([]));
    // A twin whose media now lives only in chat 7's kept versions is still used.
    run(
        &db,
        "INSERT INTO media_versions (account_id,chat_id,message_id,media_id,file_path,downloaded,date,captured_at)
         VALUES (1,7,2,'gone','7/gone.ogg',1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
        INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at,text,idempotency_key)
         VALUES (1,'gone','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'same chat','h');",
    )
    .await;
    let item = &data(&app, "/api/chats/room/media").await["items"][0];
    assert_eq!(item["transcript"]["text"], "same chat");
    assert_eq!(item["transcripts"].as_array().unwrap().len(), 1);

    // Only the deleted twin matches the exact prefix without a conflicting owner.
    run(
        &db,
        "INSERT INTO media (account_id,chat_id,message_id,id,type,downloaded,content_hash)
         VALUES (1,9,1,'7_1_audio_v3','audio',1,'h');
         INSERT INTO media_versions (account_id,chat_id,message_id,media_id,downloaded,date,captured_at)
         VALUES (1,9,1,'7_1_audio_v4',1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
         INSERT INTO media_transcripts(id,account_id,media_id,status,requested_at,created_at,idempotency_key)
         VALUES (101,1,'7_1_audio_v2','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'h'),
                (102,1,'7_1_audio_v3','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'h'),
                (103,1,'7_1_audio_v4','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'h'),
                (104,1,'7_10_audio','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'h'),
                (105,1,'701_audio','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'h');",
    )
    .await;
    let item = &data(&app, "/api/chats/room/media?types=voice").await["items"][0];
    assert_eq!(item["transcripts"].as_array().unwrap().len(), 2);
    assert_eq!(item["transcript"]["id"], 101);
}

#[tokio::test]
async fn a_row_migration_013_moved_serves_its_file_from_the_old_folder() {
    // Started before v4.0.5: group -19 and channel -(10^12 + 20) wrote their
    // files under `19/` and `20/`. Migration 013 pointed their rows at `-19/`
    // and `-1000000000020/` and moved no file. `19/` is also the folder of
    // user chat 19.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    fs::create_dir_all(root.join("19")).unwrap();
    fs::create_dir_all(root.join("20")).unwrap();
    let img = image::RgbImage::from_pixel(64, 64, image::Rgb([11, 90, 123]));
    for name in [
        "19/1_x.png",
        "20/512345678904_photo.png",
        "19/612345678901_same.png",
        "19/712345678901_size.png",
    ] {
        img.save(root.join(name)).unwrap();
    }
    fs::write(root.join("19/2_user.png"), "user chat").unwrap();
    let photo = fs::read(root.join("19/1_x.png")).unwrap();
    let hash = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(&photo))
    };
    let size = photo.len();
    // `g` is bound by its content hash, `c` by its Telegram file id name and
    // size. `s` has the name and size too, but user chat 19 names a file of
    // that name in `19/`, and `z` records another size.
    let seed = format!(
        "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
         VALUES (1,-19,'group','group',0),(1,-1000000000020,'broadcast','channel',0),
         (1,-21,'third','group',0),(1,19,'user','private',0);
        INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
         VALUES (1,-19,1,9,'2024-01-02 12:00:00','g',0,0),(1,-19,2,9,'2024-01-02 12:01:00','t',0,0),
         (1,-19,3,9,'2024-01-02 12:02:00','s',0,0),(1,-19,4,9,'2024-01-02 12:03:00','z',0,0),
         (1,-1000000000020,100,9,'2024-01-02 12:00:00','c',0,0),
         (1,-21,1,9,'2024-01-02 12:00:00','o',0,0),(1,19,1,19,'2024-01-02 12:00:00','u',0,0),
         (1,19,2,19,'2024-01-02 12:01:00','v',0,0);
        INSERT INTO media (account_id,chat_id,message_id,id,type,file_path,file_name,file_size,content_hash,downloaded)
         VALUES (1,-19,1,'g','photo','-19/1_x.png','1_x.png',NULL,'{hash}',1),
         (1,-19,2,'t','photo','-19/../19/2_user.png',NULL,NULL,NULL,1),
         (1,-19,3,'s','photo','-19/612345678901_same.png',NULL,{size},NULL,1),
         (1,-19,4,'z','photo','-19/712345678901_size.png',NULL,{wrong},NULL,1),
         (1,-1000000000020,100,'c','photo','/old/media/-1000000000020/512345678904_photo.png',NULL,{size},NULL,1),
         (1,-21,1,'o','photo','-19/1_x.png',NULL,NULL,'{hash}',1),
         (1,19,1,'u','photo','19/2_user.png',NULL,NULL,NULL,1),
         (1,19,2,'v','photo','/old/media/19/612345678901_same.png',NULL,{size},NULL,1);",
        wrong = size + 1,
    );
    let db = sqlite(Box::leak(seed.into_boxed_str())).await;
    let router = router_with_options(
        db,
        Options {
            media_root: root.clone(),
            open_path: Some("true %PATH%".into()),
            ..Options::default()
        },
    );
    let app = client(
        &router,
        "master",
        false,
        r#"["group","broadcast","third","user"]"#,
    );
    assert_eq!(get(&app, "/media/group/1_photo").await, photo);
    let (headers, body) = request(&app, "/media/group/1_photo?download=1", &[], 200).await;
    assert_eq!(body, photo);
    assert_eq!(
        headers["content-disposition"],
        "attachment; filename=\"x.png\""
    );
    let (headers, _) = request(&app, "/media/thumb/200/group/1_photo", &[], 200).await;
    assert_eq!(headers["content-type"], "image/webp");
    assert_eq!(post(&app, "/media/open-path/group/1_photo").await.0, 200);
    assert_eq!(get(&app, "/media/broadcast/100_photo").await, photo);
    request(&app, "/media/thumb/320/broadcast/100_photo", &[], 200).await;
    // A file of user chat 19 with the row's name, and a file of another size,
    // stay out of every route.
    for key in ["3_photo", "4_photo"] {
        request(&app, &format!("/media/group/{key}"), &[], 404).await;
        request(&app, &format!("/media/thumb/200/group/{key}"), &[], 404).await;
        assert_eq!(
            post(&app, &format!("/media/open-path/group/{key}")).await.0,
            404
        );
    }
    assert_eq!(get(&app, "/media/user/2_photo").await, photo);
    // A path that climbs out of `-19/` never reaches the old folder.
    request(&app, "/media/group/2_photo", &[], 404).await;
    request(&app, "/media/thumb/200/group/2_photo", &[], 404).await;
    assert_eq!(post(&app, "/media/open-path/group/2_photo").await.0, 404);
    // Another chat's row naming `-19/1_x.png` is no way into `19/`.
    request(&app, "/media/third/1_photo", &[], 404).await;
    request(&app, "/media/thumb/200/third/1_photo", &[], 404).await;
    assert_eq!(post(&app, "/media/open-path/third/1_photo").await.0, 404);
    // User chat 19 keeps its own folder.
    assert_eq!(get(&app, "/media/user/1_photo").await, "user chat");
}

#[tokio::test]
async fn f051_untyped_gallery_item_returns_usable_cursor() {
    let db = sqlite(
        "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
         VALUES (1,7,'room','private',0);
        INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
         VALUES (1,7,1,1,'2024-01-01 12:00:00','one',0,0),
                (1,7,2,1,'2024-01-02 12:00:00','two',0,0),
                (1,7,3,1,'2024-01-03 12:00:00','three',0,0);
        INSERT INTO media (account_id,chat_id,message_id,id,type,file_path,downloaded)
         VALUES (1,7,1,'m1','photo','7/1.png',1),
                (1,7,2,'m2',NULL,'7/2.png',1),
                (1,7,3,'m3','','7/3.png',1);",
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    fs::create_dir_all(root.join("7")).unwrap();
    fs::write(root.join("7/1.png"), "one").unwrap();
    fs::write(root.join("7/2.png"), "two").unwrap();
    fs::write(root.join("7/3.png"), "three").unwrap();
    let router = router_with_options(
        db,
        Options {
            media_root: root,
            ..Options::default()
        },
    );
    let app = client(&router, "master", false, r#"["room"]"#);

    let p1 = data(&app, "/api/chats/room/media?limit=1").await;
    assert_eq!(p1["has_more"], true);
    let c1 = p1["items"][0]["id"]
        .as_str()
        .expect("empty-type item must have a string cursor");
    assert_eq!(c1, "3_");

    let p2 = data(
        &app,
        &format!("/api/chats/room/media?before_id={c1}&limit=1"),
    )
    .await;
    assert_eq!(p2["has_more"], true);
    let c2 = p2["items"][0]["id"]
        .as_str()
        .expect("NULL-type item must have a string cursor");
    assert_eq!(c2, "2_");

    let p3 = data(
        &app,
        &format!("/api/chats/room/media?before_id={c2}&limit=1"),
    )
    .await;
    assert_eq!(p3["has_more"], false);
    assert_eq!(p3["items"][0]["id"], "1_photo");

    assert_eq!(get(&app, "/media/room/2_").await, "two");
    assert_eq!(get(&app, "/media/room/3_").await, "three");
}

#[tokio::test]
async fn f053_media_root_becomes_available_after_startup() {
    let db = sqlite(
        "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
         VALUES (1,7,'room','private',0);
        INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
         VALUES (1,7,1,1,'2024-01-01 12:00:00','late',0,0);
        INSERT INTO media (account_id,chat_id,message_id,id,type,file_path,downloaded)
         VALUES (1,7,1,'m1','photo','7/photo.png',1);",
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let late_root = tmp.path().join("late-media");
    let router = router_with_options(
        db,
        Options {
            media_root: late_root.clone(),
            ..Options::default()
        },
    );
    let app = client(&router, "master", false, r#"["room"]"#);

    request(&app, "/media/room/1_photo", &[], 404).await;

    fs::create_dir_all(late_root.join("7")).unwrap();
    let img = image::RgbImage::from_pixel(64, 64, image::Rgb([11, 90, 123]));
    img.save(late_root.join("7/photo.png")).unwrap();

    request(&app, "/media/room/1_photo", &[], 200).await;
    let (h, body) = request(&app, "/media/thumb/320/room/1_photo", &[], 200).await;
    assert_eq!(h["content-type"], "image/webp");
    assert!(!body.is_empty());
}

#[tokio::test]
async fn f021_emoji_readiness_requires_servable_file() {
    let db = sqlite(
        "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
         VALUES (1,7,'room','private',0);
        INSERT INTO custom_emoji (document_id,file_name,downloaded,alt,text_color)
         VALUES (77,'77.webp',1,'missing',0),(78,'78.webp',1,'present',0);",
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    fs::create_dir_all(root.join("_emoji")).unwrap();
    let img = image::RgbImage::from_pixel(32, 32, image::Rgb([1, 2, 3]));
    img.save(root.join("_emoji/78.webp")).unwrap();
    let router = router_with_options(
        db,
        Options {
            media_root: root,
            ..Options::default()
        },
    );
    let app = client(&router, "master", false, r#"["room"]"#);

    let meta = data(&app, "/api/custom-emoji?ids=77,78").await;
    assert_eq!(meta["77"]["ready"], false);
    assert!(meta["77"]["kind"].is_null());
    assert_eq!(meta["78"]["ready"], true);
    assert_eq!(meta["78"]["kind"], "image");
}

#[tokio::test]
async fn f022_range_set_with_satisfiable_member_returns_206() {
    let db = sqlite(
        "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
         VALUES (1,7,'room','private',0);
        INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
         VALUES (1,7,1,1,'2024-01-01 12:00:00','audio',0,0);
        INSERT INTO media (account_id,chat_id,message_id,id,type,file_path,downloaded)
         VALUES (1,7,1,'m1','voice','7/sound.ogg',1);",
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    fs::create_dir_all(root.join("7")).unwrap();
    fs::write(root.join("7/sound.ogg"), "0123456789").unwrap();
    let router = router_with_options(
        db,
        Options {
            media_root: root,
            ..Options::default()
        },
    );
    let app = client(&router, "master", false, r#"["room"]"#);

    let (h, body) = request(
        &app,
        "/media/room/1_voice",
        &[("range", "bytes=0-3, 999-1000")],
        206,
    )
    .await;
    assert_eq!(h["content-range"], "bytes 0-3/10");
    assert_eq!(body.as_ref(), b"0123");

    let (h, body) = request(
        &app,
        "/media/room/1_voice",
        &[("range", "bytes=0-1, 7-8, 999-1000")],
        206,
    )
    .await;
    assert!(
        h["content-type"]
            .to_str()
            .unwrap()
            .starts_with("multipart/byteranges")
    );
    let text = String::from_utf8(body.to_vec()).unwrap();
    assert!(text.contains("bytes 0-1/10") && text.contains("bytes 7-8/10"));

    request(
        &app,
        "/media/room/1_voice",
        &[("range", "bytes=999-1000")],
        416,
    )
    .await;
}

#[tokio::test]
async fn f023_cache_validators_evaluated_before_range() {
    let db = sqlite(
        "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
         VALUES (1,7,'room','private',0);
        INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
         VALUES (1,7,1,1,'2024-01-01 12:00:00','audio',0,0);
        INSERT INTO media (account_id,chat_id,message_id,id,type,file_path,downloaded)
         VALUES (1,7,1,'m1','voice','7/sound.ogg',1);",
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    fs::create_dir_all(root.join("7")).unwrap();
    fs::write(root.join("7/sound.ogg"), "0123456789").unwrap();
    let router = router_with_options(
        db,
        Options {
            media_root: root,
            ..Options::default()
        },
    );
    let app = client(&router, "master", false, r#"["room"]"#);

    let (full, _) = request(&app, "/media/room/1_voice", &[], 200).await;
    let etag = full["etag"].to_str().unwrap().to_owned();
    let modified = full["last-modified"].to_str().unwrap().to_owned();

    let (_, body) = request(
        &app,
        "/media/room/1_voice",
        &[("if-none-match", &etag), ("range", "bytes=0-3")],
        304,
    )
    .await;
    assert!(body.is_empty());

    let (_, body) = request(
        &app,
        "/media/room/1_voice",
        &[("if-modified-since", &modified), ("range", "bytes=0-3")],
        304,
    )
    .await;
    assert!(body.is_empty());
}

#[tokio::test]
async fn f025_gallery_has_more_counts_gallery_items_not_storage_rows() {
    let db = sqlite(
        "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
         VALUES (1,7,'room','private',0);
        INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
         VALUES (1,7,10,1,'2024-01-02 12:00:00','twins',0,0);
        INSERT INTO media (account_id,chat_id,message_id,id,type,file_path,downloaded)
         VALUES (1,7,10,'7_10_photo','photo','7/10a.png',1),
                (1,7,10,'import_7_10','photo','7/10b.png',1);",
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    fs::create_dir_all(root.join("7")).unwrap();
    fs::write(root.join("7/10a.png"), "a").unwrap();
    fs::write(root.join("7/10b.png"), "b").unwrap();
    let router = router_with_options(
        db.clone(),
        Options {
            media_root: root,
            ..Options::default()
        },
    );
    let app = client(&router, "master", false, r#"["room"]"#);

    let only = data(&app, "/api/chats/room/media?limit=1").await;
    assert_eq!(only["items"].as_array().unwrap().len(), 1);
    assert_eq!(only["items"][0]["id"], "10_photo");
    assert_eq!(
        only["has_more"], false,
        "twin storage rows of the same gallery item must not set has_more=true"
    );

    run(
        &db,
        "INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
         VALUES (1,7,9,1,'2024-01-01 12:00:00','older',0,0);
        INSERT INTO media (account_id,chat_id,message_id,id,type,file_path,downloaded)
         VALUES (1,7,9,'7_9_photo','photo','7/9.png',1);",
    )
    .await;
    let p1 = data(&app, "/api/chats/room/media?limit=1").await;
    assert_eq!(p1["items"][0]["id"], "10_photo");
    assert_eq!(p1["has_more"], true);
    let p2 = data(&app, "/api/chats/room/media?before_id=10_photo&limit=1").await;
    assert_eq!(p2["items"][0]["id"], "9_photo");
    assert_eq!(p2["has_more"], false);
}

#[cfg(unix)]
#[tokio::test]
async fn thumbnail_cache_follows_switched_media_root_symlink() {
    use std::os::unix::fs::symlink;

    for use_configured_cache in [false, true] {
        let db = sqlite(
            "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
             VALUES (1,7,'room','private',0);
            INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
             VALUES (1,7,1,1,'2024-01-02 12:00:00','photo',0,0);
            INSERT INTO media (account_id,chat_id,message_id,id,type,file_path,downloaded)
             VALUES (1,7,1,'m1','photo','7/photo.png',1);",
        )
        .await;
        let tmp = tempfile::tempdir().unwrap();
        let root_a = tmp.path().join("root-a");
        let root_b = tmp.path().join("root-b");
        fs::create_dir_all(root_a.join("7")).unwrap();
        fs::create_dir_all(root_b.join("7")).unwrap();
        image::RgbImage::from_pixel(64, 64, image::Rgb([220, 20, 20]))
            .save(root_a.join("7/photo.png"))
            .unwrap();
        image::RgbImage::from_pixel(64, 64, image::Rgb([20, 20, 220]))
            .save(root_b.join("7/photo.png"))
            .unwrap();
        let link = tmp.path().join("media");
        symlink(&root_a, &link).unwrap();
        let configured = use_configured_cache.then(|| tmp.path().join("cache"));
        let router = router_with_options(
            db,
            Options {
                media_root: link.clone(),
                thumbnail_cache: configured,
                ..Options::default()
            },
        );
        let app = client(&router, "master", false, r#"["room"]"#);

        let (_, first) = request(&app, "/media/thumb/320/room/1_photo", &[], 200).await;
        fs::remove_file(&link).unwrap();
        symlink(&root_b, &link).unwrap();
        let (_, second) = request(&app, "/media/thumb/320/room/1_photo", &[], 200).await;
        assert_ne!(
            first, second,
            "switching media_root symlink from A to B must serve B's thumbnail (configured={use_configured_cache})"
        );
    }
}

#[tokio::test]
async fn media_ignores_unknown_range_unit_and_range_on_head() {
    let db = sqlite(
        "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
         VALUES (1,7,'room','private',0);
        INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
         VALUES (1,7,1,1,'2024-01-01 12:00:00','audio',0,0);
        INSERT INTO media (account_id,chat_id,message_id,id,type,file_path,downloaded)
         VALUES (1,7,1,'m1','voice','7/sound.ogg',1);",
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    fs::create_dir_all(root.join("7")).unwrap();
    fs::write(root.join("7/sound.ogg"), "0123456789").unwrap();
    let router = router_with_options(
        db,
        Options {
            media_root: root,
            ..Options::default()
        },
    );
    let app = client(&router, "master", false, r#"["room"]"#);

    // Unknown range unit is ignored per RFC 9110 §14.2 -> 200 with full 10-byte file.
    let (headers, body) =
        request(&app, "/media/room/1_voice", &[("range", "items=0-1")], 200).await;
    assert_eq!(headers["content-length"], "10");
    assert_eq!(&body[..], b"0123456789");

    // HEAD ignores Range per RFC 9110 §14.2 -> 200 with full Content-Length: 10.
    let req = Request::builder()
        .method("HEAD")
        .uri("/media/room/1_voice")
        .header("range", "bytes=0-1")
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert_eq!(response.headers()["content-length"], "10");
    let body = axum::body::to_bytes(response.into_body(), 1 << 16)
        .await
        .unwrap();
    assert!(body.is_empty());
}

// 9.x and v10 store a file as os.path.join(MEDIA_PATH, chat, name), with the
// media folder as configured (9.14.2 config.py:728, :1000). The backup and the
// listener write through a media folder or a chat folder that is a link to
// another disk, so the viewer serves those files. A link to a file elsewhere
// stays refused.
#[cfg(unix)]
#[tokio::test]
async fn a_linked_media_or_chat_folder_serves_its_files() {
    use std::os::unix::fs::symlink;
    for linked_root in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let disk = tmp.path().join("disk");
        let media = tmp.path().join("backup/media");
        fs::create_dir_all(media.parent().unwrap()).unwrap();
        if linked_root {
            fs::create_dir_all(disk.join("7")).unwrap();
            symlink(&disk, &media).unwrap();
        } else {
            fs::create_dir_all(&disk).unwrap();
            fs::create_dir(&media).unwrap();
            symlink(&disk, media.join("7")).unwrap();
        }
        let stored = media.join("7/1_photo.png");
        image::RgbImage::from_pixel(64, 64, image::Rgb([20, 120, 20]))
            .save(&stored)
            .unwrap();
        fs::write(tmp.path().join("secret.png"), "secret").unwrap();
        symlink(tmp.path().join("secret.png"), media.join("7/2_link.png")).unwrap();
        let seed = format!(
            "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
             VALUES (1,7,'room','private',0);
            INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
             VALUES (1,7,1,1,'2024-01-02 12:00:00','a',0,0),(1,7,2,1,'2024-01-02 12:01:00','b',0,0),
             (1,7,3,1,'2024-01-02 12:02:00','c',0,0);
            INSERT INTO media (account_id,chat_id,message_id,id,type,file_path,downloaded)
             VALUES (1,7,1,'m1','photo','{}',1),(1,7,2,'m2','photo','7/2_link.png',1),
             (1,7,3,'m3','photo','7/1_photo.png',1);",
            stored.display()
        );
        let db = sqlite(Box::leak(seed.into_boxed_str())).await;
        let router = router_with_options(
            db,
            Options {
                media_root: media.clone(),
                ..Options::default()
            },
        );
        let app = client(&router, "master", false, r#"["room"]"#);
        let case = format!("linked root {linked_root}");
        let photo = fs::read(&stored).unwrap();
        for url in ["/media/room/1_photo", "/media/room/3_photo"] {
            assert_eq!(request(&app, url, &[], 200).await.1, photo, "{case}");
        }
        request(&app, "/media/thumb/320/room/1_photo", &[], 200).await;
        let page = data(&app, "/api/chats/room/media?types=photo").await;
        let urls: Vec<_> = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["media_url"].clone())
            .collect();
        assert_eq!(
            urls,
            [
                json!("/media/room/3_photo"),
                json!("/media/room/2_photo"),
                json!("/media/room/1_photo")
            ],
            "{case}"
        );
        request(&app, "/media/room/2_photo", &[], 404).await;
    }
}

// #862, as 9.15.1: an anonymous admin posts as the group, and the reader is
// entitled to that chat, so the group's avatar is served as the sender's.
// A member posting as another channel keeps initials: that chat is not served.
#[tokio::test]
async fn a_group_sender_gets_the_groups_avatar_and_no_other_chat_does() {
    let db = sqlite(
        "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id,avatar_photo_id)
         VALUES (1,-1000000000009,'group','group',0,5),(1,-1000000000008,'channel','channel',0,6);
        INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
         VALUES (1,-1000000000009,1,-1000000000009,'2024-01-02 12:00:00','hi',0,0),
         (1,-1000000000009,2,-1000000000008,'2024-01-02 12:01:00','as a channel',0,0),
         (1,-1000000000009,3,NULL,'2024-01-02 12:02:00','no sender',0,0);",
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("media");
    let chats = root.join("avatars/chats");
    fs::create_dir_all(&chats).unwrap();
    fs::write(chats.join("-1000000000009_5.jpg"), "group photo").unwrap();
    fs::write(chats.join("-1000000000008_6.jpg"), "channel photo").unwrap();
    let router = router_with_options(
        db,
        Options {
            media_root: root,
            ..Options::default()
        },
    );
    let app = client(&router, "viewer", false, r#"["group","channel"]"#);
    assert_eq!(get(&app, "/media/avatar/group/1").await, "group photo");
    for url in ["/media/avatar/group/2", "/media/avatar/group/3"] {
        request(&app, url, &[], 404).await;
    }
}
