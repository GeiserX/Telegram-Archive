use super::*;
use axum::{
    body::{Body, to_bytes},
    http::Request,
};
use chrono::Utc;
use settings::Config;
use std::path::PathBuf;
use tower::ServiceExt;

fn pool(db: &Database) -> &sqlx::SqlitePool {
    let Database::Sqlite(pool) = db else {
        unreachable!()
    };
    pool
}

async fn setup() -> Database {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    sqlx::raw_sql("
        INSERT INTO accounts (id) VALUES (2);
        INSERT INTO chats (account_id,id,ref,type,title,last_synced_message_id) VALUES
        (1,41,'a','private',NULL,0),(2,41,'b','private','Beta',0),
        (1,-44,'x','channel','Group',0),(2,-44,'y','channel','Other',0);
        UPDATE chats SET first_name='Test',last_name='User' WHERE ref='a';
        INSERT INTO messages (account_id,chat_id,id,date,is_outgoing,is_pinned,is_deleted,deleted_at,text) VALUES
        (1,41,1,'2025-01-01',0,0,1,'2025-02-01 12:00:00.000000','a1'),
        (2,41,1,'2025-01-01',0,0,1,'2025-02-01 12:00:00','b1'),
        (2,41,2,'2025-01-01',0,0,1,'2025-02-01 12:00:00','b2'),
        (1,-44,1,'2025-01-01',0,0,1,'2025-02-01 12:00:00','x1'),
        (2,-44,1,'2025-01-01',0,0,1,'2025-02-01 12:00:01','y1'),
        (2,-44,2,'2025-01-01',0,0,1,'2025-02-01 12:00:00','y2');
        INSERT INTO message_versions (account_id,chat_id,message_id,text,date,captured_at,change_hash) VALUES
        (1,-44,1,'old','2025-01-01','2025-02-01 12:00:00','a'),
        (2,-44,1,'old','2025-01-01','2025-02-01 12:00:01','b'),
        (2,-44,1,'older','2025-01-01','2025-02-01 12:00:00','c');
        INSERT INTO media (account_id,chat_id,message_id,id,type,file_name,content_hash,file_size,downloaded) VALUES
        (1,41,1,'i','audio','same','hash',1048576,1),
        (1,-44,1,'j','audio','same','hash',2097152,1),
        (2,41,1,'i','audio','same','hash',4194304,1),
        (2,-44,1,'j','audio','same','hash',4194304,1),
        (1,41,1,'k','photo',NULL,NULL,1048576,1),
        (1,NULL,NULL,'l','photo',NULL,NULL,1048576,1);
        INSERT INTO media_versions (account_id,chat_id,message_id,media_id,downloaded,date,captured_at)
        VALUES (1,41,1,'previous',1,'2025-01-01','2025-02-01');
        INSERT INTO media_transcripts (account_id,media_id,text,language,status,requested_at,created_at,completed_at) VALUES
        (1,'previous','kept','en','done','2025-01-01','2025-01-01','2025-02-01 12:00:00'),
        (1,'j','spoken','en','done','2025-01-01','2025-01-01','2025-02-01 12:00:00'),
        (2,'j','spoken','en','done','2025-01-01','2025-01-01','2025-02-01 12:00:01');
        INSERT INTO reaction_history (account_id,chat_id,message_id,emoji,count,previous_count,observed_at) VALUES
        (1,-44,1,'+',1,3,'2025-02-01 12:00:00'),
        (2,-44,1,'+',1,3,'2025-02-01 12:00:01'),
        (2,-44,1,'+',1,3,'2025-02-01 11:00:00'),
        (1,-44,1,'+',4,3,'2025-02-01 12:00:02');
    ").execute(pool(&db)).await.unwrap();
    db
}

fn viewer() -> Principal {
    Principal {
        username: "sample".into(),
        role: "viewer".into(),
        scope: ChatScope::from_columns([], None, None, false),
        no_download: false,
    }
}

fn admin() -> Principal {
    Principal {
        role: "master".into(),
        ..viewer()
    }
}

fn app(db: &Database) -> Router {
    let mut cfg = Config::load(|_| None);
    cfg.storage = PathBuf::new();
    routes(db.clone(), cfg)
}

async fn call(
    app: &Router,
    path: &str,
    principal: Option<Principal>,
    headers: &[(&str, &str)],
    status: u16,
) -> Value {
    let mut req = Request::builder()
        .uri(path)
        .method(if path == "/api/stats/refresh" {
            "POST"
        } else {
            "GET"
        });
    if let Some(p) = principal {
        req = req.extension(p);
    }
    for &(key, val) in headers {
        req = req.header(key, val);
    }
    let response = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), status, "{path}");
    if status == 200 && (path == "/api/status" || path.starts_with("/api/changes")) {
        assert_eq!(
            response.headers()[header::CACHE_CONTROL],
            "private, no-store"
        );
    }
    serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap()
}

async fn get(app: &Router, path: &str, p: Principal) -> Value {
    call(app, path, Some(p), &[], 200).await
}

