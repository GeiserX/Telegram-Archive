use super::router;
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use ta_db::Database;
use ta_scope::{ChatScope, Principal};
use tower::ServiceExt;

async fn archive() -> Database {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    sqlx::raw_sql("
        UPDATE accounts SET telegram_user_id=101 WHERE id=1;
        INSERT INTO accounts (id,telegram_user_id) VALUES (2,202);
        INSERT INTO chats (account_id,id,ref,type,title,first_name,last_name,last_synced_message_id,is_forum) VALUES
        (1,-5,'first','group','Room',NULL,NULL,0,1),
        (2,-5,'second','group','Copy',NULL,NULL,0,1),
        (1,8,'one','private',NULL,'Test','One',0,0),
        (2,8,'two','private',NULL,NULL,NULL,0,0);
        INSERT INTO forum_topics (account_id,chat_id,id,title) VALUES
        (1,-5,1,'General'),(2,-5,1,'Other'),(2,-5,3,'Topic');
        INSERT INTO messages (account_id,chat_id,id,date,text,sender_id,sender_name,reply_to_top_id,is_outgoing,is_pinned,is_deleted) VALUES
        (1,-5,7,'2026-01-02 12:00:00.123000','Red Lantern #news',202,'Example',NULL,0,0,1),
        (2,-5,7,'2026-01-03 12:00:00','red lantern #News',202,'Example',3,1,0,0),
        (2,-5,8,'2026-01-04 12:00:00','exclusive #hidden',101,NULL,NULL,0,0,0),
        (1,8,1,'2026-01-01 12:00:00','lantern RED #NEWS!',101,NULL,NULL,1,0,0),
        (2,8,1,'2026-01-01 12:00:00','red lantern #news',101,NULL,NULL,0,0,0),
        (1,8,2,'2026-01-01 12:00:00','lanterns #newsletter x#news ##news $#news',NULL,NULL,NULL,0,0,0);
    ").execute(pool(&db)).await.unwrap();
    db
}

fn pool(db: &Database) -> &SqlitePool {
    let Database::Sqlite(pool) = db else {
        unreachable!()
    };
    pool
}

fn viewer(db: &Database, scope: ChatScope, no_download: bool) -> Router {
    // Keep searches independent of any operator media directory.
    let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/no-avatars");
    super::routes(db.clone(), root).layer(Extension(Principal {
        username: "test".into(),
        role: "viewer".into(),
        scope,
        no_download,
    }))
}

fn all() -> ChatScope {
    ChatScope::from_columns([], None, None, false)
}

async fn request(app: &Router, uri: &str, status: u16) -> Value {
    let response = app
        .clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let actual = response.status();
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    assert_eq!(actual, status, "{uri} {}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn global_wire_format_prefixes_folding_and_stable_paging() {
    let db = archive().await;
    let app = viewer(&db, all(), false);
    let page = request(&app, "/api/search/messages?q=lan+re&limit=1", 200).await;
    assert_eq!(
        page,
        json!({
            "query":"lan re","limit":1,"offset":0,"indexed":true,"total":3,"total_capped":false,
            "has_more":true,"results":[{
                "id":7,"date":"2026-01-02T12:00:00.123000","text":"Red Lantern #news",
                "sender_name":"Example","sender_account_id":2,"is_deleted":true,
                "topic_title":"General","matched_in":"message",
                "chat":{"ref":"first","title":"Room","first_name":null,"last_name":null,
                "username":null,"type":"group","is_forum":true,"account_deleted_at":null,"avatar_url":null,
                "account_id":1}
            }]
        })
    );
    let next = request(&app, "/api/search/messages?q=lan+re&offset=1", 200).await;
    assert_eq!(next["results"][0]["chat"]["ref"], "two");
    assert_eq!(next["results"][1]["chat"]["ref"], "one");
    assert_eq!(next["has_more"], false);
    assert!(next["total"].is_null() && next["total_capped"].is_null());
    for path in [
        "/api/search/messages?q=exclusive",
        "/api/search/messages?q=antern",
        "/api/tags/%23hidden",
    ] {
        assert_eq!(request(&app, path, 200).await["total"], 0);
    }
}

// #996: each hit names the account its chat belongs to, so a viewer of
// several accounts can tell two chats with the same title apart.
#[tokio::test]
async fn every_hit_names_the_account_of_its_chat() {
    let db = archive().await;
    for (scope, expected) in [
        (all(), &[1, 2][..]),
        (
            ChatScope::from_columns([], Some("[2]"), None, false),
            &[2][..],
        ),
    ] {
        let page = request(
            &viewer(&db, scope, false),
            "/api/search/messages?q=red",
            200,
        )
        .await;
        let mut seen = Vec::new();
        for hit in page["results"].as_array().unwrap() {
            let chat = &hit["chat"];
            let want = match chat["ref"].as_str().unwrap() {
                "first" | "one" => 1,
                "second" | "two" => 2,
                other => panic!("unexpected chat {other}"),
            };
            assert_eq!(chat["account_id"], json!(want), "{chat}");
            seen.push(want);
        }
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen, expected);
    }
}

#[tokio::test]
async fn intersect_grants_before_folding_and_mask_senders() {
    let db = archive().await;
    let scope =
        ChatScope::from_columns([-5], Some("[2]"), Some(r#"["one","second","two"]"#), false);
    let app = viewer(&db, scope, false);
    let page = request(&app, "/api/search/messages?q=lan", 200).await;
    assert_eq!(page["total"], 1);
    assert_eq!(page["results"][0]["chat"]["ref"], "second");
    assert_eq!(page["results"][0]["topic_title"], "Topic");
    assert_eq!(page["results"][0]["sender_account_id"], 2);
    let tag = request(&app, "/api/tags/%23hidden", 200).await;
    assert_eq!(tag["total"], 1);
    assert_eq!(tag["results"][0]["sender_account_id"], Value::Null);
    for name in ["first", "two", "absent"] {
        assert_eq!(
            request(
                &app,
                &format!("/api/tags/%23news?scope=chat&chat_ref={name}"),
                404
            )
            .await,
            json!({"detail":"Chat not found"})
        );
    }
    for (refs, expected) in [
        (r#"["first"]"#, Value::Null),
        (r#"["first","two"]"#, json!(2)),
    ] {
        let app = viewer(
            &db,
            ChatScope::from_columns([-5], None, Some(refs), false),
            false,
        );
        for path in ["/api/tags/%23news", "/api/search/messages?q=lan"] {
            let page = request(&app, path, 200).await;
            assert_eq!(page["total"], 1);
            assert_eq!(page["results"][0]["sender_account_id"], expected);
        }
    }
    for denied in [
        ChatScope::from_columns([], Some("[]"), None, false),
        ChatScope::from_columns([], None, Some("bad"), false),
        ChatScope::from_columns([], None, None, true),
    ] {
        let app = viewer(&db, denied, false);
        for path in ["/api/tags/%23news", "/api/search/messages?q=lan"] {
            assert_eq!(request(&app, path, 200).await["total"], 0);
        }
    }
}

#[tokio::test]
async fn tags_preserve_the_selected_copy_and_match_whole_tokens() {
    let db = archive().await;
    let app = viewer(&db, all(), false);
    let mine = request(&app, "/api/tags/%23news?scope=mine", 200).await;
    assert_eq!(
        mine,
        json!({
            "tag":"#news","has_more":false,"truncated":false,"total":1,"total_capped":false,
            "results":[{"id":1,"date":"2026-01-01T12:00:00","text":"lantern RED #NEWS!",
            "reply_to_top_id":null,"is_outgoing":1,"sender_name":null,"sender_account_id":1,
            "chat_ref":"one","chat_title":"Test One","chat_type":"private"}]
        })
    );
    let chat = request(&app, "/api/tags/%23news?scope=chat&chat_ref=second", 200).await;
    assert_eq!(chat["results"][0]["chat_ref"], "second");
    assert_eq!(chat["results"][0]["reply_to_top_id"], 3);
    let page = request(&app, "/api/tags/%23news?limit=1", 200).await;
    assert_eq!(page["total"], 3);
    assert_eq!(page["has_more"], true);
    let next = request(&app, "/api/tags/%23news?offset=1&limit=1", 200).await;
    assert_eq!(next["results"][0]["chat_title"], "Unknown");
    assert!(next["total"].is_null() && next["total_capped"].is_null());
    assert_eq!(next["has_more"], true);
    sqlx::raw_sql(
        "UPDATE messages SET text='$ABC #a_b #猫' WHERE account_id=1 AND id=1;
        UPDATE messages SET text='$abc #axb 字#猫' WHERE account_id=2 AND id=1;",
    )
    .execute(pool(&db))
    .await
    .unwrap();
    for path in [
        "/api/tags/$ABC",
        "/api/tags/%23a_b",
        "/api/tags/%23%E7%8C%AB",
    ] {
        assert_eq!(request(&app, path, 200).await["total"], 1);
    }
}

// F017: SQLite folds only ASCII case, so the SQL prefilter must keep the
// Unicode case variants the hashtag matcher accepts.
#[tokio::test]
async fn hashtag_candidates_keep_unicode_case_variants() {
    let db = archive().await;
    sqlx::raw_sql(
        "UPDATE messages SET text='caf\u{e9} #CAF\u{c9}' WHERE account_id=1 AND id=1;
        UPDATE messages SET text='#\u{212a}ey and $XY' WHERE account_id=2 AND id=1;",
    )
    .execute(pool(&db))
    .await
    .unwrap();
    let app = viewer(&db, all(), false);
    // #café against #CAFÉ, #key against the Kelvin sign, and a cashtag.
    for path in [
        "/api/tags/%23caf%C3%A9",
        "/api/tags/%23key",
        "/api/tags/$XY",
    ] {
        assert_eq!(request(&app, path, 200).await["total"], 1, "{path}");
    }
}

// Only true case variants are candidates: newer unrelated tags that share a
// prefix must not use up the scan cap before an older exact match.
#[tokio::test]
async fn unrelated_tags_do_not_use_up_the_scan_cap() {
    let db = archive().await;
    sqlx::raw_sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<3000)
         INSERT INTO messages (account_id,chat_id,id,date,text,is_outgoing,is_pinned)
         SELECT 1,8,1000+i,'2021-01-01 00:00:00','x #catalog #ca\u{df}a',0,0 FROM n;
         UPDATE messages SET text='old #cats', date='2019-01-01 00:00:00'
         WHERE account_id=1 AND chat_id=8 AND id=1;",
    )
    .execute(pool(&db))
    .await
    .unwrap();
    let app = viewer(&db, all(), false);
    let page = request(&app, "/api/tags/%23cats", 200).await;
    assert_eq!(page["total"], 1, "{page}");
    assert_eq!(page["total_capped"], false, "{page}");
    assert_eq!(page["results"][0]["text"], "old #cats");
}

// A cashtag matches case-sensitively, so other-case decoys never use up the cap.
#[tokio::test]
async fn other_case_cashtags_do_not_use_up_the_scan_cap() {
    let db = archive().await;
    sqlx::raw_sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<3000)
         INSERT INTO messages (account_id,chat_id,id,date,text,is_outgoing,is_pinned)
         SELECT 1,8,1000+i,'2021-01-01 00:00:00','x $k',0,0 FROM n;
         UPDATE messages SET text='old $K', date='2019-01-01 00:00:00'
         WHERE account_id=1 AND chat_id=8 AND id=1;",
    )
    .execute(pool(&db))
    .await
    .unwrap();
    let app = viewer(&db, all(), false);
    let page = request(&app, "/api/tags/%24K", 200).await;
    assert_eq!(page["total"], 1, "{page}");
    assert_eq!(page["total_capped"], false, "{page}");
    assert_eq!(page["truncated"], false, "{page}");
    assert_eq!(page["results"][0]["text"], "old $K");
}

// F018: a scan that read exactly the cap and found the end is not truncated.
#[tokio::test]
async fn truncation_needs_a_candidate_past_the_cap() {
    let db = archive().await;
    sqlx::raw_sql(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2999)
         INSERT INTO messages (account_id,chat_id,id,date,text,is_outgoing,is_pinned)
         SELECT 1,8,1000+i,'2020-01-01 00:00:00','x#cap',0,0 FROM n;
         UPDATE messages SET text='#cap' WHERE account_id=1 AND chat_id=8 AND id=1;",
    )
    .execute(pool(&db))
    .await
    .unwrap();
    let app = viewer(&db, all(), false);
    let flags = |page: Value| {
        [
            page["total"].clone(),
            page["total_capped"].clone(),
            page["truncated"].clone(),
        ]
    };
    assert_eq!(
        flags(request(&app, "/api/tags/%23cap", 200).await),
        [json!(1), json!(false), json!(false)]
    );
    sqlx::raw_sql(
        "INSERT INTO messages (account_id,chat_id,id,date,text,is_outgoing,is_pinned)
         VALUES (1,8,9000,'2019-01-01 00:00:00','x#cap',0,0)",
    )
    .execute(pool(&db))
    .await
    .unwrap();
    assert_eq!(
        flags(request(&app, "/api/tags/%23cap", 200).await),
        [json!(1), json!(true), json!(true)]
    );
}