#[tokio::test]
async fn totals_are_scoped_by_pair_and_distinct_blob() {
    let db = setup().await;
    let app = app(&db);
    let refresh = get(&app, "/api/stats/refresh", admin()).await;
    assert_eq!(
        refresh,
        json!({"chats":4,"messages":6,"media_files":6,"total_size_mb":13.0,"timezone":"Europe/Madrid"})
    );
    let global = get(&app, "/api/stats", viewer()).await;
    assert!(global["stats_calculated_at"].is_string());
    assert_eq!(global["messages"], 6);
    assert!(!global.to_string().contains("per_account"));
    let mut p = viewer();
    p.scope = ChatScope::from_columns([], Some("[1]"), None, false);
    let stats = get(&app, "/api/stats", p.clone()).await;
    assert_eq!(stats["chats"], 2);
    assert_eq!(stats["messages"], 2);
    assert_eq!(stats["media_files"], 3);
    assert_eq!(stats["total_size_mb"], 3.0);
    p.scope = ChatScope::from_columns([41], Some("[2]"), Some(r#"["a","b","y"]"#), false);
    let stats = get(&app, "/api/stats", p.clone()).await;
    assert_eq!(stats["chats"], 1);
    assert_eq!(stats["messages"], 2);
    assert_eq!(stats["media_files"], 1);
    assert_eq!(stats["total_size_mb"], 4.0);
    p.scope = ChatScope::from_columns([], None, Some("bad"), false);
    let stats = get(&app, "/api/stats", p).await;
    assert_eq!(stats["messages"], 0);
    assert_eq!(stats["media_files"], 0);
    assert_eq!(stats["total_size_mb"], 0.0);
}

// #1003: a scoped viewer sees every visible chat in Statistics, empty ones
// included, as the chat list and the unrestricted total count them.
#[tokio::test]
async fn a_scoped_total_counts_visible_chats_without_messages() {
    let db = setup().await;
    sqlx::raw_sql(
        "INSERT INTO chats (account_id,id,ref,type,title,last_synced_message_id) VALUES
        (1,51,'c1','private','Test User',0),(1,52,'c2','private','Test User',0),
        (1,53,'c3','private','Test User',0),(1,54,'c4','private','Test User',0),
        (1,55,'c5','private','Test User',0),(1,56,'c6','private','Test User',0),
        (1,57,'c7','private','Test User',0),(1,58,'c8','private','Test User',0);
        INSERT INTO messages (account_id,chat_id,id,date,is_outgoing,is_pinned,is_deleted,text) VALUES
        (1,51,1,'2025-01-01',0,0,0,'hello'),(1,52,1,'2025-01-01',0,0,0,'hello'),
        (1,53,1,'2025-01-01',0,0,0,'hello'),(1,54,1,'2025-01-01',0,0,0,'hello'),
        (1,55,1,'2025-01-01',0,0,0,'hello');",
    )
    .execute(pool(&db))
    .await
    .unwrap();
    let app = app(&db);
    // Unrestricted: every chat row, empty ones included.
    assert_eq!(get(&app, "/api/stats/refresh", admin()).await["chats"], 12);
    let mut p = viewer();
    p.scope = ChatScope::from_columns([], Some("[1]"), None, false);
    let stats = get(&app, "/api/stats", p).await;
    // Account 1 sees a, x and c1 to c8: 10 chats, 7 of them with a message.
    assert_eq!(stats["chats"], 10);
    assert_eq!(stats["messages"], 7);
}

#[tokio::test]
async fn lowercase_utc_is_published_as_a_calendar_timezone() {
    let db = setup().await;
    let mut config = Config::load(|key| (key == "VIEWER_TIMEZONE").then(|| "utc".to_owned()));
    config.storage = PathBuf::new();
    let app = routes(db, config);
    assert_eq!(
        get(&app, "/api/stats/refresh", admin()).await["timezone"],
        "UTC"
    );
    assert_eq!(get(&app, "/api/stats", viewer()).await["timezone"], "UTC");
}

#[tokio::test]
async fn mixed_precision_change_cursor_terminates_after_the_last_tie() {
    let db = setup().await;
    sqlx::raw_sql(
        "UPDATE messages SET deleted_at='2025-02-01 12:00:00.1'
         WHERE account_id=2 AND chat_id=41 AND id=2;
         UPDATE messages SET deleted_at='2025-02-01 12:00:00.100000'
         WHERE account_id=2 AND chat_id=41 AND id=1;
         INSERT INTO message_versions(account_id,chat_id,message_id,date,captured_at,text,change_hash)
         VALUES(2,41,1,'2025-01-01','2025-02-01 12:00:00','previous','legacy')"
    ).execute(pool(&db)).await.unwrap();
    let app = app(&db);
    let base = "/api/changes?chat_ref=b&limit=1";
    let mut path = base.to_owned();
    for (kind, id) in [("deleted", 2), ("deleted", 1), ("edited", 1)] {
        let page = get(&app, &path, viewer()).await;
        assert_eq!(page["changes"][0]["kind"], kind);
        assert_eq!(page["changes"][0]["message_id"], id);
        path = format!("{base}&cursor={}", page["next_cursor"].as_str().unwrap());
    }
    let end = get(&app, &path, viewer()).await;
    assert_eq!(
        end,
        json!({"changes":[],"next_cursor":null,"next_before":null})
    );
}

// On SQLite the newest page of a change stream reads the stream's event
// index in order and stops, instead of sorting every row in a temporary
// B-tree. The query must apply the indexed expression to the base column.
// The transcript stream is left out: it orders by the owning message's chat
// and message id, which come from the join with media and media_versions, so
// no single index gives its order. 9.x sorts that stream the same way
// (telegram_archive/db/adapter.py:4464).
#[tokio::test]
async fn sqlite_change_streams_read_their_event_index_in_order() {
    let db = setup().await;
    for (kind, index) in [
        (cursor::Kind::Edited, "ix_message_versions_event_at"),
        (cursor::Kind::Reaction, "ix_reaction_history_event_at"),
        (cursor::Kind::Deleted, "ix_messages_deleted_event_at"),
    ] {
        let sql = format!(
            "EXPLAIN QUERY PLAN {}",
            changes::stream_sql(&db, kind, false, false)
        );
        let mut query = sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(sql));
        for _ in 0..12 {
            query = query.bind(None::<String>);
        }
        let plan: Vec<String> = query
            .bind(1_i64)
            .fetch_all(pool(&db))
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.3)
            .collect();
        assert!(plan.iter().any(|step| step.contains(index)), "{plan:#?}");
        assert!(
            !plan.iter().any(|step| step.contains("TEMP B-TREE")),
            "{plan:#?}"
        );
    }
}

// The transcript stream finds each done transcript's owner by primary key
// in media or media_versions, as 9.x does, instead of reading every media
// row to index their union. It still sorts its rows, as 9.x does.
#[tokio::test]
async fn sqlite_transcript_stream_looks_owners_up_by_key() {
    let db = setup().await;
    let sql = format!(
        "EXPLAIN QUERY PLAN {}",
        changes::stream_sql(&db, cursor::Kind::Transcript, false, false)
    );
    let mut query = sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(sql));
    for _ in 0..12 {
        query = query.bind(None::<String>);
    }
    let plan: Vec<String> = query
        .bind(1_i64)
        .fetch_all(pool(&db))
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.3)
        .collect();
    for table in ["media", "media_versions"] {
        assert!(
            plan.iter().any(|step| step
                .starts_with(&format!("SEARCH o USING INDEX sqlite_autoindex_{table}_1"))),
            "{plan:#?}"
        );
    }
    assert!(
        !plan
            .iter()
            .any(|step| step.starts_with("SCAN media") || step.contains("AUTOMATIC")),
        "{plan:#?}"
    );
    // The duplicate check finds a lower copy from the message, as 9.x does,
    // not by reading every done transcript for each row.
    for step in [
        "SEARCH o USING INDEX idx_media_message (message_id=? AND chat_id=?)",
        "SEARCH t USING INDEX ix_media_transcripts_account_media (account_id=? AND media_id=?)",
    ] {
        assert!(plan.iter().any(|s| s == step), "{step} {plan:#?}");
    }
    assert_eq!(
        plan.iter()
            .filter(|s| s.contains("ix_media_transcripts_status"))
            .count(),
        2,
        "{plan:#?}"
    );
}

// A deep page bounds the same index at the cursor, so SQLite seeks to it
// instead of reading every newer event first.
#[tokio::test]
async fn sqlite_change_streams_seek_their_event_index_to_the_cursor() {
    let db = setup().await;
    for (kind, index) in [
        (cursor::Kind::Edited, "ix_message_versions_event_at"),
        (cursor::Kind::Reaction, "ix_reaction_history_event_at"),
        (cursor::Kind::Deleted, "ix_messages_deleted_event_at"),
    ] {
        let sql = format!(
            "EXPLAIN QUERY PLAN {}",
            changes::stream_sql(&db, kind, true, false)
        );
        let mut query = sqlx::query_as::<_, (i64, i64, i64, String)>(sqlx::AssertSqlSafe(sql));
        for _ in 0..7 {
            query = query.bind(None::<String>);
        }
        let plan: Vec<String> = query
            .bind("2024-01-02 00:00:10.000000")
            .bind(0_i64)
            .bind(1_i64)
            .bind(0_i64)
            .bind(0_i64)
            .bind(1_i64)
            .fetch_all(pool(&db))
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.3)
            .collect();
        eprintln!("{index} {plan:#?}");
        assert!(
            plan.iter().any(|step| step.starts_with("SEARCH")
                && step.contains(index)
                && step.contains("<?")),
            "{plan:#?}"
        );
        assert!(
            !plan.iter().any(|step| step.contains("TEMP B-TREE")),
            "{plan:#?}"
        );
    }
}