#[tokio::test]
async fn transcript_hits_keep_account_keys_deduplicate_and_respect_no_download() {
    let db = archive().await;
    sqlx::raw_sql("
        UPDATE messages SET text=NULL WHERE account_id=1 AND id=1;
        INSERT INTO media(account_id,id,message_id,chat_id,downloaded) VALUES
        (1,'same',1,8,1),(2,'same',1,8,1),(1,'other',7,-5,1);
        INSERT INTO media_versions(account_id,media_id,message_id,chat_id,downloaded,date,captured_at)
        VALUES (1,'old',2,8,1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
        INSERT INTO media_transcripts(account_id,media_id,text,status,requested_at,created_at) VALUES
        (1,'same','spoken','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
        (1,'same','spoken twice','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
        (1,'other','spoken red','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
        (1,'old','spoken','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
    ").execute(pool(&db)).await.unwrap();
    let app = viewer(&db, all(), false);
    let hits = request(&app, "/api/search/messages?q=spo", 200).await;
    assert_eq!(hits["total"], 3);
    let rows = hits["results"].as_array().unwrap();
    assert!(rows.iter().all(|hit| hit["matched_in"] == "transcript"));
    assert_eq!(rows[1]["id"], 2);
    assert!(rows[2]["text"].is_null());
    assert_eq!(rows[2]["chat"]["ref"], "one");
    let both = request(&app, "/api/search/messages?q=red", 200).await;
    assert_eq!(both["total"], 2);
    assert_eq!(both["results"][0]["matched_in"], "message");
    for restricted in [
        viewer(&db, all(), true),
        viewer(
            &db,
            ChatScope::from_columns([], Some("[2]"), None, false),
            false,
        ),
    ] {
        assert_eq!(
            request(&restricted, "/api/search/messages?q=spo", 200).await["total"],
            0
        );
    }
    sqlx::query("DROP TABLE media_transcripts_fts")
        .execute(pool(&db))
        .await
        .unwrap();
    assert_eq!(
        request(&app, "/api/search/messages?q=red", 200).await["total"],
        2
    );
    assert_eq!(
        request(&app, "/api/search/messages?q=spo", 200).await["total"],
        0
    );
}

#[tokio::test]
async fn no_index_or_no_words_never_falls_back_to_substring_search() {
    let db = archive().await;
    sqlx::query("DROP TABLE messages_fts")
        .execute(pool(&db))
        .await
        .unwrap();
    let app = viewer(&db, all(), false);
    let empty = request(&app, "/api/search/messages?q=red", 200).await;
    assert_eq!(
        empty,
        json!({"query":"red","limit":20,"offset":0,"indexed":false,
        "has_more":false,"total":0,"total_capped":false,"results":[]})
    );
    let punctuation = request(&app, "/api/search/messages?q=---&offset=5", 200).await;
    assert_eq!(punctuation["indexed"], true);
    assert_eq!(punctuation["results"], json!([]));
    assert!(punctuation["total"].is_null() && punctuation["total_capped"].is_null());
}

#[tokio::test]
async fn counts_and_scan_budget_do_not_depend_on_page_size() {
    let db = archive().await;
    sqlx::raw_sql(
        "
        WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<10001)
        INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned)
        SELECT 1,8,100+i,'2026-03-01 00:00:00',
        CASE WHEN i=10001 THEN 'frequent #cap' ELSE 'frequent #capped' END,0,0 FROM n;
    ",
    )
    .execute(pool(&db))
    .await
    .unwrap();
    let app = viewer(&db, all(), false);
    let result = request(&app, "/api/search/messages?q=freq&limit=2", 200).await;
    assert_eq!(result["total"], 10000);
    assert_eq!(result["total_capped"], true);
    assert_eq!(result["results"][0]["id"], 10101);
    assert_eq!(result["has_more"], true);
    let tags = request(&app, "/api/tags/%23cap?limit=1", 200).await;
    assert_eq!(tags["total"], 1);
    assert_eq!(tags["total_capped"], true);
    assert_eq!(tags["truncated"], true);
    assert_eq!(tags["has_more"], false);
    let more = request(&app, "/api/tags/%23capped?limit=200", 200).await;
    assert_eq!(more["total"], 3000);
    assert_eq!(more["total_capped"], true);
    assert_eq!(more["has_more"], true);
    assert_eq!(more["truncated"], false);
    let last = request(&app, "/api/tags/%23capped?offset=2999", 200).await;
    assert_eq!(last["results"].as_array().unwrap().len(), 1);
    assert_eq!(last["has_more"], false);
    assert_eq!(last["truncated"], true);
    assert!(last["total_capped"].is_null());
}

#[tokio::test]
async fn validation_auth_and_redacted_failures() {
    let db = archive().await;
    let app = viewer(&db, all(), false);
    for path in ["/api/search/messages?q=x", "/api/tags/%23news"] {
        assert_eq!(
            request(&router(db.clone()), path, 401).await,
            json!({"detail":"Unauthorized"})
        );
    }
    for path in [
        "/api/search/messages",
        "/api/search/messages?q=",
        "/api/search/messages?q=test&limit=101",
        "/api/search/messages?q=test&offset=5001",
        "/api/tags/%23a?scope=bad",
        "/api/tags/%23a?limit=0",
        "/api/tags/%23a?limit=201",
        "/api/tags/%23a?offset=-1",
        "/api/tags/%23a?limit=a",
    ] {
        assert_eq!(
            request(&app, path, 422).await["detail"][0]["loc"][0],
            "query"
        );
    }
    request(
        &app,
        &format!("/api/search/messages?q={}", "a".repeat(501)),
        422,
    )
    .await;
    for tag in [
        "%23123",
        "%23",
        "$abc",
        "$ABCDEFGHI",
        "%23a-b",
        "abc",
        "%23%D9%A1",
        // Pattern metacharacters never reach the prefilter.
        "%23a.b",
        "%23c%2B%2B",
        "%23x%5B1%5D",
        "%23a%2Ab",
        "%23a%3Fb",
        "%23a%5Cb",
    ] {
        assert_eq!(
            request(&app, &format!("/api/tags/{tag}"), 400).await,
            json!({"detail":"Not a recognizable #hashtag or $cashtag"})
        );
    }
    assert_eq!(
        request(&app, "/api/tags/%23news?scope=chat", 400).await,
        json!({"detail":"scope=chat requires chat_ref"})
    );
    sqlx::query("DROP TABLE forum_topics")
        .execute(pool(&db))
        .await
        .unwrap();
    assert_eq!(
        request(&app, "/api/search/messages?q=lan", 500).await,
        json!({"detail":"Internal server error"})
    );
    db.close().await;
    assert_eq!(
        request(&app, "/api/tags/%23news", 503).await,
        json!({"detail":"Database temporarily unavailable"})
    );
}

#[tokio::test]
async fn avatar_removals_are_account_scoped_and_duplicate_owners_do_not_repeat_hits() {
    let db = archive().await;
    sqlx::raw_sql(
        "
        INSERT INTO accounts (id,telegram_user_id) VALUES (3,202);
        INSERT INTO avatar_history(account_id,chat_id,photo_id,seen_at) VALUES
        (1,8,45,CURRENT_TIMESTAMP),(1,8,NULL,CURRENT_TIMESTAMP);
        UPDATE chats SET account_deleted_at='2026-02-01 00:00:00' WHERE account_id=2 AND id=8;
    ",
    )
    .execute(pool(&db))
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    for (folder, file) in [("users", "8_45.jpg"), ("chats", "-5.jpg")] {
        let dir = root.path().join(folder);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join(file), []).unwrap();
    }
    let app = super::routes(db, root.path().into()).layer(Extension(Principal {
        username: "test".into(),
        role: "viewer".into(),
        scope: all(),
        no_download: false,
    }));
    let page = request(&app, "/api/search/messages?q=red", 200).await;
    let hits = page["results"].as_array().unwrap();
    assert_eq!(hits.len(), 3);
    assert_eq!(hits[0]["sender_account_id"], 3);
    assert_eq!(hits[0]["chat"]["avatar_url"], "/media/avatar/first");
    assert_eq!(hits[1]["chat"]["avatar_url"], "/media/avatar/two");
    assert_eq!(hits[1]["chat"]["account_deleted_at"], "2026-02-01T00:00:00");
    assert_eq!(hits[2]["chat"]["avatar_url"], Value::Null);
    let tags = request(&app, "/api/tags/%23news", 200).await;
    assert_eq!(tags["total"], 3);
}

#[tokio::test]
async fn search_validation_matches_fastapi() {
    let db = archive().await;
    let app = viewer(&db, all(), false);
    for path in ["/api/search/messages?q=red", "/api/tags/%23news?scope=all"] {
        let a = request(&app, &format!("{path}&limit=1_0&offset=1.0"), 200).await;
        assert_eq!(
            a,
            request(&app, &format!("{path}&limit=10&offset=1"), 200).await
        );
        let response = app
            .clone()
            .oneshot(Request::head(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), 405);
        assert_eq!(response.headers()["allow"], "GET");
    }
    let errors = request(&app, "/api/search/messages?q=&limit=101&offset=foo", 422).await;
    assert_eq!(
        errors["detail"],
        json!([
            {"type":"string_too_short","loc":["query","q"],"msg":"String should have at least 1 character","input":"","ctx":{"min_length":1}},
            {"type":"less_than_equal","loc":["query","limit"],"msg":"Input should be less than or equal to 100","input":"101","ctx":{"le":100}},
            {"type":"int_parsing","loc":["query","offset"],"msg":"Input should be a valid integer, unable to parse string as an integer","input":"foo"}
        ])
    );
}

#[tokio::test]
async fn tag_filters_apply_before_the_scan_only_in_this_chat() {
    let db = archive().await;
    let app = viewer(&db, all(), false).layer(Extension(super::tags::AttemptCap(2)));
    sqlx::raw_sql(r#"UPDATE messages SET raw_data='{"action_type":"joined"}' WHERE account_id=1 AND chat_id=8 AND id=1;
        INSERT INTO media(account_id,id,message_id,chat_id,downloaded,type,download_attempts)
        VALUES (2,'pending',7,-5,0,'photo',1);"#).execute(pool(&db)).await.unwrap();
    for (chat, flag) in [("second", "hide_pending_media"), ("one", "hide_service")] {
        let path = format!("/api/tags/%23news?scope=chat&chat_ref={chat}");
        assert_eq!(request(&app, &path, 200).await["total"], 1);
        assert_eq!(
            request(&app, &format!("{path}&{flag}=1"), 200).await["total"],
            0
        );
        request(&app, &format!("{path}&{flag}=maybe"), 422).await;
        let all = request(&app, "/api/tags/%23news", 200).await;
        assert_eq!(
            request(&app, &format!("/api/tags/%23news?{flag}=1"), 200).await,
            all
        );
    }
    sqlx::query("UPDATE media SET download_attempts=2")
        .execute(pool(&db))
        .await
        .unwrap();
    assert_eq!(
        request(
            &app,
            "/api/tags/%23news?scope=chat&chat_ref=second&hide_pending_media=1",
            200
        )
        .await["total"],
        1
    );
}

// F052 follow-on: search advertises an avatar exactly when the avatar route
// would serve one under its account rule (ta_db::AvatarPhotos).
#[tokio::test]
async fn avatar_urls_ignore_photos_only_another_account_recorded() {
    let db = archive().await;
    sqlx::raw_sql(
        "UPDATE chats SET avatar_photo_id=4 WHERE account_id=1 AND id=8;
        INSERT INTO avatar_history(account_id,chat_id,photo_id,seen_at) VALUES
        (1,8,4,'2026-01-02 00:00:00'),(2,8,9,'2026-01-02 00:00:00');",
    )
    .execute(pool(&db))
    .await
    .unwrap();
    let root = tempfile::tempdir().unwrap();
    let users = root.path().join("users");
    let chats = root.path().join("chats");
    std::fs::create_dir(&users).unwrap();
    std::fs::create_dir(&chats).unwrap();
    // Only account 2 saw photo 9, and a legacy file carries no photo id.
    std::fs::write(users.join("8_9.jpg"), []).unwrap();
    std::fs::write(users.join("8.jpg"), []).unwrap();
    // No record and no sighting for the group: the legacy file counts.
    std::fs::write(chats.join("-5.jpg"), []).unwrap();
    let app = super::routes(db.clone(), root.path().into()).layer(Extension(Principal {
        username: "test".into(),
        role: "viewer".into(),
        scope: all(),
        no_download: false,
    }));
    let avatar = |page: &Value, chat: &str| {
        page["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|hit| hit["chat"]["ref"] == chat)
            .map(|hit| hit["chat"]["avatar_url"].clone())
            .unwrap()
    };
    let page = request(&app, "/api/search/messages?q=red", 200).await;
    assert_eq!(avatar(&page, "one"), Value::Null);
    // A sighting alone narrows the rule; its own photo is on disk.
    assert_eq!(avatar(&page, "two"), "/media/avatar/two");
    assert_eq!(avatar(&page, "first"), "/media/avatar/first");
    // An older sighting of this account that is on disk counts.
    sqlx::raw_sql(
        "INSERT INTO avatar_history(account_id,chat_id,photo_id,seen_at)
         VALUES (1,8,3,'2026-01-01 00:00:00');",
    )
    .execute(pool(&db))
    .await
    .unwrap();
    std::fs::write(users.join("8_3.jpg"), []).unwrap();
    let page = request(&app, "/api/search/messages?q=red", 200).await;
    assert_eq!(avatar(&page, "one"), "/media/avatar/one");
}