#[tokio::test]
async fn feed_walk_survives_restart_ties_and_duplicate_copies() {
    let db = setup().await;
    let mut path = "/api/changes?limit=1&reactions=true".to_owned();
    let mut rows = vec![];
    for _ in 0..13 {
        let result = get(&app(&db), &path, viewer()).await;
        if result["next_cursor"].is_null() {
            assert_eq!(
                result,
                json!({"changes":[],"next_cursor":null,"next_before":null})
            );
            break;
        }
        let row = &result["changes"][0];
        assert_eq!(result["next_cursor"], row["cursor"]);
        assert_eq!(result["next_before"], row["date"]);
        assert!(row.get("chat_id").is_none());
        assert!(row["chat"].get("account_id").is_none());
        path = format!(
            "/api/changes?limit=1&reactions=true&cursor={}",
            row["cursor"].as_str().unwrap()
        );
        rows.push(row.clone());
    }
    let kinds: Vec<_> = rows.iter().map(|v| v["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "deleted",
            "deleted",
            "deleted",
            "deleted",
            "deleted",
            "edited",
            "edited",
            "transcript",
            "transcript",
            "reaction",
            "reaction"
        ]
    );
    let texts: Vec<_> = rows[..5]
        .iter()
        .map(|v| v["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["b2", "b1", "y2", "a1", "x1"]);
    assert_eq!(rows[3]["chat"]["title"], "Test User");
    assert_eq!(rows[5]["old_text"], "older");
    assert_eq!(rows[5]["new_text"], "y1");
    assert_eq!(rows[7]["text"], "spoken");
    assert_eq!(rows[8]["text"], "kept");
    assert_eq!(rows[9]["count"], 2);
    assert_eq!(rows[10]["chat"]["ref"], "y");
}

#[tokio::test]
async fn feed_filters_apply_to_both_copies_and_every_page() {
    let db = setup().await;
    let app = app(&db);
    let first = get(&app, "/api/changes?limit=1", viewer()).await;
    let cursor = first["next_cursor"].as_str().unwrap();
    let mut p = viewer();
    p.scope = ChatScope::from_columns([-44], Some("[2]"), Some(r#"["y","x","b"]"#), false);
    let filtered = get(&app, &format!("/api/changes?cursor={cursor}"), p.clone()).await;
    let rows = filtered["changes"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|r| r["chat"]["ref"] == "y"));
    let scoped = get(&app, "/api/changes?chat_ref=y&reactions=on", p.clone()).await;
    let rows = scoped["changes"].as_array().unwrap();
    assert_eq!(rows.len(), 7);
    assert!(rows.iter().all(|r| r["chat"]["ref"] == "y"));
    for name in ["x", "b", "missing", ""] {
        assert_eq!(
            call(
                &app,
                &format!("/api/changes?chat_ref={name}"),
                Some(p.clone()),
                &[],
                404
            )
            .await,
            json!({"detail":"Chat not found"})
        );
    }
    let shared = get(&app, "/api/changes?chat_ref=y", viewer()).await;
    assert_eq!(shared["changes"].as_array().unwrap().len(), 5);
    assert_eq!(shared["changes"][1]["chat"]["ref"], "x");
    let private = get(
        &app,
        "/api/changes?chat_ref=a",
        Principal {
            no_download: true,
            ..viewer()
        },
    )
    .await;
    assert_eq!(private["changes"].as_array().unwrap().len(), 1);
    assert_eq!(private["changes"][0]["text"], "a1");
    let denied = Principal {
        scope: ChatScope::from_columns([], None, None, true),
        ..viewer()
    };
    let empty = get(&app, "/api/changes?reactions=true", denied).await;
    assert_eq!(empty["changes"], json!([]));
}

/// The forms and answers of 9.16.0, see ta-db/src/iso.rs.
#[tokio::test]
async fn changes_accept_every_date_form_of_9x() {
    let db = setup().await;
    let app = app(&db);
    for line in include_str!("../../ta-db/tests/iso_forms.tsv").lines() {
        let (form, expected) = line.rsplit_once('\t').unwrap();
        if form.is_empty() {
            continue; // An empty value means no bound.
        }
        let form: String = form.bytes().map(|b| format!("%{b:02X}")).collect();
        let status = if expected == "refused" { 400 } else { 200 };
        for name in ["since", "before"] {
            let path = format!("/api/changes?limit=1&{name}={form}");
            call(&app, &path, Some(viewer()), &[], status).await;
        }
    }
}

#[tokio::test]
async fn window_bounds_and_invalid_inputs() {
    let db = setup().await;
    let app = app(&db);
    let result = get(
        &app,
        "/api/changes?since=2025-02-01T14:00:01%2B02:00&before=2025-02-02",
        viewer(),
    )
    .await;
    let rows = result["changes"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|r| r["chat"]["ref"] == "y"));
    let older = get(&app, "/api/changes?before=2025-02-01T12:00:00Z", viewer()).await;
    assert_eq!(older["changes"], json!([]));
    let token = rows[0]["cursor"].as_str().unwrap();
    let tampered = format!(
        "cursor={}{}",
        if token.starts_with('A') { "B" } else { "A" },
        &token[1..]
    );
    for query in [
        "since=bad",
        "before=2025-02-30",
        "cursor=",
        "cursor=bad",
        &tampered,
    ] {
        let body = call(
            &app,
            &format!("/api/changes?{query}"),
            Some(viewer()),
            &[],
            400,
        )
        .await;
        assert!(body["detail"].as_str().unwrap().starts_with("Invalid "));
    }
    for query in ["limit=0", "limit=201", "limit=a", "reactions=unknown"] {
        let body = call(
            &app,
            &format!("/api/changes?{query}"),
            Some(viewer()),
            &[],
            422,
        )
        .await;
        assert_eq!(body["detail"][0]["loc"][0], "query");
    }
    let over = call(&app, "/api/changes?limit=201", Some(viewer()), &[], 422).await;
    assert_eq!(over["detail"][0]["input"], "201");
    assert_eq!(over["detail"][0]["ctx"], json!({"le": 200}));
    let under = call(&app, "/api/changes?limit=0", Some(viewer()), &[], 422).await;
    assert_eq!(under["detail"][0]["input"], "0");
    assert_eq!(under["detail"][0]["ctx"], json!({"ge": 1}));
    let bad_int = call(&app, "/api/changes?limit=a", Some(viewer()), &[], 422).await;
    assert_eq!(
        bad_int["detail"][0]["msg"],
        "Input should be a valid integer, unable to parse string as an integer"
    );
    assert_eq!(bad_int["detail"][0]["input"], "a");
}

#[tokio::test]
async fn legacy_missing_and_malformed_maps_do_not_expose_archive_totals() {
    let db = setup().await;
    let app = app(&db);
    let p = Principal {
        scope: ChatScope::from_columns([], None, Some(r#"["a"]"#), false),
        ..viewer()
    };
    for blob in [
        "bad",
        r#"{"messages":99,"chats":8,"media_files":90,"per_chat_message_counts":{"41":9}}"#,
        r#"{"messages":99,"per_account_chat_message_counts":{"41":99,"1:41":true,"2:41":10},"per_account_chat_media_counts":{}}"#,
    ] {
        sqlx::query("INSERT OR REPLACE INTO metadata VALUES ('cached_stats',$1)")
            .bind(blob)
            .execute(pool(&db))
            .await
            .unwrap();
        let stats = get(&app, "/api/stats", p.clone()).await;
        // Its own visible chat, as the chat list shows it (#1003), never the
        // archive-wide 8 in the blob.
        assert_eq!(stats["chats"], 1);
        assert_eq!(stats["messages"], 0);
        assert!(stats.get("media_files").is_none() && stats.get("total_size_mb").is_none());
        let global = get(&app, "/api/stats", viewer()).await;
        assert!(!global.to_string().contains("message_counts"));
    }
}

#[tokio::test]
async fn storage_walk_caps_scoped_bytes_and_skips_links() {
    let db = setup().await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::File::create(&file)
        .unwrap()
        .set_len(524288)
        .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&file, dir.path().join("copy")).unwrap();
    let totals = calculate_and_store_statistics(&db, Some(dir.path().to_owned()))
        .await
        .unwrap();
    assert_eq!(totals["total_size_mb"], 0.5);
    let stats = get(
        &app(&db),
        "/api/stats",
        Principal {
            scope: ChatScope::from_columns([], Some("[2]"), None, false),
            ..viewer()
        },
    )
    .await;
    assert_eq!(stats["total_size_mb"], 0.5);
}

/// The viewer's own open connections keep files beside the database. They are
/// not part of the figure, and what they hold is.
#[tokio::test]
async fn storage_counts_the_sqlite_file_as_it_is_when_closed() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("telegram_backup.db");
    let db = Database::connect(&format!("sqlite:///{}", file.display()))
        .await
        .unwrap();
    db.migrate().await.unwrap();
    sqlx::raw_sql("CREATE TABLE filler (x); INSERT INTO filler VALUES (zeroblob(3000000))")
        .execute(pool(&db))
        .await
        .unwrap();
    let wal = dir.path().join("telegram_backup.db-wal");
    assert!(wal.metadata().unwrap().len() > 3_000_000);
    let mut shown = Vec::new();
    for _ in 0..2 {
        let stats = calculate_and_store_statistics(&db, Some(dir.path().to_owned()))
            .await
            .unwrap();
        shown.push(stats["total_size_mb"].as_f64().unwrap());
    }
    db.close().await;
    assert!(!wal.exists());
    let closed = file.metadata().unwrap().len() as f64 / 1048576.0;
    // The figure itself is stored after the count.
    assert!(
        shown.iter().all(|n| (n - closed).abs() < 0.05),
        "{shown:?} MB, file {closed}"
    );
}

// Only a numeric cached archive total caps the scoped size. A
// missing or malformed total reports the scoped size as measured; a real
// zero still caps it.
#[tokio::test]
async fn scoped_size_is_capped_only_by_a_numeric_archive_total() {
    let db = setup().await;
    let dir = tempfile::tempdir().unwrap();
    calculate_and_store_statistics(&db, Some(dir.path().to_owned()))
        .await
        .unwrap();
    let blob: String = sqlx::query_scalar("SELECT value FROM metadata WHERE key='cached_stats'")
        .fetch_one(pool(&db))
        .await
        .unwrap();
    let blob: Value = serde_json::from_str(&blob).unwrap();
    let app = app(&db);
    let p = Principal {
        scope: ChatScope::from_columns([], Some("[2]"), None, false),
        ..viewer()
    };
    let size = |total: Option<Value>| {
        let mut blob = blob.clone();
        match total {
            Some(v) => blob["total_size_mb"] = v,
            None => {
                blob.as_object_mut().unwrap().remove("total_size_mb");
            }
        }
        let (db, app, p) = (db.clone(), app.clone(), p.clone());
        async move {
            sqlx::query("INSERT OR REPLACE INTO metadata VALUES ('cached_stats',$1)")
                .bind(blob.to_string())
                .execute(pool(&db))
                .await
                .unwrap();
            get(&app, "/api/stats", p).await["total_size_mb"].clone()
        }
    };
    let measured = size(Some(json!(1e9))).await;
    assert!(measured.as_f64().unwrap() > 0.0, "{measured}");
    assert_eq!(size(Some(json!("n/a"))).await, measured);
    assert_eq!(size(Some(json!(true))).await, measured);
    assert_eq!(size(None).await, measured);
    assert_eq!(size(Some(json!(0))).await, json!(0.0));
}

// A native listener stores its deletion limiter as `listener:deletion:` rows.
// Status loads every `listener%` row but reads only its own keys, and 9.x
// reads each key by name (telegram_archive/status.py:79-83), so neither
// reports anything from a limiter row.
#[tokio::test]
async fn deletion_limiter_rows_leave_listener_status_alone() {
    let db = setup().await;
    sqlx::query(
        "INSERT INTO metadata (key,value) VALUES
        ('listener_active_since','2024-01-01'),('listener_heartbeat','2024-01-02'),
        ('listener_deletions_blocked','3'),('listener_last_rate_limit','2024-01-01')",
    )
    .execute(pool(&db))
    .await
    .unwrap();
    let Ok(signals) = status::signals(&db).await else {
        panic!("status read failed");
    };
    let before = serde_json::to_value(signals.listeners).unwrap();
    sqlx::query("INSERT INTO metadata (key,value) VALUES
        ('listener:deletion:1:41','{\"blocked_at\":\"2024-01-03T00:00:00.000000Z\",\"charges\":[[1,\"2024-01-03T00:00:00.000000Z\",true]]}'),
        ('listener:deletion:2:-44','{\"blocked_at\":null,\"charges\":[]}')")
        .execute(pool(&db)).await.unwrap();
    let Ok(signals) = status::signals(&db).await else {
        panic!("status read failed");
    };
    assert_eq!(serde_json::to_value(signals.listeners).unwrap(), before);
}

#[tokio::test]
async fn master_only_status_and_refresh_include_viewer_only_guard() {
    let db = setup().await;
    let app = app(&db);
    for path in [
        "/api/status",
        "/api/stats/refresh",
        "/api/stats",
        "/api/changes",
    ] {
        call(&app, path, None, &[], 401).await;
    }
    for path in ["/api/status", "/api/stats/refresh"] {
        let denied = call(&app, path, Some(viewer()), &[], 403).await;
        assert_eq!(denied, json!({"detail":"Admin access required"}));
        call(&app, path, Some(admin()), &[("X-Viewer-Only", "TrUe")], 403).await;
    }
    sqlx::query("INSERT INTO metadata (key,value) VALUES
        ('backup_in_progress','1'),('last_backup_time','2025-01-01'),
        ('listener_active_since','2024-01-01'),('listener_heartbeat','2024-01-02'),
        ('listener_active_since_account_2','2025-01-02'),('listener_heartbeat_account_2',$1),
        ('listener_deletions_blocked','bad'),('listener_deletions_blocked_account_2','12'),
        ('listener_last_update_account_2','2025-01-05'),('listener_last_rate_limit_account_2','2025-01-04')")
        .bind(Utc::now().to_rfc3339()).execute(pool(&db)).await.unwrap();
    sqlx::query("INSERT INTO media (id,type,downloaded,download_attempts,skip_reason) VALUES
        ('wait','photo',0,4,NULL),('stop','photo',0,5,NULL),('omit','photo',0,8,'limit'),('meta','poll',0,0,NULL)")
        .execute(pool(&db)).await.unwrap();
    let status = get(&app, "/api/status", admin()).await;
    assert_eq!(
        status["media"],
        json!({"downloaded":6,"pending":1,"exhausted":1,"skipped":1})
    );
    assert_eq!(
        status["backup"],
        json!({"in_progress":true,"last_run":"2025-01-01"})
    );
    assert_eq!(
        status["database"],
        json!({"backend":"sqlite","size_bytes":null})
    );
    assert_eq!(status["listeners"][0]["active"], false);
    assert_eq!(status["listeners"][0]["deletions_blocked"], Value::Null);
    assert_eq!(
        status["listeners"][1],
        json!({"account_id":2,"active":true,"active_since":"2025-01-02",
        "last_update_at":"2025-01-05","deletions_blocked":12,"last_rate_limit_at":"2025-01-04"})
    );
    let stats = get(&app, "/api/stats", viewer()).await;
    assert_eq!(stats["listener_active_since"], "2025-01-02");
    assert_eq!(stats["last_backup_time_source"], "metadata");
    assert_eq!(stats["backup_in_progress"], true);
    assert_eq!(stats["stats_calculated_at"], Value::Null);
    assert_eq!(stats["enable_notifications"], true);
    assert_eq!(stats["push_enabled"], false);
}

#[tokio::test]
async fn notifications_require_a_current_cookie_when_password_auth_is_on() {
    let db = setup().await;
    let path = "/api/notifications/settings";
    let public = call(&app(&db), path, None, &[], 200).await;
    assert_eq!(
        public,
        json!({"enabled":true,"mode":"basic","websocket_url":"/ws/updates"})
    );
    let config = Config::load(|key| {
        Some(
            match key {
                "VIEWER_USERNAME" | "VIEWER_PASSWORD" => "synthetic",
                "PUSH_NOTIFICATIONS" => "off",
                "ENABLE_NOTIFICATIONS" => "yes",
                _ => return None,
            }
            .into(),
        )
    });
    let app = routes(db.clone(), config);
    sqlx::raw_sql("INSERT INTO viewer_accounts (username,password_hash,salt) VALUES ('sample','x','x'),('disabled','x','x');
        UPDATE viewer_accounts SET is_active=0 WHERE username='disabled';
        INSERT INTO viewer_tokens (id,token_hash,token_salt,created_by,allowed_chat_ids,is_revoked) VALUES (1,'x','x','sample','[]',0),(2,'y','x','sample','[]',1);")
        .execute(pool(&db)).await.unwrap();
    sqlx::query(
        "INSERT INTO viewer_sessions (token,username,role,source_token_id,created_at,last_accessed) VALUES
        ($3,'sample','viewer',NULL,$1,$1),($4,'sample','viewer',NULL,0,$1),($5,'past','master',NULL,$1,$1),
        ($6,'disabled','viewer',NULL,$1,$1),($7,'token:a','token',1,$1,$1),($8,'token:b','token',2,$1,$1),
        ($9,'sample','viewer',NULL,$2,$1)",
    )
    .bind(Utc::now().timestamp() as f64)
    .bind(Utc::now().timestamp() as f64 + 3600.0)
    .bind(ta_scope::viewer_session_id("fresh"))
    .bind(ta_scope::viewer_session_id("stale"))
    .bind(ta_scope::viewer_session_id("old"))
    .bind(ta_scope::viewer_session_id("off"))
    .bind(ta_scope::viewer_session_id("live"))
    .bind(ta_scope::viewer_session_id("revoked"))
    .bind(ta_scope::viewer_session_id("future"))
    .execute(pool(&db))
    .await
    .unwrap();
    // a disabled account, a revoked token and a future timestamp
    // are not a current session, as in the access middleware.
    for cookie in [
        "",
        "viewer_auth=missing",
        "viewer_auth=stale",
        "viewer_auth=old",
        "viewer_auth=off",
        "viewer_auth=revoked",
        "viewer_auth=future",
    ] {
        let body = call(&app, path, Some(admin()), &[("cookie", cookie)], 200).await;
        assert_eq!(body, json!({"enabled":false,"reason":"Not authenticated"}));
    }
    let body = call(
        &app,
        path,
        None,
        &[("cookie", "other=a; viewer_auth=fresh")],
        200,
    )
    .await;
    assert_eq!(
        body,
        json!({"enabled":true,"mode":"off","websocket_url":"/ws/updates"})
    );
    let body = call(&app, path, None, &[("cookie", "viewer_auth=live")], 200).await;
    assert_eq!(body["enabled"], true);
    // The cookie is read with the access layer's rule: quotes removed.
    let body = call(
        &app,
        path,
        None,
        &[("cookie", "viewer_auth=\"fresh\"")],
        200,
    )
    .await;
    assert_eq!(body["enabled"], true);
}

#[tokio::test]
async fn closed_database_returns_sanitized_service_errors() {
    let db = setup().await;
    let app = app(&db);
    db.close().await;
    for path in [
        "/api/status",
        "/api/stats/refresh",
        "/api/stats",
        "/api/changes",
    ] {
        let body = call(&app, path, Some(admin()), &[], 503).await;
        assert_eq!(body, json!({"detail":"Database temporarily unavailable"}));
    }
}

#[tokio::test]
async fn accepts_existing_v1_cursor_only_with_its_database_key() {
    use base64::{Engine, engine::general_purpose::URL_SAFE};

    // Independently sealed AES-256-GCM fixture. Nonce [7;12], key [42;32],
    // payload ["2025-02-01T12:00:00.000000", "deleted", [2, 41, 1]].
    let path = concat!(
        "/api/changes?limit=1&cursor=",
        "BwcHBwcHBwcHBwcHZN3NlWehCAHLZ0CR3s2FAQq2V0OuE1AFmgqyp34QIjCayZh-Crjq3dyvqmjmJ9LwX6KYBLjswmdA22N9KOiOA-ILOuGH"
    );
    let db = setup().await;
    call(&app(&db), path, Some(viewer()), &[], 400).await;
    sqlx::query("UPDATE metadata SET value=$1 WHERE key='changes_cursor_key'")
        .bind(URL_SAFE.encode([42; 32]))
        .execute(pool(&db))
        .await
        .unwrap();
    let page = get(&app(&db), path, viewer()).await;
    assert_eq!(page["changes"][0]["text"], "y2");
}

#[tokio::test]
async fn byte_cache_is_scoped_and_manual_refresh_invalidates_it() {
    let db = setup().await;
    let app = app(&db);
    get(&app, "/api/stats/refresh", admin()).await;
    let p = Principal {
        scope: ChatScope::from_columns([], None, Some(r#"["b"]"#), false),
        ..viewer()
    };
    let size = |stats: Value| stats["total_size_mb"].as_f64().unwrap();
    assert_eq!(size(get(&app, "/api/stats", p.clone()).await), 4.0);
    sqlx::query("UPDATE media SET file_size=1048576 WHERE account_id=2 AND chat_id=41")
        .execute(pool(&db))
        .await
        .unwrap();
    assert_eq!(size(get(&app, "/api/stats", p.clone()).await), 4.0);
    get(&app, "/api/stats/refresh", admin()).await;
    assert_eq!(size(get(&app, "/api/stats", p).await), 1.0);
}

// F035: a calculation marker left without its cache does not skip the
// first calculation.
#[tokio::test]
async fn initialize_rebuilds_a_cache_missing_behind_its_marker() {
    let db = setup().await;
    sqlx::query(
        "INSERT INTO metadata (key,value) VALUES ('stats_calculated_at','2025-01-01T00:00:00')",
    )
    .execute(pool(&db))
    .await
    .unwrap();
    initialize(&db, PathBuf::new()).await.unwrap();
    assert_eq!(get(&app(&db), "/api/stats", viewer()).await["messages"], 6);
}

// F036: the calculation time is read with the counts it describes, while a
// refresh keeps publishing new pairs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stats_timestamp_belongs_to_its_payload() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let db = setup().await;
    let app = app(&db);
    get(&app, "/api/stats/refresh", admin()).await;
    const PUBLISH: &str = "UPDATE metadata SET value=CASE key
        WHEN 'cached_stats' THEN json_object('messages',$1) ELSE 'run-' || $1 END
        WHERE key IN ('cached_stats','stats_calculated_at')";
    sqlx::query(PUBLISH)
        .bind(0)
        .execute(pool(&db))
        .await
        .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let writer = tokio::spawn({
        let (db, stop) = (db.clone(), stop.clone());
        async move {
            let mut run = 1;
            while !stop.load(Ordering::Relaxed) {
                sqlx::query(PUBLISH)
                    .bind(run)
                    .execute(pool(&db))
                    .await
                    .unwrap();
                run += 1;
                tokio::task::yield_now().await;
            }
        }
    });
    for _ in 0..300 {
        let stats = get(&app, "/api/stats", viewer()).await;
        assert_eq!(
            stats["stats_calculated_at"],
            format!("run-{}", stats["messages"]),
        );
    }
    stop.store(true, Ordering::Relaxed);
    writer.await.unwrap();
}

// F037: a scoped byte read that started before a refresh cannot store its
// older total after the refresh cleared the cache.
#[tokio::test]
async fn a_read_from_before_a_refresh_does_not_refill_the_byte_cache() {
    let db = setup().await;
    let mut config = Config::load(|_| None);
    config.storage = PathBuf::new();
    let state: Shared = Arc::new(Viewer {
        db: db.clone(),
        config,
        bytes: Default::default(),
        cursor_key: Default::default(),
    });
    // Hold the only connection, so the read waits after it noted the cache
    // generation and before its query runs.
    let held = pool(&db).acquire().await.unwrap();
    let noted = Arc::new(tokio::sync::Notify::new());
    state.bytes.lock().await.noted = Some(noted.clone());
    let reader = tokio::spawn({
        let state = state.clone();
        async move { stats::visible_bytes(&state, vec![(2, 41)]).await.ok() }
    });
    // The read has noted the generation; the held connection keeps its query
    // from running until the refresh below.
    noted.notified().await;
    state.bytes.lock().await.clear();
    drop(held);
    assert!(reader.await.unwrap().is_some());
    assert!(state.bytes.lock().await.entries.is_empty());
}

#[test]
fn statistics_follow_local_calendar_days_across_clock_changes() {
    let config = ta_config::Config::from_map([
        ("STATS_CALCULATION_HOUR", "7"),
        ("VIEWER_TIMEZONE", "Europe/Madrid"),
    ])
    .unwrap();
    for (at, hours) in [
        ("2026-03-28T06:00:00Z", 23),
        ("2026-10-24T05:00:00Z", 25),
        ("2026-07-01T05:00:00Z", 24),
    ] {
        let wait = until_next_calculation(&config.viewer, at.parse().unwrap());
        assert_eq!(wait.as_secs(), hours * 3600);
    }
}

#[tokio::test]
async fn changes_query_validation_matches_9x_table() {
    let db = setup().await;
    let app = app(&db);
    // (query, expected_status, expected_errors_len, expected_first_type, expected_ctx_key)
    type Case<'a> = (&'a str, u16, usize, Option<&'a str>, Option<&'a str>);
    let cases: &[Case<'_>] = &[
        ("", 200, 0, None, None),
        ("limit=1", 200, 0, None, None),
        ("limit=200", 200, 0, None, None),
        ("limit=2.0", 200, 0, None, None),
        ("limit=1_0", 200, 0, None, None),
        ("reactions=true", 200, 0, None, None),
        ("reactions=false", 200, 0, None, None),
        ("reactions=1", 200, 0, None, None),
        ("reactions=0", 200, 0, None, None),
        ("reactions=yes", 200, 0, None, None),
        ("reactions=no", 200, 0, None, None),
        ("limit=0", 422, 1, Some("greater_than_equal"), Some("ge")),
        ("limit=-5", 422, 1, Some("greater_than_equal"), Some("ge")),
        ("limit=201", 422, 1, Some("less_than_equal"), Some("le")),
        (
            "limit=99999999999999999999",
            422,
            1,
            Some("less_than_equal"),
            Some("le"),
        ),
        (
            "limit=-99999999999999999999",
            422,
            1,
            Some("greater_than_equal"),
            Some("ge"),
        ),
        (
            "limit=99999999999999999999x",
            422,
            1,
            Some("int_parsing"),
            None,
        ),
        (
            "limit=-99999999999999999999x",
            422,
            1,
            Some("int_parsing"),
            None,
        ),
        ("limit=abc", 422, 1, Some("int_parsing"), None),
        ("limit=2.5", 422, 1, Some("int_parsing"), None),
        ("reactions=nope", 422, 1, Some("bool_parsing"), None),
        (
            "limit=0&reactions=nope",
            422,
            2,
            Some("greater_than_equal"),
            Some("ge"),
        ),
    ];
    for &(qs, want_status, want_len, want_type, want_ctx) in cases {
        let uri = if qs.is_empty() {
            "/api/changes".to_owned()
        } else {
            format!("/api/changes?{qs}")
        };
        let body = call(&app, &uri, Some(admin()), &[], want_status).await;
        if want_status == 422 {
            let detail = body["detail"].as_array().expect("422 detail array");
            assert_eq!(detail.len(), want_len, "qs={qs} detail={detail:?}");
            if let Some(t) = want_type {
                assert_eq!(detail[0]["type"], t, "qs={qs} detail={detail:?}");
            }
            if let Some(k) = want_ctx {
                assert!(
                    detail[0]["ctx"].get(k).is_some(),
                    "qs={qs} detail={detail:?}"
                );
            }
            if qs == "limit=0&reactions=nope" {
                assert_eq!(detail[0]["loc"], json!(["query", "limit"]));
                assert_eq!(detail[1]["loc"], json!(["query", "reactions"]));
                assert_eq!(detail[1]["type"], "bool_parsing");
            }
        }
    }
}

// The all-time badge has no date bound. Even a small LIMIT used to build
// the entire transcript/owner join before finding its first page.
#[tokio::test]
#[ignore = "requires an empty PostgreSQL database from ci/integration.sh"]
async fn postgres_all_time_changes_use_ordered_events() {
    let url = std::env::var("TA_VIEWER_STATS_TEST_POSTGRES").unwrap();
    let db = Database::connect(&url).await.unwrap();
    let Database::Postgres(pg) = &db else {
        panic!("expected PostgreSQL");
    };
    db.migrate().await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
         SELECT 1,-n,'test'||n,'group',0 FROM generate_series(1,100) n;
         INSERT INTO messages (account_id,chat_id,id,date,is_outgoing,is_pinned,is_deleted,deleted_at)
         SELECT 1,-(n%100+1),n,d,0,0,1,d FROM (
             SELECT n,timestamp '2026-01-01'+n*interval '1 second' d FROM generate_series(1,30000) n
         ) events;
         INSERT INTO media (account_id,chat_id,message_id,id,downloaded)
         SELECT 1,chat_id,id,'audio'||id,0 FROM messages WHERE id%2=0;
         INSERT INTO media_versions (account_id,chat_id,message_id,media_id,downloaded,date,captured_at)
         SELECT 1,chat_id,id,'audio'||id,0,date,date FROM messages WHERE id%2=1;
         INSERT INTO media_transcripts (account_id,media_id,status,created_at,requested_at,completed_at,text)
         SELECT 1,'audio'||id,'done',date,date,date,'Test' FROM messages;
         INSERT INTO message_versions (account_id,chat_id,message_id,date,captured_at,change_hash)
         SELECT 1,chat_id,id,date,date,id::text FROM messages;
         INSERT INTO reaction_history (account_id,chat_id,message_id,emoji,count,previous_count,observed_at)
         SELECT 1,chat_id,id,'+',1,2,date FROM messages;
         ANALYZE chats, messages, media, media_versions, media_transcripts, message_versions, reaction_history;",
    )
    .execute(pg)
    .await
    .unwrap();

    for (kind, index) in [
        (cursor::Kind::Transcript, "ix_media_transcripts_event_at"),
        (cursor::Kind::Deleted, "idx_messages_deleted_at"),
        (cursor::Kind::Edited, "idx_message_versions_captured_at"),
        (cursor::Kind::Reaction, "ix_reaction_history_"),
    ] {
        let sql = format!("EXPLAIN {}", changes::stream_sql(&db, kind, false, false));
        let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql));
        for _ in 0..3 {
            query = query.bind(None::<String>);
        }
        let plan = query
            .bind(None::<i64>)
            .bind(None::<i64>)
            .bind(None::<chrono::NaiveDateTime>)
            .bind(None::<chrono::NaiveDateTime>)
            .bind(None::<chrono::NaiveDateTime>)
            .bind(0_i64)
            .bind(0_i64)
            .bind(0_i64)
            .bind(0_i64)
            .bind(100_i64)
            .fetch_all(pg)
            .await
            .unwrap()
            .join("\n");
        assert!(
            plan.contains(&format!("Backward using {index}")),
            "missing ordered scan of {index}: {plan}"
        );
        for node in [
            "Gather",
            "Parallel",
            "Seq Scan on messages",
            "Seq Scan on media",
        ] {
            assert!(!plan.contains(node), "{plan}");
        }
    }

    let router = app(&db);
    let mut requests = tokio::task::JoinSet::new();
    for _ in 0..6 {
        let router = router.clone();
        requests.spawn(async move {
            let page = get(&router, "/api/changes?limit=100", admin()).await;
            assert_eq!(page["changes"].as_array().unwrap().len(), 100);
        });
    }
    requests.join_all().await;
    changes_of_a_few_chats_start_from_the_chats(&db, pg).await;
}

// A feed about a few chats lists the same events as before, for every kind of
// login, and does not walk the events of the whole archive.
async fn changes_of_a_few_chats_start_from_the_chats(db: &Database, pg: &sqlx::PgPool) {
    sqlx::raw_sql(
        "INSERT INTO accounts(id) VALUES (2) ON CONFLICT DO NOTHING;
         INSERT INTO chats (account_id,id,ref,type,last_synced_message_id) VALUES
         (2,-1,'copy1','group',0),(1,900,'mine','private',0),(2,900,'theirs','private',0),
         (1,-901,'quiet','channel',0),(2,-901,'quiet2','channel',0),(1,-902,'none','channel',0);
         INSERT INTO messages (account_id,chat_id,id,date,is_outgoing,is_pinned,is_deleted,deleted_at,text)
         SELECT c.account_id,c.id,n+c.account_id,d,0,0,1,d+c.account_id*interval '1 second','Test'
         FROM chats c CROSS JOIN LATERAL (
             SELECT n,timestamp '2026-02-01'+(n%4)*interval '1 minute' d FROM generate_series(40001,40012) n
         ) e WHERE c.ref IN ('copy1','mine','theirs','quiet','quiet2','test1');
         INSERT INTO media (account_id,chat_id,message_id,id,downloaded)
         SELECT account_id,chat_id,id,'few'||chat_id||'_'||id,0 FROM messages WHERE id>40000 AND id%2=0;
         INSERT INTO media_versions (account_id,chat_id,message_id,media_id,downloaded,date,captured_at)
         SELECT account_id,chat_id,id,'few'||chat_id||'_'||id,0,date,date FROM messages WHERE id>40000 AND id%2=1;
         INSERT INTO media_transcripts (account_id,media_id,status,created_at,requested_at,completed_at,text)
         SELECT account_id,'few'||chat_id||'_'||id,'done',date,date,deleted_at,'Test' FROM messages WHERE id>40000;
         INSERT INTO message_versions (account_id,chat_id,message_id,date,captured_at,change_hash,text)
         SELECT account_id,chat_id,id,date,deleted_at,'few'||chat_id||'_'||id,'Before' FROM messages WHERE id>40000;
         INSERT INTO reaction_history (account_id,chat_id,message_id,emoji,count,previous_count,observed_at)
         SELECT account_id,chat_id,id,'+',1,2,deleted_at FROM messages WHERE id>40000;
         ANALYZE chats, messages, media, media_versions, media_transcripts, message_versions, reaction_history;",
    )
    .execute(pg)
    .await
    .unwrap();
    let scope = |accounts, refs| ChatScope::from_columns([], accounts, refs, false);
    let mut seen = 0;
    for (name, scope, chat_ref) in [
        ("main login, channel", scope(None, None), Some("quiet")),
        ("main login, upper copy", scope(None, None), Some("copy1")),
        ("main login, private", scope(None, None), Some("theirs")),
        ("main login, no events", scope(None, None), Some("none")),
        ("account", scope(Some("[2]"), None), Some("quiet2")),
        ("one chat", scope(None, Some(r#"["quiet"]"#)), None),
        (
            "one chat, its ref",
            scope(None, Some(r#"["quiet"]"#)),
            Some("quiet"),
        ),
        ("upper copy", scope(None, Some(r#"["copy1"]"#)), None),
        // The two key lists also name copies that the refs do not.
        ("crossed", scope(None, Some(r#"["mine","copy1"]"#)), None),
        (
            "both copies",
            scope(None, Some(r#"["test1","copy1","quiet2","quiet"]"#)),
            None,
        ),
        (
            "account and refs",
            scope(Some("[2]"), Some(r#"["mine","quiet2"]"#)),
            None,
        ),
        ("revoked", scope(None, Some(r#"["gone"]"#)), None),
        ("empty", scope(None, Some("[]")), None),
        ("no account", scope(Some("[]"), Some(r#"["quiet"]"#)), None),
        (
            "display filter",
            ChatScope::from_columns([900], None, Some(r#"["mine","quiet"]"#), false),
            None,
        ),
    ] {
        let principal = Principal { scope, ..viewer() };
        for kind in [
            cursor::Kind::Deleted,
            cursor::Kind::Edited,
            cursor::Kind::Transcript,
            cursor::Kind::Reaction,
        ] {
            let [(few, all), (next, all_next)] =
                changes::both_ways(db, &principal, chat_ref, kind).await;
            assert_eq!(few, all, "{name} {}", json!(kind));
            // The cursor is the middle one of three events with one time.
            assert_eq!(next, all_next, "{name} {}, next page", json!(kind));
            assert_eq!(next.is_empty(), few.is_empty(), "{name}, next page");
            if let Some(first) = next.first() {
                let at = few.iter().position(|e| e == first).unwrap();
                assert!(at > 1, "{name}, next page");
                for before in 1..=2 {
                    assert_eq!(few[at - before]["date"], first["date"], "{name}, next page");
                }
                assert!(next.starts_with(&few[at..]), "{name}, next page");
            }
            for event in &few {
                let held = event["chat"]["ref"].as_str().unwrap();
                let (account, id): (i64, i64) =
                    sqlx::query_as("SELECT account_id::bigint,id FROM chats WHERE ref=$1")
                        .bind(held)
                        .fetch_one(pg)
                        .await
                        .unwrap();
                assert!(principal.scope.allows(account, id, held), "{name} {held}");
            }
            seen += few.len();
        }
    }
    assert!(seen > 300, "{seen}");

    for (kind, index) in [
        (cursor::Kind::Transcript, "ix_media_transcripts_event_at"),
        (cursor::Kind::Deleted, "idx_messages_deleted_at"),
        (cursor::Kind::Edited, "idx_message_versions_captured_at"),
        (cursor::Kind::Reaction, "ix_reaction_history_"),
    ] {
        let sql = changes::stream_sql(db, kind, false, true);
        // The events are sorted before the lookups, so the limit ends those
        // after one page.
        let (events, _) = sql.split_once("eligible AS").unwrap();
        assert!(events.contains("ORDER BY src.event_at DESC"), "{sql}");
        let sql = format!("EXPLAIN {sql}");
        let mut query = sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(sql));
        for _ in 0..3 {
            query = query.bind(None::<String>);
        }
        let plan = query
            .bind(Some(-901_i64))
            .bind(None::<i64>)
            .bind(None::<chrono::NaiveDateTime>)
            .bind(None::<chrono::NaiveDateTime>)
            .bind(None::<chrono::NaiveDateTime>)
            .bind(0_i64)
            .bind(0_i64)
            .bind(0_i64)
            .bind(0_i64)
            .bind(100_i64)
            .bind(vec![1_i64, 2])
            .bind(vec![-901_i64])
            .fetch_all(pg)
            .await
            .unwrap()
            .join("\n");
        assert!(!plan.contains(&format!("Backward using {index}")), "{plan}");
    }

    // These streams use no parallel workers, and the pooled connections keep
    // their own setting. The view stops a query that may start workers.
    sqlx::raw_sql(
        "CREATE FUNCTION no_workers() RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$ BEGIN
             IF current_setting('max_parallel_workers_per_gather')<>'0' THEN
                 RAISE 'parallel workers are allowed';
             END IF;
             RETURN true;
         END $$;
         ALTER TABLE media_versions RENAME TO media_versions_kept;
         CREATE VIEW media_versions AS SELECT * FROM media_versions_kept WHERE no_workers();",
    )
    .execute(pg)
    .await
    .unwrap();
    let principal = Principal {
        scope: scope(None, Some(r#"["quiet"]"#)),
        ..viewer()
    };
    let page = get(&app(db), "/api/changes?limit=100", principal).await;
    let spoken = page["changes"].as_array().unwrap().iter();
    assert_eq!(spoken.filter(|c| c["kind"] == "transcript").count(), 12);
    let workers: String = sqlx::query_scalar("SHOW max_parallel_workers_per_gather")
        .fetch_one(pg)
        .await
        .unwrap();
    assert_ne!(workers, "0");
    sqlx::raw_sql(
        "DROP VIEW media_versions;
         ALTER TABLE media_versions_kept RENAME TO media_versions;
         DROP FUNCTION no_workers();",
    )
    .execute(pg)
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires a separate empty PostgreSQL database from ci/integration.sh"]
async fn postgres_transcript_index_recovers_after_an_interrupted_build() {
    let mut url = std::env::var("TA_VIEWER_INDEX_TEST_POSTGRES").unwrap();
    url.push_str(if url.contains('?') { "&" } else { "?" });
    url.push_str("options%5Bsearch_path%5D=public%2Caux");
    let db = Database::connect(&url).await.unwrap();
    let Database::Postgres(pg) = &db else {
        panic!("expected PostgreSQL");
    };
    db.migrate().await.unwrap();
    let router = app(&db);
    sqlx::raw_sql(
        "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
         VALUES (1,-123456789,'test','group',0);
         INSERT INTO messages (account_id,chat_id,id,date,is_outgoing,is_pinned)
         VALUES (1,-123456789,1,now(),0,0);
         INSERT INTO media (account_id,chat_id,message_id,id,downloaded)
         VALUES (1,-123456789,1,'voice',0);
         INSERT INTO media_transcripts (account_id,media_id,status,created_at,requested_at,completed_at,text)
         VALUES (1,'voice','done',now(),now(),now(),'Test voice');
         DROP INDEX ix_media_transcripts_event_at;
         CREATE SCHEMA aux;
         CREATE TABLE aux.notes (id bigint);
         CREATE INDEX ix_media_transcripts_event_at ON aux.notes(id);",
    )
    .execute(pg)
    .await
    .unwrap();
    let page = async || {
        let mut result = get(&router, "/api/changes?limit=100", admin()).await;
        let rows = result["changes"].as_array_mut().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["text"], "Test voice");
        rows[0].as_object_mut().unwrap().remove("cursor");
        result
    };
    let without = page().await;
    let missing = ta_db::read_migration_status(&url).await.unwrap();
    assert!(
        !db.capabilities()
            .await
            .unwrap()
            .has_index("ix_media_transcripts_event_at"),
        "a same-named index on aux.notes cannot serve the change feed"
    );
    let options = ta_db::postgres_options(&url)
        .unwrap()
        .options([("default_transaction_read_only", "on")]);
    let reader = Database::Postgres(sqlx::PgPool::connect_with(options).await.unwrap());
    let skipped = reader.migrate_report().await.unwrap().skipped_indexes;
    assert_eq!(skipped, ta_db::POSTGRES_CHANGE_INDEXES);
    reader.close().await;
    // A concurrent build installs its catalog entry, then waits for
    // pre-existing writers. Force that wait to fail, leaving INVALID.
    let mut writer = pg.begin().await.unwrap();
    sqlx::query("LOCK TABLE media_transcripts IN ROW EXCLUSIVE MODE")
        .execute(&mut *writer)
        .await
        .unwrap();
    let mut builder = pg.acquire().await.unwrap();
    builder.close_on_drop();
    sqlx::query("SET lock_timeout = '200ms'")
        .execute(&mut *builder)
        .await
        .unwrap();
    let error = sqlx::query(
        "CREATE INDEX CONCURRENTLY ix_media_transcripts_event_at
         ON media_transcripts (completed_at, id) WHERE status='done' AND completed_at IS NOT NULL",
    )
    .execute(&mut *builder)
    .await
    .unwrap_err();
    assert!(matches!(error, sqlx::Error::Database(e) if e.code().as_deref() == Some("55P03")));
    writer.rollback().await.unwrap();
    drop(builder);
    let [index] = ta_db::POSTGRES_CHANGE_INDEXES;
    assert!(!db.capabilities().await.unwrap().has_index(index));
    let invalid = ta_db::read_migration_status(&url).await.unwrap();
    assert_eq!(
        (missing.pending_indexes, invalid.pending_indexes),
        (
            ta_db::POSTGRES_CHANGE_INDEXES.to_vec(),
            ta_db::POSTGRES_CHANGE_INDEXES.to_vec()
        ),
        "status must list both missing and invalid PostgreSQL indexes"
    );
    assert_eq!(page().await, without);
    // The unrelated index wins a bare name lookup on this search path.
    let shadowed = Database::connect(&url.replace("public%2Caux", "aux%2Cpublic"))
        .await
        .unwrap();
    check_concurrent_index_heartbeat(&shadowed, pg, true).await;
    shadowed.close().await;
    let unrelated: bool = sqlx::query_scalar(
        "SELECT indisvalid FROM pg_index WHERE indexrelid='aux.ix_media_transcripts_event_at'::regclass",
    )
    .fetch_one(pg)
    .await
    .unwrap();
    assert!(unrelated, "recovery must preserve the index on aux.notes");
    let ready: bool = sqlx::query_scalar(
        "SELECT indisvalid FROM pg_index WHERE indexrelid='ix_media_transcripts_event_at'::regclass",
    )
    .fetch_one(pg)
    .await
    .unwrap();
    assert!(
        ready,
        "migrate must rebuild the invalid transcript index behind a namesake"
    );
    assert!(
        ta_db::read_migration_status(&url)
            .await
            .unwrap()
            .pending_indexes
            .is_empty()
    );
    assert!(db.capabilities().await.unwrap().has_index(index));
    assert_eq!(page().await, without);
    check_concurrent_index_heartbeat(&db, pg, false).await;
}

// An old transaction blocks either phase. Advance the heartbeat clock
// only after PostgreSQL confirms which statement is waiting.
async fn check_concurrent_index_heartbeat(db: &Database, pg: &sqlx::PgPool, recovering: bool) {
    use std::time::Duration;
    use tokio::time::{self, Instant};

    if !recovering {
        sqlx::query("DROP INDEX ix_media_transcripts_event_at")
            .execute(pg)
            .await
            .unwrap();
    }
    let mut writer = pg.begin().await.unwrap();
    let blocker: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    sqlx::query("LOCK TABLE media_transcripts IN ROW EXCLUSIVE MODE")
        .execute(&mut *writer)
        .await
        .unwrap();
    let (beat, mut beats) = tokio::sync::mpsc::unbounded_channel();
    let migration = db.migrate_report_with_progress(move || {
        beat.send(Instant::now()).unwrap();
    });
    let watch = async {
        time::timeout(Duration::from_secs(30), async {
            loop {
                let waiting: bool = if recovering {
                    sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                        WHERE datname=current_database() AND query LIKE 'DROP INDEX CONCURRENTLY%'
                          AND $1=ANY(pg_blocking_pids(pid)))")
                        .bind(blocker).fetch_one(pg).await.unwrap()
                } else { sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_stat_progress_create_index
                     WHERE datid = (SELECT oid FROM pg_database WHERE datname=current_database())
                       AND relid = 'media_transcripts'::regclass AND command = 'CREATE INDEX CONCURRENTLY')"
                ).fetch_one(pg).await.unwrap()
                };
                if waiting {
                    break;
                }
            }
        }).await.expect("PostgreSQL never entered the expected concurrent index operation");
        time::pause();
        time::sleep(Duration::from_secs(310)).await;
        let mut last = None;
        while let Ok(at) = beats.try_recv() {
            last = Some(at);
        }
        let fresh = last.is_some_and(|at| at.elapsed() < Duration::from_secs(180));
        time::resume();
        writer.rollback().await.unwrap();
        assert!(
            fresh,
            "PostgreSQL index {} lost its heartbeat past the 300s startup grace",
            if recovering { "drop" } else { "build" }
        );
    };
    let (result, ()) = tokio::join!(migration, watch);
    assert!(result.unwrap().skipped_indexes.is_empty());
}

/// db/adapter.py:7635: an unmounted archive folder.
#[tokio::test]
async fn an_empty_archive_folder_with_media_is_one_line() {
    let db = setup().await;
    let empty = tempfile::tempdir().unwrap();
    let full = tempfile::tempdir().unwrap();
    std::fs::write(full.path().join("file"), b"1").unwrap();
    let missing = empty.path().join("missing");
    let line = "WARNING - On-disk storage size is 0 while media exists; using DB snapshot for storage stat";
    let logged = async |storage: Option<PathBuf>| {
        ta_db::viewer_log::capture(|| async {
            calculate_and_store_statistics(&db, storage).await.unwrap();
        })
        .await
    };
    assert_eq!(logged(Some(empty.path().into())).await, [line]);
    assert_eq!(logged(Some(missing)).await, [line]);
    assert_eq!(logged(Some(full.path().into())).await, Vec::<String>::new());
    assert_eq!(logged(None).await, Vec::<String>::new());
    sqlx::query("UPDATE media SET downloaded=0")
        .execute(pool(&db))
        .await
        .unwrap();
    assert_eq!(
        logged(Some(empty.path().into())).await,
        Vec::<String>::new()
    );
}
