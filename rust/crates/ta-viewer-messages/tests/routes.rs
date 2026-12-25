use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use ta_db::Database;
use ta_scope::{ChatScope, Principal};
use ta_viewer_messages::ViewerSettings;
use tower::ServiceExt;

const DATA: &str = r#"
INSERT INTO accounts(id,label,telegram_user_id) VALUES(2,'second',70);
INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
VALUES (1,7,'sample-room','private',0),(2,7,'other-room','private',0),(1,8,'empty','private',0);
INSERT INTO chats(account_id,id,ref,type,first_name,last_synced_message_id) VALUES (1,70,'sender','private','Sample',0);
INSERT INTO users(id,first_name,is_bot) VALUES(70,'Sample',0),(11,'One',0),(20,'Two',0),(30,'Three',0);
INSERT INTO messages(account_id,chat_id,id,sender_id,date,text,is_pinned,is_outgoing,is_deleted,edit_date,edit_hide,reply_to_msg_id,reply_to_top_id,raw_data)
VALUES
(1,7,1,70,'2024-03-10 04:59:59.000000','Sample % text',0,0,0,NULL,NULL,NULL,NULL,'{"venue":{"title":"Cafe"}}'),
(1,7,2,70,'2024-03-10 05:00:00.000000','Sample reply',1,0,0,'2024-03-10 05:01:00',1,1,NULL,'{"contact":{"vcard":"sample"},"entities":[{"document_id":9007199254740993}]}'),
(1,7,3,NULL,'2024-03-10 05:00:00.000000','Retained',0,0,1,NULL,NULL,NULL,8,NULL),
(1,7,4,NULL,'2024-03-11 04:00:00.000000','Later',0,0,0,'2024-03-11 04:00:00',0,NULL,NULL,'bad json'),
(2,7,2,70,'2024-03-12 12:00:00.000000','Other',1,0,1,NULL,NULL,NULL,NULL,NULL);
INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded,file_path)
VALUES (1,7,2,'a','file',0,NULL),(1,7,2,'sample_v3','voice',1,'7/sample.ogg'),
       (2,7,2,'sample_v3','file',1,'7/other');
INSERT INTO message_versions(account_id,chat_id,message_id,date,text,change_hash,entities)
VALUES (1,7,3,'2024-03-10 05:00:00.000000','Before','first','[{"document_id":9007199254740993}]'),
       (2,7,2,'2024-03-12 12:00:00.000000','Other','second',NULL);
INSERT INTO media_versions(account_id,chat_id,message_id,media_id,date,captured_at,type,downloaded,file_path)
VALUES (1,7,3,'old','2024-03-10 04:30:00.000000',CURRENT_TIMESTAMP,'photo',1,'7/image.jpg'),
       (1,7,3,'old2','2024-03-10 05:00:00.000000',CURRENT_TIMESTAMP,'voice',1,'7/voice.ogg');
INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at,text,segments)
VALUES (1,'sample_v3','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'Sample needle',
        '[{"text":"A","speaker":"one"},{"text":"B","speaker":"unknown"},{"text":"C","speaker":"two"}]'),
       (1,'old2','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'Needle',NULL),
       (2,'sample_v3','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'Other',NULL);
INSERT INTO reactions(account_id,chat_id,message_id,emoji,user_id,count)
VALUES(1,7,2,'a',11,1),(2,7,2,'a',20,9);
INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,previous_count,observed_at)
VALUES(1,7,2,'a',1,0,'2024-03-10 06:00:00.000001'),(1,7,2,'a',0,3,'2024-03-10 06:00:00');
INSERT INTO message_snapshots(account_id,chat_id,message_id,kind,payload,observed_at)
VALUES (1,7,2,'poll','{"votes":1}',CURRENT_TIMESTAMP),(1,7,2,'poll','{"votes":2}',CURRENT_TIMESTAMP);
"#;

async fn sqlite() -> Database {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(DATA).execute(pool).await.unwrap();
    db
}

// Fixed settings, so an exported MEDIA_MAX_DOWNLOAD_ATTEMPTS or
// TRANSCRIPTION_ENABLED never changes what these tests see.
fn settings() -> ViewerSettings {
    ViewerSettings {
        timezone: chrono_tz::Europe::Madrid,
        media_root: PathBuf::from("/data/backups/media"),
        transcripts: true,
        attempts: 5,
    }
}

fn router(db: &Database) -> Router {
    ta_viewer_messages::router_with(db.clone(), settings())
}

fn app(db: &Database, restricted: bool) -> Router {
    let scope = ChatScope::from_columns([], None, Some(r#"["sample-room","empty"]"#), false);
    router(db).layer(Extension(Principal {
        username: "viewer".into(),
        role: "viewer".into(),
        scope,
        no_download: restricted,
    }))
}

async fn get(app: &Router, path: &str, expected: u16) -> Value {
    let req = Request::builder()
        .uri(format!("/api/chats/{path}"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), expected, "{path}");
    if expected == 200 && path.contains("/messages/dates") {
        assert_eq!(response.headers()["cache-control"], "private, no-store");
    }
    serde_json::from_slice(&to_bytes(response.into_body(), 1_000_000).await.unwrap()).unwrap()
}

async fn read(app: &Router, suffix: &str) -> Value {
    get(app, &format!("sample-room/messages{suffix}"), 200).await
}

fn ids(page: &Value) -> Vec<i64> {
    page.as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_i64().unwrap())
        .collect()
}

// The viewer's notice reads this header; it is never a count.
async fn pending_notice(app: &Router, path: &str) -> Option<String> {
    let req = Request::builder()
        .uri(format!("/api/chats/{path}"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), 200, "{path}");
    response
        .headers()
        .get("x-viewer-pending-media-hidden")
        .map(|value| value.to_str().unwrap().to_owned())
}

async fn check_archive(db: &Database) {
    let full = app(db, false);
    let limited = app(db, true);
    let page = read(&full, "").await;
    assert_eq!(page.as_array().unwrap().len(), 4);
    assert_eq!(page[0]["raw_data"], json!({}));
    assert_eq!(page[1]["version_count"], 1);
    let reply = &page[2];
    assert_eq!(reply["date"], "2024-03-10T05:00:00");
    assert_eq!(reply["reply_to_text"], "Sample % text");
    assert_eq!(reply["reply_to_media_title"], "Cafe");
    assert_eq!(reply["reply_to_sender_name"], "Sample");
    assert_eq!(reply["sender_account_id"], Value::Null);
    assert_eq!(
        reply["raw_data"]["entities"][0]["document_id"],
        "9007199254740993"
    );
    assert_eq!(reply["media"]["url"], "/media/sample-room/2_voice?v=3");
    assert_eq!(
        reply["media"]["transcript"]["turns"],
        json!([{"speaker":1,"text":"A B"},{"speaker":2,"text":"C"}])
    );
    assert_eq!(
        reply["reactions"],
        json!([{"emoji":"a","count":1,"user_ids":[11]}])
    );
    let history = &reply["reaction_history"];
    assert_eq!(history[0]["observed_at"], "2024-03-10T06:00:00");
    assert_eq!(history[1]["observed_at"], "2024-03-10T06:00:00.000001");
    assert_eq!(
        reply["removed_reactions"][0]["back_at"],
        "2024-03-10T06:00:00.000001"
    );
    assert_eq!(reply["snapshots"]["poll"]["count"], 2);
    assert_eq!(reply["snapshots"]["poll"]["payload"]["votes"], 2);
    let pinned = get(&full, "sample-room/pinned", 200).await;
    assert_eq!(pinned.as_array().unwrap().len(), 2);
    assert!(pinned[0].get("version_count").is_none());
    let edited = read(&full, "?edited_only=true&deleted_only=1&topic_id=8").await;
    assert_eq!(edited.as_array().unwrap().len(), 1);
    assert_eq!(edited[0]["id"], 3);
    assert_eq!(
        read(
            &full,
            "?before_date=2024-03-10T06:00:00%2B01:00&before_id=3&offset=7"
        )
        .await[0]["id"],
        2
    );
    assert_eq!(
        read(&full, "?after_id=1&before_id=1&limit=2").await[0]["id"],
        3
    );
    assert_eq!(read(&full, "?before_id=2").await[0]["id"], 1);
    assert_eq!(read(&full, "?offset=1&limit=1").await[0]["id"], 3);
    assert_eq!(
        read(&full, "/search-count?q=sample").await,
        json!({"count":2})
    );
    assert_eq!(
        read(&full, "/search-count?q=need").await,
        json!({"count":2})
    );
    assert_eq!(
        read(
            &full,
            "/search-count?q=need&deleted_only=1&edited_only=true"
        )
        .await,
        json!({"count":1})
    );
    assert_eq!(
        read(&full, "?search=need&topic_id=1").await[0]["matched_in"],
        "transcript"
    );
    assert_eq!(
        read(&full, "?search=sample").await[0]["matched_in"],
        "message"
    );
    assert_eq!(read(&full, "/search-count?q=%25").await, json!({"count":1}));
    assert_eq!(
        read(&limited, "/search-count?q=need").await,
        json!({"count":0})
    );
    let redacted = read(&limited, "?before_id=3").await;
    let media = &redacted[0]["media"];
    assert!(
        media["url"].is_null() && media["file_path"].is_null() && media.get("transcript").is_none()
    );
    assert_eq!(media["no_download"], true);
    assert!(redacted[0]["raw_data"]["contact"].get("vcard").is_none());
    let versions = read(&full, "/3/versions").await;
    assert_eq!(versions[0]["media"][0]["url"], "/media/sample-room/3_v2");
    assert_eq!(
        versions[0]["entities"][0]["document_id"],
        "9007199254740993"
    );
    assert_eq!(versions[1]["media_only"], true);
    assert!(versions[1]["media"][0].get("file_path").is_none());
    assert_eq!(
        read(&limited, "/3/versions?limit=1").await[0]["media"][0]["downloaded"],
        false
    );
    assert_eq!(read(&full, "/2/versions").await, json!([]));
    assert_eq!(
        read(&full, "/dates?month=2024-03&timezone=America/New_York").await["dates"],
        json!(["2024-03-09", "2024-03-10", "2024-03-11"])
    );
    let date = read(
        &full,
        "/by-date?date=2024-03-10&timezone=America/New_York&topic_id=1",
    )
    .await;
    assert_eq!(date["id"], 2);
    assert!(date.get("snapshots").is_none());
    assert_eq!(
        read(&full, "/by-date?date=2025-01-01&timezone=UTC").await["id"],
        4
    );
    get(&full, "empty/messages/by-date?date=2024-01-01", 404).await;

    // Viewer filters on both backends. Message 4 holds malformed raw_data and
    // message 2 an actionable pending file; the defaults hide nothing.
    assert_eq!(ids(&read(&full, "?hide_service=1").await), [4, 3, 2, 1]);
    assert_eq!(
        ids(&read(&full, "?hide_pending_media=1&hide_service=1").await),
        [4, 3, 1]
    );
    assert_eq!(
        read(
            &full,
            "/search-count?q=sample&hide_pending_media=1&hide_service=1"
        )
        .await,
        json!({"count":1})
    );
    assert_eq!(
        pending_notice(&full, "sample-room/messages?hide_pending_media=1")
            .await
            .as_deref(),
        Some("1")
    );
    assert_eq!(pending_notice(&full, "sample-room/messages").await, None);
    assert_eq!(
        ids(&get(&full, "sample-room/pinned?hide_pending_media=1", 200).await),
        [2, 2]
    );
}

#[tokio::test]
async fn sqlite_archive() {
    let db = sqlite().await;
    check_archive(&db).await;
    check_composite_jump_cursor(&db).await;
}

async fn check_composite_jump_cursor(db: &Database) {
    let sql = "INSERT INTO messages(account_id,chat_id,id,date,is_pinned,is_outgoing) VALUES
        (1,7,20,'2024-03-10 05:00:00',0,0),
        (1,7,21,'2024-03-10 03:00:00',0,0),
        (1,7,22,'2024-03-10 04:00:00',0,0),
        (1,7,23,'2024-03-10 06:00:00',0,0)";
    match db {
        Database::Sqlite(pool) => {
            sqlx::raw_sql(sql).execute(pool).await.unwrap();
        }
        Database::Postgres(pool) => {
            sqlx::raw_sql(sql).execute(pool).await.unwrap();
        }
    }
    let viewer = app(db, false);
    let older = read(
        &viewer,
        "?before_date=2024-03-10T05:00:00&before_id=21&limit=10",
    )
    .await;
    assert_eq!(ids(&older), [20, 3, 2, 1, 22, 21]);
    let newer = read(
        &viewer,
        "?after_date=2024-03-10T05:00:00&after_id=20&limit=10",
    )
    .await;
    assert_eq!(ids(&newer), [4, 23]);
    // A date alone pages forward in the same order.
    let dated = read(&viewer, "?after_date=2024-03-10T05:00:00&limit=10").await;
    assert_eq!(ids(&dated), [4, 23]);
}

#[tokio::test]
async fn bare_seconds_advance_past_a_full_page_of_ties() {
    let db = sqlite().await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "WITH RECURSIVE seq(n) AS (SELECT 400 UNION ALL SELECT n+1 FROM seq WHERE n<450)
         INSERT INTO messages(account_id,chat_id,id,date,reply_to_top_id,is_pinned,is_outgoing)
         SELECT 1,7,n,'2024-03-10 05:00:00',4,0,0 FROM seq",
    )
    .execute(pool)
    .await
    .unwrap();
    let viewer = app(&db, false);
    let first = read(&viewer, "?topic_id=4&limit=50").await;
    let rows = first.as_array().unwrap();
    assert_eq!(rows.len(), 50);
    for (row, id) in rows.iter().zip((401..=450).rev()) {
        assert_eq!(row["id"], id);
    }
    let last = rows.last().unwrap();
    let older = read(
        &viewer,
        &format!(
            "?topic_id=4&limit=50&before_date={}&before_id={}",
            last["date"].as_str().unwrap(),
            last["id"]
        ),
    )
    .await;
    assert_eq!(older.as_array().unwrap().len(), 1);
    assert_eq!(older[0]["id"], 400);
}

#[tokio::test]
async fn mixed_precision_orders_by_instant_then_id_across_pages() {
    let db = sqlite().await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "INSERT INTO messages(account_id,chat_id,id,date,reply_to_top_id,is_pinned,is_outgoing) VALUES
         (1,7,9,'2024-03-10 05:00:00.000001',4,0,0),
         (1,7,10,'2024-03-10 05:00:00.100000',4,0,0),
         (1,7,11,'2024-03-10 05:00:00.10',4,0,0),
         (1,7,12,'2024-03-10 05:00:00.1',4,0,0),
         (1,7,13,'2024-03-10 05:00:00.100001',4,0,0),
         (1,7,14,'2024-03-10 05:00:00.000000',4,0,0),
         (1,7,15,'2024-03-10 05:00:00',4,0,0)",
    ).execute(pool).await.unwrap();
    let viewer = app(&db, false);
    let mut path = "?topic_id=4&limit=2".to_owned();
    for expected in [13_i64, 12, 11, 10, 9, 15, 14].chunks(2) {
        let page = read(&viewer, &path).await;
        let rows = page.as_array().unwrap();
        let ids: Vec<_> = rows.iter().map(|r| r["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, expected);
        let last = rows.last().unwrap();
        path = format!(
            "?topic_id=4&limit=2&before_date={}&before_id={}&offset=5",
            last["date"].as_str().unwrap(),
            last["id"]
        );
    }
    assert_eq!(read(&viewer, &path).await, json!([]));
    assert_eq!(
        read(&viewer, "?topic_id=4&offset=2&limit=1").await[0]["id"],
        11
    );
    assert_eq!(
        read(
            &viewer,
            "?topic_id=4&before_date=2024-03-10T05:00:00.100000"
        )
        .await[0]["id"],
        9
    );
}

// A date stored with a T sorts after every date of its day that has a space.
#[tokio::test]
async fn a_t_in_a_stored_date_hides_no_message() {
    let db = sqlite().await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "INSERT INTO messages(account_id,chat_id,id,date,reply_to_top_id,is_pinned,is_outgoing) VALUES
         (1,7,10,'2024-03-10 01:00:00',4,0,0),
         (1,7,11,'2024-03-10T02:00:00.100000',4,0,0),
         (1,7,12,'2024-03-10 03:00:00',4,0,0),
         (1,7,13,'2024-03-10T04:00:00',4,0,0),
         (1,7,14,'2024-03-10 05:00:00',4,0,0)",
    )
    .execute(pool)
    .await
    .unwrap();
    let viewer = app(&db, false);
    // The two halves of a jump to 11: the older one holds the target.
    let older = "?topic_id=4&before_date=2024-03-10T02:00:00.100000&before_id=12";
    assert_eq!(ids(&read(&viewer, older).await), [11, 10]);
    let newer = "?topic_id=4&after_date=2024-03-10T02:00:00.100000&after_id=11";
    assert_eq!(ids(&read(&viewer, newer).await), [14, 13, 12]);
    // Backward from the newest message, page by page.
    let mut path = "?topic_id=4&limit=2".to_owned();
    let mut seen = Vec::new();
    loop {
        let page = read(&viewer, &path).await;
        let Some(last) = page.as_array().unwrap().last() else {
            break;
        };
        seen.extend(ids(&page));
        path = format!(
            "?topic_id=4&limit=2&before_date={}&before_id={}",
            last["date"].as_str().unwrap(),
            last["id"]
        );
    }
    assert_eq!(seen, [14, 13, 12, 11, 10]);
}

#[tokio::test]
async fn calendar_includes_bare_midnights_on_both_sides_of_dst() {
    let db = sqlite().await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "INSERT INTO messages(account_id,chat_id,id,date,reply_to_top_id,is_pinned,is_outgoing) VALUES
         (1,7,10,'2024-03-10 05:00:00',4,0,0),
         (1,7,11,'2024-03-11 03:59:59.999999',4,0,0),
         (1,7,12,'2024-03-11 04:00:00',4,0,0)",
    ).execute(pool).await.unwrap();
    let viewer = app(&db, false);
    let params = "topic_id=4&timezone=America/New_York";
    let month = read(&viewer, &format!("/dates?month=2024-03&{params}")).await;
    assert_eq!(month["dates"], json!(["2024-03-10", "2024-03-11"]));
    for (day, id) in [(10, 10), (11, 12)] {
        let row = read(&viewer, &format!("/by-date?date=2024-03-{day}&{params}")).await;
        assert_eq!(row["id"], id);
    }
    let utc = read(&viewer, "/dates?month=2024-03&topic_id=4&timezone=utc").await;
    assert_eq!(utc["timezone"], "UTC");
    assert_eq!(
        read(&viewer, "/by-date?date=2024-03-11&topic_id=4&timezone=utc").await["id"],
        11
    );
}

#[tokio::test]
#[ignore = "requires an empty disposable PostgreSQL database on a dedicated Unix socket"]
async fn postgres_archive() {
    let socket = std::env::var("TA_MESSAGES_TEST_SOCKET").unwrap();
    let opts = sqlx::postgres::PgConnectOptions::new()
        .socket(socket)
        .username("fixture")
        .database("messages_test");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_with(opts)
        .await
        .unwrap();
    let db = Database::Postgres(pool.clone());
    db.migrate().await.unwrap();
    sqlx::raw_sql(DATA).execute(&pool).await.unwrap();
    check_archive(&db).await;
    check_composite_jump_cursor(&db).await;
}

#[tokio::test]
async fn validation_and_denial() {
    let db = sqlite().await;
    let viewer = app(&db, false);
    get(&router(&db), "sample-room/messages", 401).await;
    for suffix in [
        "messages?limit=bad",
        "messages/dates",
        "messages/by-date",
        "messages/search-count",
        "messages/bad/versions",
        "pinned",
    ] {
        let denied = get(&viewer, &format!("other-room/{suffix}"), 404).await;
        assert_eq!(denied, json!({"detail":"Chat not found"}));
    }
    get(&viewer, "7/messages", 404).await;
    let errors = get(
        &viewer,
        "sample-room/messages?limit=0&offset=-1&edited_only=maybe",
        422,
    )
    .await;
    assert_eq!(errors["detail"].as_array().unwrap().len(), 3);
    let dates = get(&viewer, "sample-room/messages/dates", 422).await;
    assert_eq!(
        dates["detail"][1],
        json!({"type":"missing","loc":["query","timezone"],"msg":"Field required","input":null})
    );
    let path = get(&viewer, "sample-room/messages/bad/versions", 422).await;
    assert_eq!(path["detail"][0]["loc"], json!(["path", "message_id"]));
    get(&viewer, "sample-room/messages?before_date=bad", 400).await;
    get(
        &viewer,
        "sample-room/messages/dates?month=2024-3&timezone=UTC",
        400,
    )
    .await;
    get(&viewer, "sample-room/messages/by-date?date=0001-01-01", 400).await;
    get(
        &viewer,
        "sample-room/messages/by-date?date=2024-01-01&timezone=Invalid/Zone",
        400,
    )
    .await;
    get(
        &viewer,
        &format!("sample-room/messages/search-count?q={}", "x".repeat(501)),
        422,
    )
    .await;
}

#[tokio::test]
async fn unindexed_literal_search() {
    let db = sqlite().await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::query("DROP TABLE messages_fts")
        .execute(pool)
        .await
        .unwrap();
    let viewer = app(&db, false);
    assert_eq!(
        read(&viewer, "/search-count?q=AmPlE").await,
        json!({"count":2})
    );
    assert_eq!(read(&viewer, "?search=%20%25%20").await[0]["id"], 1);
    assert_eq!(
        read(&viewer, "/search-count?q=needle").await,
        json!({"count":0})
    );
}

#[tokio::test]
async fn bounded_history_preserves_old_drop_and_return() {
    let db = sqlite().await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql("WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<25)
        INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,previous_count,observed_at)
        SELECT 1,7,2,'a',n+1,n,'2024-03-10 08:00:00' FROM seq;
        INSERT INTO reactions(account_id,chat_id,message_id,emoji,user_id,count,removed_at)
        VALUES(1,7,2,'b',30,2,'2024-03-10 08:10:00');").execute(pool).await.unwrap();
    let page = read(&app(&db, false), "?before_id=3&limit=1").await;
    let row = &page[0];
    assert_eq!(row["reaction_history"].as_array().unwrap().len(), 22);
    assert_eq!(row["reaction_history_omitted"], 5);
    assert_eq!(row["removed_reactions"][0]["emoji"], "b");
    assert_eq!(
        row["removed_reactions"][1]["back_at"],
        "2024-03-10T06:00:00.000001"
    );
}

#[tokio::test]
async fn sender_badge_ignores_display_chat_ids() {
    let db = sqlite().await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    // Account 2 sent this message but holds only chat 7, outside the display filter.
    sqlx::query(
        "INSERT INTO messages(account_id,chat_id,id,sender_id,date,is_pinned,is_outgoing)
         VALUES(1,8,1,70,'2024-03-10 05:00:00',0,0)",
    )
    .execute(pool)
    .await
    .unwrap();
    for (role, refs, expected) in [
        ("master", None, json!(2)),
        ("viewer", Some(r#"["empty","other-room"]"#), json!(2)),
        ("viewer", Some(r#"["empty"]"#), Value::Null),
    ] {
        let app = router(&db).layer(Extension(Principal {
            username: role.into(),
            role: role.into(),
            no_download: false,
            scope: ChatScope::from_columns([8], None, refs, false),
        }));
        let page = get(&app, "empty/messages", 200).await;
        assert_eq!(page[0]["sender_account_id"], expected, "{role} {refs:?}");
        get(&app, "other-room/messages", 404).await;
    }
}

#[tokio::test]
async fn sender_badge_uses_account_grants_before_chat_refs() {
    let db = sqlite().await;
    for (accounts, refs, expected) in [
        ("[1,2]", r#"["sample-room"]"#, json!(2)),
        ("[1]", r#"["sample-room","other-room"]"#, Value::Null),
    ] {
        let viewer = router(&db).layer(Extension(Principal {
            username: "viewer".into(),
            role: "viewer".into(),
            no_download: false,
            scope: ChatScope::from_columns([], Some(accounts), Some(refs), false),
        }));
        let page = read(&viewer, "?before_id=3&limit=1").await;
        assert_eq!(page[0]["sender_account_id"], expected);
        get(&viewer, "other-room/messages", 404).await;
    }
}

#[tokio::test]
async fn sender_badge_resolves_duplicate_owners_before_masking() {
    let db = sqlite().await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::query("INSERT INTO accounts(id,telegram_user_id) VALUES(3,70)")
        .execute(pool)
        .await
        .unwrap();
    for (accounts, expected) in [("[1,2,3]", json!(3)), ("[1,2]", Value::Null)] {
        let viewer = router(&db).layer(Extension(Principal {
            username: "viewer".into(),
            role: "viewer".into(),
            no_download: false,
            scope: ChatScope::from_columns([], Some(accounts), None, false),
        }));
        let page = read(&viewer, "?before_id=3&limit=1").await;
        assert_eq!(page[0]["sender_account_id"], expected);
    }
}

#[tokio::test]
async fn direct_ref_and_sender_entitlements_are_independent() {
    let db = sqlite().await;
    let user = Principal {
        username: "viewer".into(),
        role: "viewer".into(),
        no_download: false,
        scope: ChatScope::from_columns([], Some("[1,2]"), None, false),
    };
    let both = router(&db).layer(Extension(user.clone()));
    let page = read(&both, "?before_id=3&limit=1").await;
    assert_eq!(page[0]["sender_account_id"], 2);
    let other = get(&both, "other-room/messages", 200).await;
    assert_eq!(other[0]["text"], "Other");
    assert_eq!(other[0]["media"]["id"], "2_file");
    for grant in ["[]", "invalid", "[2]"] {
        let scope = ChatScope::from_columns([], Some(grant), None, false);
        let viewer = router(&db).layer(Extension(Principal {
            scope,
            ..user.clone()
        }));
        get(&viewer, "sample-room/messages", 404).await;
    }
}

// Viewer filters: rows of the otherwise empty chat (account 1, chat 8).
async fn filter_message(db: &Database, id: i64, raw_data: Option<&str>) {
    let Database::Sqlite(pool) = db else {
        unreachable!()
    };
    sqlx::query(
        "INSERT INTO messages(account_id,chat_id,id,date,raw_data,is_pinned,is_outgoing)
         VALUES(1,8,$1,$2,$3,0,0)",
    )
    .bind(id)
    .bind(format!("2024-01-01 00:{id:02}:00"))
    .bind(raw_data)
    .execute(pool)
    .await
    .unwrap();
}

async fn filter_media(
    db: &Database,
    id: &str,
    message_id: i64,
    kind: &str,
    downloaded: bool,
    attempts: i64,
    skip: Option<&str>,
) {
    let Database::Sqlite(pool) = db else {
        unreachable!()
    };
    sqlx::query(
        "INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded,download_attempts,skip_reason)
         VALUES(1,8,$1,$2,$3,$4,$5,$6)",
    )
    .bind(message_id)
    .bind(id)
    .bind(kind)
    .bind(i64::from(downloaded))
    .bind(attempts)
    .bind(skip)
    .execute(pool)
    .await
    .unwrap();
}

async fn visible(db: &Database, query: &str) -> Vec<i64> {
    let page = get(
        &app(db, false),
        &format!("empty/messages?limit=500{query}"),
        200,
    )
    .await;
    let mut ids: Vec<i64> = page
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_i64().unwrap())
        .collect();
    ids.sort_unstable();
    ids
}

#[tokio::test]
async fn pending_media_filter_off_returns_every_message() {
    let db = sqlite().await;
    for id in 1..=4 {
        filter_message(&db, id, None).await;
    }
    filter_media(&db, "msg_2_video", 2, "video", false, 0, None).await;

    assert_eq!(visible(&db, "").await, vec![1, 2, 3, 4]);
    assert_eq!(
        visible(&db, "&hide_pending_media=0").await,
        vec![1, 2, 3, 4]
    );
}

#[tokio::test]
async fn pending_media_filter_hides_only_actionable_rows() {
    let db = sqlite().await;
    for id in 1..=7 {
        filter_message(&db, id, None).await;
    }
    // No media row: plain text stays visible.
    // Pending, attempts left: hidden.
    filter_media(&db, "msg_2_video", 2, "video", false, 0, None).await;
    // Downloaded: visible regardless of the old attempt counter.
    filter_media(&db, "msg_3_photo", 3, "photo", true, 2, None).await;
    // Terminal operator/filter decision: visible, never redownloaded.
    filter_media(&db, "msg_4_doc", 4, "document", false, 1, Some("oversize")).await;
    // Metadata-only kind: no file, visible.
    filter_media(&db, "msg_5_poll", 5, "poll", false, 0, None).await;
    // Attempt cap reached: terminal for the sweep, visible.
    filter_media(&db, "msg_6_video", 6, "video", false, 5, None).await;
    // One attempt left: still actionable, hidden.
    filter_media(&db, "msg_7_video", 7, "video", false, 4, None).await;

    assert_eq!(
        visible(&db, "&hide_pending_media=1").await,
        vec![1, 3, 4, 5, 6]
    );
}

#[tokio::test]
async fn pending_media_filter_checks_every_media_row_of_a_message() {
    let db = sqlite().await;
    for id in 1..=4 {
        filter_message(&db, id, None).await;
    }
    // One finished file and one actionable file: hidden.
    filter_media(&db, "msg_2_photo", 2, "photo", true, 0, None).await;
    filter_media(&db, "msg_2_video", 2, "video", false, 0, None).await;
    // Every row is finished: visible.
    filter_media(&db, "msg_3_photo", 3, "photo", true, 0, None).await;
    filter_media(&db, "msg_3_doc", 3, "document", true, 0, None).await;
    // Metadata-only plus an actionable row: hidden.
    filter_media(&db, "msg_4_poll", 4, "poll", false, 0, None).await;
    filter_media(&db, "msg_4_video", 4, "video", false, 0, None).await;

    assert_eq!(visible(&db, "&hide_pending_media=true").await, vec![1, 3]);
}

#[tokio::test]
async fn pending_media_filter_keeps_search_count_aligned() {
    let db = sqlite().await;
    for id in 1..=3 {
        filter_message(&db, id, None).await;
    }
    filter_media(&db, "msg_2_video", 2, "video", false, 0, None).await;
    let viewer = app(&db, false);
    assert_eq!(
        get(&viewer, "empty/messages/search-count", 200).await,
        json!({"count":3})
    );
    assert_eq!(
        get(
            &viewer,
            "empty/messages/search-count?hide_pending_media=1",
            200
        )
        .await,
        json!({"count":2})
    );
}

#[tokio::test]
async fn service_filter_off_returns_service_messages() {
    let db = sqlite().await;
    filter_message(&db, 1, Some(r#"{"action_type":"chat_add_user"}"#)).await;
    filter_message(&db, 2, None).await;
    filter_message(&db, 3, Some(r#"{"foo":"bar"}"#)).await;

    assert_eq!(visible(&db, "").await, vec![1, 2, 3]);
    assert_eq!(visible(&db, "&hide_service=false").await, vec![1, 2, 3]);
}

#[tokio::test]
async fn service_filter_hides_only_action_type_rows() {
    let db = sqlite().await;
    filter_message(&db, 1, None).await;
    filter_message(&db, 2, Some(r#"{"action_type":"chat_joined_by_request"}"#)).await;
    filter_message(&db, 3, Some(r#"{"foo":"bar"}"#)).await;
    filter_message(&db, 4, Some("{}")).await;
    filter_message(&db, 5, Some(r#"{"action_type":null}"#)).await;
    filter_message(
        &db,
        6,
        Some(r#"{"action_type":"chat_add_user","from_id":7}"#),
    )
    .await;
    // A valid JSON array has no object key: the action type reads as NULL.
    filter_message(&db, 7, Some("[]")).await;

    assert_eq!(visible(&db, "&hide_service=1").await, vec![1, 3, 4, 5, 7]);
}

#[tokio::test]
async fn service_and_pending_filters_compose() {
    let db = sqlite().await;
    filter_message(&db, 1, None).await;
    filter_message(&db, 2, None).await;
    filter_media(&db, "msg_2_video", 2, "video", false, 0, None).await;
    filter_message(&db, 3, Some(r#"{"action_type":"chat_joined_by_link"}"#)).await;
    filter_message(&db, 4, Some(r#"{"action_type":"chat_add_user"}"#)).await;
    filter_media(&db, "msg_4_video", 4, "video", false, 0, None).await;
    filter_message(&db, 5, None).await;
    filter_media(&db, "msg_5_photo", 5, "photo", true, 0, None).await;
    filter_message(&db, 6, None).await;
    filter_message(&db, 7, Some("{}")).await;
    filter_message(&db, 8, Some(r#"{"foo":"bar"}"#)).await;

    // Service only: 3 and 4 have action_type; 2 is an ordinary pending row.
    assert_eq!(
        visible(&db, "&hide_service=1").await,
        vec![1, 2, 5, 6, 7, 8]
    );
    // Pending only: 2 and 4 wait for media; 3 is a service row with no media.
    assert_eq!(
        visible(&db, "&hide_pending_media=1").await,
        vec![1, 3, 5, 6, 7, 8]
    );
    // Both: only the ordinary, terminal or non-service rows remain.
    assert_eq!(
        visible(&db, "&hide_pending_media=1&hide_service=1").await,
        vec![1, 5, 6, 7, 8]
    );
}

#[tokio::test]
async fn service_filter_reads_only_valid_string_action_types() {
    let db = sqlite().await;
    for (id, raw) in [
        (1, None),
        (2, Some(r#"{"action_type":"chat_add_user"}"#)),
        // Malformed text never reaches the JSON parser.
        (3, Some("bad json")),
        (4, Some(r#"{"action_type":"chat_add_user""#)),
        (5, Some("")),
        // Valid JSON whose action type is not a non-empty string.
        (6, Some(r#"{"action_type":5}"#)),
        (7, Some(r#"{"action_type":{"kind":"chat_add_user"}}"#)),
        (8, Some(r#"{"action_type":true}"#)),
        (9, Some(r#"{"action_type":["chat_add_user"]}"#)),
        (10, Some(r#"{"action_type":""}"#)),
        (11, Some(r#""chat_add_user""#)),
        (12, Some(r#"{"nested":{"action_type":"chat_add_user"}}"#)),
        (
            13,
            Some(r#"{"action_type":"chat_joined_by_link","from_id":7}"#),
        ),
    ] {
        filter_message(&db, id, raw).await;
    }
    let all: Vec<i64> = (1..=13).collect();
    assert_eq!(visible(&db, "").await, all);
    let shown: Vec<i64> = all.into_iter().filter(|id| ![2, 13].contains(id)).collect();
    assert_eq!(visible(&db, "&hide_service=1").await, shown);
    assert_eq!(
        get(
            &app(&db, false),
            "empty/messages/search-count?hide_service=1",
            200
        )
        .await,
        json!({"count":11})
    );
}

#[tokio::test]
async fn pending_media_filter_leaves_untyped_rows_visible() {
    let db = sqlite().await;
    for id in 1..=3 {
        filter_message(&db, id, None).await;
    }
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    // The capture's retry and /api/status select `type NOT IN (...)`, which
    // never matches NULL, so this row is never fetched.
    sqlx::raw_sql(
        "INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded,download_attempts)
         VALUES(1,8,2,'untyped',NULL,0,0)",
    )
    .execute(pool)
    .await
    .unwrap();
    let viewer = app(&db, false);
    assert_eq!(visible(&db, "&hide_pending_media=1").await, [1, 2, 3]);
    assert_eq!(
        pending_notice(&viewer, "empty/messages?hide_pending_media=1").await,
        None
    );
    filter_media(&db, "msg_3_video", 3, "video", false, 0, None).await;
    assert_eq!(visible(&db, "&hide_pending_media=1").await, [1, 2]);
}

#[tokio::test]
async fn pending_media_notice_needs_the_filter_and_an_actionable_row() {
    let db = sqlite().await;
    for id in 1..=3 {
        filter_message(&db, id, None).await;
    }
    // Terminal rows only: nothing is hidden, so no notice.
    filter_media(&db, "msg_1_photo", 1, "photo", true, 0, None).await;
    filter_media(&db, "msg_2_doc", 2, "document", false, 0, Some("oversize")).await;
    filter_media(&db, "msg_3_video", 3, "video", false, 5, None).await;
    let viewer = app(&db, false);
    let on = "empty/messages?hide_pending_media=1";
    assert_eq!(pending_notice(&viewer, on).await, None);
    filter_message(&db, 4, None).await;
    filter_media(&db, "msg_4_poll", 4, "poll", false, 0, None).await;
    assert_eq!(pending_notice(&viewer, on).await, None);
    filter_message(&db, 5, None).await;
    filter_media(&db, "msg_5_video", 5, "video", false, 0, None).await;
    assert_eq!(pending_notice(&viewer, on).await.as_deref(), Some("1"));
    // The header follows the request, never the data alone.
    assert_eq!(pending_notice(&viewer, "empty/messages").await, None);
    assert_eq!(
        pending_notice(
            &viewer,
            "empty/messages?hide_pending_media=0&hide_service=1"
        )
        .await,
        None
    );
    assert_eq!(
        pending_notice(
            &viewer,
            "empty/messages?hide_service=1&hide_pending_media=1"
        )
        .await
        .as_deref(),
        Some("1")
    );
    // The notice is per chat: a topic or cursor that hides nothing still
    // carries it, because the notice prints no number.
    assert_eq!(
        pending_notice(&viewer, "empty/messages?hide_pending_media=1&before_id=2")
            .await
            .as_deref(),
        Some("1")
    );
}

#[tokio::test]
async fn filters_apply_to_cursor_poll_and_search_count() {
    let db = sqlite().await;
    for id in 1..=8 {
        let raw = (id % 4 == 0).then_some(r#"{"action_type":"chat_add_user"}"#);
        filter_message(&db, id, raw).await;
    }
    for id in [3, 6] {
        filter_media(&db, &format!("msg_{id}_video"), id, "video", false, 0, None).await;
    }
    let viewer = app(&db, false);
    let on = "hide_pending_media=1&hide_service=1";
    let page = |query: String| {
        let viewer = viewer.clone();
        async move { ids(&get(&viewer, &format!("empty/messages?{query}"), 200).await) }
    };
    // Newest first; 3 and 6 wait for media, 4 and 8 are service rows.
    assert_eq!(page(format!("{on}&limit=2")).await, [7, 5]);
    assert_eq!(page(format!("{on}&limit=2&offset=2")).await, [2, 1]);
    assert_eq!(page(format!("{on}&before_id=5")).await, [2, 1]);
    assert_eq!(
        page(format!("{on}&before_date=2024-01-01T00:05:00&before_id=5")).await,
        [2, 1]
    );
    assert_eq!(
        page(format!("{on}&before_date=2024-01-01T00:07:00")).await,
        [5, 2, 1]
    );
    // The poll for newer rows returns them oldest last, like the plain page.
    assert_eq!(page(format!("{on}&after_id=2")).await, [7, 5]);
    assert_eq!(page(format!("{on}&after_id=2&limit=1")).await, [5]);
    assert_eq!(page("after_id=2&limit=3".into()).await, [5, 4, 3]);
    assert_eq!(
        get(&viewer, &format!("empty/messages/search-count?{on}"), 200).await,
        json!({"count":4})
    );
    assert_eq!(
        get(&viewer, "empty/messages/search-count?hide_service=1", 200).await,
        json!({"count":6})
    );
}

#[tokio::test]
async fn filter_flags_follow_the_boolean_contract() {
    let db = sqlite().await;
    let viewer = app(&db, false);
    for path in [
        "empty/messages?hide_pending_media=maybe&hide_service=2",
        "empty/messages/search-count?hide_pending_media=maybe&hide_service=2",
    ] {
        let errors = get(&viewer, path, 422).await;
        let locs: Vec<_> = errors["detail"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["loc"][1].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(locs, ["hide_pending_media", "hide_service"], "{path}");
    }
    for value in ["true", "on", "YES", "1", "false", "off", "0"] {
        get(
            &viewer,
            &format!("empty/messages?hide_pending_media={value}&hide_service={value}"),
            200,
        )
        .await;
    }
}

#[tokio::test]
async fn explicit_jumps_ignore_the_filters() {
    let db = sqlite().await;
    filter_message(&db, 1, Some(r#"{"action_type":"chat_add_user"}"#)).await;
    filter_media(&db, "msg_1_video", 1, "video", false, 0, None).await;
    let viewer = app(&db, false);
    // The calendar jump lands on the message whatever the switches say, and
    // never validates them.
    for flags in ["hide_pending_media=1&hide_service=1", "hide_service=maybe"] {
        let row = get(
            &viewer,
            &format!("empty/messages/by-date?date=2024-01-01&timezone=UTC&{flags}"),
            200,
        )
        .await;
        assert_eq!(row["id"], 1, "{flags}");
    }
    // A jump to a message asks for its window without the switches.
    assert_eq!(
        ids(&get(&viewer, "empty/messages?after_id=0&limit=1", 200).await),
        [1]
    );
    assert_eq!(
        visible(&db, "&hide_pending_media=1&hide_service=1").await,
        Vec::<i64>::new()
    );
}

// F014: the page parameters read integers like every other viewer route.
#[tokio::test]
async fn integer_params_use_the_shared_python_rule() {
    let db = sqlite().await;
    let viewer = app(&db, false);
    assert_eq!(ids(&read(&viewer, "?limit=1_0").await), [4, 3, 2, 1]);
    assert_eq!(ids(&read(&viewer, "?limit=0_1").await), [4]);
    assert_eq!(
        ids(&read(&viewer, "?limit=2.0&offset=1_0").await),
        [] as [i64; 0]
    );
    for bad in ["_10", "1__0", "10_", "1.5"] {
        let errors = get(&viewer, &format!("sample-room/messages?limit={bad}"), 422).await;
        assert_eq!(errors["detail"][0]["type"], "int_parsing", "{bad}");
        assert_eq!(
            errors["detail"][0]["loc"],
            json!(["query", "limit"]),
            "{bad}"
        );
        assert_eq!(errors["detail"][0]["input"], bad, "{bad}");
    }
    let path = get(&viewer, "sample-room/messages/1__0/versions", 422).await;
    assert_eq!(path["detail"][0]["loc"], json!(["path", "message_id"]));
    assert_eq!(path["detail"][0]["type"], "int_parsing");
    for url in [
        "sample-room/messages?limit=99999999999999999999",
        "sample-room/messages/1/versions?limit=99999999999999999999",
    ] {
        let overflow = get(&viewer, url, 422).await;
        assert_eq!(overflow["detail"][0]["type"], "less_than_equal", "{url}");
        assert_eq!(
            overflow["detail"][0]["loc"],
            json!(["query", "limit"]),
            "{url}"
        );
        assert_eq!(overflow["detail"][0]["ctx"], json!({"le": 500}), "{url}");
    }
}

// F015: a pending media row whose message is gone hides nothing.
#[tokio::test]
async fn pending_media_notice_ignores_orphan_media_rows() {
    let db = sqlite().await;
    filter_message(&db, 1, None).await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    // Legacy archives keep such rows; the upgrade preserves them.
    sqlx::raw_sql(
        "PRAGMA foreign_keys=OFF;
        INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded,download_attempts)
        VALUES(1,8,9,'msg_9_video','video',0,0);
        PRAGMA foreign_keys=ON;",
    )
    .execute(pool)
    .await
    .unwrap();
    let viewer = app(&db, false);
    let on = "empty/messages?hide_pending_media=1";
    assert_eq!(pending_notice(&viewer, on).await, None);
    // A real pending message in another topic still carries the notice.
    sqlx::query(
        "INSERT INTO messages(account_id,chat_id,id,date,is_pinned,is_outgoing,reply_to_top_id)
         VALUES(1,8,2,'2024-01-01 00:02:00',0,0,5)",
    )
    .execute(pool)
    .await
    .unwrap();
    filter_media(&db, "msg_2_video", 2, "video", false, 0, None).await;
    assert_eq!(
        pending_notice(&viewer, &format!("{on}&topic_id=1"))
            .await
            .as_deref(),
        Some("1")
    );
}

#[tokio::test]
async fn deleted_audio_twin_must_match_the_served_chat_and_message() {
    let db = sqlite().await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    filter_message(&db, 1, None).await;
    sqlx::raw_sql(
        "INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded,file_path,content_hash)
         VALUES (1,8,1,'8_1_voice','voice',1,'8/1.ogg','sound'),
                (1,7,1,'8_1_audio_v3','voice',1,'7/1.ogg','sound');
         INSERT INTO media_versions(account_id,chat_id,message_id,media_id,date,captured_at,type,downloaded)
         VALUES (1,7,1,'8_1_audio_v4',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'audio',1);
         INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at,text,idempotency_key)
         VALUES (1,'8_1_audio_v2','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'Deleted twin','sound'),
                (1,'7_1_audio','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'Other chat','sound'),
                (1,'8_10_audio','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'Other message','sound'),
                (1,'801_audio','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'Wrong delimiter','sound'),
                (1,'8_1_audio_v3','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'Other owner','sound'),
                (1,'8_1_audio_v4','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'Other history','sound');",
    )
    .execute(pool)
    .await
    .unwrap();
    let page = get(&app(&db, false), "empty/messages", 200).await;
    assert_eq!(page[0]["media"]["transcript"]["text"], "Deleted twin");
    assert_eq!(page[0]["media"]["transcripts"].as_array().unwrap().len(), 1);
}

// F060: identical audio in another chat never lends its transcript.
#[tokio::test]
async fn transcript_twins_stay_inside_the_served_chat() {
    let db = sqlite().await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    filter_message(&db, 1, None).await;
    sqlx::raw_sql(
        "INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded,file_path,content_hash)
         VALUES (1,8,1,'served','voice',1,'8/served.ogg','same-audio'),
                (1,7,1,'elsewhere','voice',1,'7/elsewhere.ogg','same-audio');
         INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at,text,idempotency_key)
         VALUES (1,'elsewhere','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'Other chat','same-audio');",
    )
    .execute(pool)
    .await
    .unwrap();
    let viewer = app(&db, false);
    let page = get(&viewer, "empty/messages", 200).await;
    assert_eq!(page[0]["media"]["transcript"], Value::Null);
    assert_eq!(page[0]["media"]["transcripts"], json!([]));
    // A twin whose owner survives only in this chat's media_versions still counts.
    sqlx::raw_sql(
        "INSERT INTO media_versions(account_id,chat_id,message_id,media_id,date,captured_at,type,downloaded,file_path)
         VALUES (1,8,1,'replaced','2024-01-01 00:00:00',CURRENT_TIMESTAMP,'voice',1,'8/old.ogg');
         INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at,text,idempotency_key)
         VALUES (1,'replaced','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'Same chat','same-audio');",
    )
    .execute(pool)
    .await
    .unwrap();
    let page = get(&viewer, "empty/messages", 200).await;
    assert_eq!(page[0]["media"]["transcript"]["text"], "Same chat");
    assert_eq!(page[0]["media"]["transcripts"].as_array().unwrap().len(), 1);
}

// F052 follow-on: a sender avatar URL appears only when the sender route's
// account rule (ta_db::AvatarPhotos) admits a cached file.
#[tokio::test]
async fn sender_avatar_urls_follow_the_account_rule() {
    let db = sqlite().await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let root = std::env::temp_dir().join(format!("ta-sender-avatars-{}", std::process::id()));
    let users = root.join("avatars/users");
    std::fs::create_dir_all(&users).unwrap();
    let viewer = router_with_root(&db, &root);
    let urls = |page: Value| {
        page.as_array()
            .unwrap()
            .iter()
            .filter(|row| row["sender_id"] == 70)
            .map(|row| row["sender_avatar_url"].is_string())
            .collect::<Vec<_>>()
    };
    // No record and no sighting: a legacy file counts without a grant.
    std::fs::write(users.join("70.jpg"), b"legacy").unwrap();
    assert_eq!(urls(read(&viewer, "").await), [true, true]);
    // Account 1 saw photo 4; only account 2's photo 9 and the legacy file exist.
    sqlx::raw_sql(
        "INSERT INTO avatar_history(account_id,chat_id,photo_id,seen_at) VALUES
         (1,70,4,'2024-01-01 00:00:00'),(2,70,9,'2024-01-01 00:00:00');",
    )
    .execute(pool)
    .await
    .unwrap();
    std::fs::write(users.join("70_9.jpg"), b"other").unwrap();
    assert_eq!(urls(read(&viewer, "").await), [false, false]);
    std::fs::write(users.join("70_4.jpg"), b"own").unwrap();
    assert_eq!(urls(read(&viewer, "").await), [true, true]);
    std::fs::remove_dir_all(root).unwrap();
}

fn router_with_root(db: &Database, root: &std::path::Path) -> Router {
    ta_viewer_messages::router_with(
        db.clone(),
        ViewerSettings {
            media_root: root.to_owned(),
            ..settings()
        },
    )
    .layer(Extension(Principal {
        username: "viewer".into(),
        role: "viewer".into(),
        scope: ChatScope::from_columns([], None, None, false),
        no_download: false,
    }))
}

// #862, as 9.15.1: an anonymous admin posts as the group, so the group's own
// avatar stands for that sender, under the same account rule as a user's.
// Another chat as sender, or no sender, gets no URL.
#[tokio::test]
async fn a_group_sender_takes_the_groups_avatar_and_no_other_chat_does() {
    let db = sqlite().await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "INSERT INTO chats(account_id,id,ref,type,title,last_synced_message_id,avatar_photo_id)
         VALUES (1,-1000000000009,'sample-group','group','Test Group',0,5);
         INSERT INTO messages(account_id,chat_id,id,sender_id,sender_name,date,text,is_pinned,is_outgoing,is_deleted)
         VALUES (1,-1000000000009,1,-1000000000009,'Test Group','2024-03-10 05:00:00','hi',0,0,0),
                (1,-1000000000009,2,-1000000000008,NULL,'2024-03-10 05:01:00','as a channel',0,0,0),
                (1,-1000000000009,3,NULL,NULL,'2024-03-10 05:02:00','before the fix',0,0,0);",
    )
    .execute(pool)
    .await
    .unwrap();
    let root = std::env::temp_dir().join(format!("ta-group-sender-{}", std::process::id()));
    let chats = root.join("avatars/chats");
    std::fs::create_dir_all(&chats).unwrap();
    std::fs::write(chats.join("-1000000000008_6.jpg"), b"other channel").unwrap();
    let viewer = ta_viewer_messages::router_with(
        db.clone(),
        ViewerSettings {
            media_root: root.clone(),
            ..settings()
        },
    )
    .layer(Extension(Principal {
        username: "viewer".into(),
        role: "viewer".into(),
        scope: ChatScope::from_columns([], None, Some(r#"["sample-group"]"#), false),
        no_download: false,
    }));
    let urls = |page: Value| {
        page.as_array()
            .unwrap()
            .iter()
            .map(|row| {
                (
                    row["id"].as_i64().unwrap(),
                    row["sender_avatar_url"].clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let page = get(&viewer, "sample-group/messages", 200).await;
    assert_eq!(
        urls(page),
        [(3, Value::Null), (2, Value::Null), (1, Value::Null)]
    );
    // Only the photo the account recorded for the group counts.
    std::fs::write(chats.join("-1000000000009_4.jpg"), b"older").unwrap();
    let page = get(&viewer, "sample-group/messages", 200).await;
    assert_eq!(
        urls(page),
        [(3, Value::Null), (2, Value::Null), (1, Value::Null)]
    );
    std::fs::write(chats.join("-1000000000009_5.jpg"), b"group").unwrap();
    let page = get(&viewer, "sample-group/messages", 200).await;
    assert_eq!(
        urls(page),
        [
            (3, Value::Null),
            (2, Value::Null),
            (1, json!("/media/avatar/sample-group/1"))
        ]
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn transcript_page_lookup_matches_legacy_or_query_on_every_branch() {
    let db = sqlite().await;
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    for id in [1, 2, 3, 4, 5, 6, 7, 9] {
        filter_message(&db, id, None).await;
    }
    sqlx::raw_sql(
        "INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded,file_path,content_hash)
         VALUES
           (1,8,1,'8_1_voice','voice',1,'8/1.ogg','h-direct'),
           (1,8,2,'8_2_voice','voice',1,'8/2.ogg','h-pending'),
           (1,8,3,'8_3_voice','voice',1,'8/3.ogg','h-media'),
           (1,8,4,'8_4_voice','voice',1,'8/4.ogg','h-ver'),
           (1,8,5,'8_5_voice','voice',1,'8/5.ogg','h-legacy'),
           (1,8,6,'8_6_voice','voice',1,'8/6.ogg','h-other'),
           (1,8,7,'8_7_voice','voice',1,'8/7.ogg',NULL),
           (1,8,9,'8_9_voice','voice',1,'8/9.ogg','h-media'),
           (1,8,9,'8_9_direct','voice',1,'8/9d.ogg','h-direct'),
           (1,8,9,'8_9_pending','voice',1,'8/9p.ogg','h-pending'),
           (1,7,1,'8_5_audio_v3','voice',1,'7/5.ogg','h-legacy'),
           (1,7,1,'7_6_voice','voice',1,'7/6.ogg','h-other');
         INSERT INTO media_versions(account_id,chat_id,message_id,media_id,date,captured_at,type,downloaded)
         VALUES
           (1,8,4,'8_4_old',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'voice',1),
           (1,7,1,'8_5_audio_v4',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'audio',1),
           (1,7,1,'7_6_old',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'voice',1);
         INSERT INTO media_transcripts(id,account_id,media_id,status,requested_at,created_at,text,idempotency_key)
         VALUES
           (101,1,'8_1_voice','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'direct-old','h-direct'),
           (102,1,'8_1_voice','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'direct-new','h-direct'),
           (103,1,'8_9_direct','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'twin-blocked-by-done','h-direct'),
           (104,1,'8_2_voice','queued',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,NULL,'h-pending'),
           (105,1,'8_9_pending','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'twin-blocked-by-queued','h-pending'),
           (106,1,'8_9_voice','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'media-twin-old','h-media'),
           (107,1,'8_9_voice','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'media-twin-new','h-media'),
           (108,1,'8_9_voice','failed',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,NULL,'h-media'),
           (109,1,'8_4_old','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'version-twin','h-ver'),
           (110,1,'8_5_audio_v2','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'legacy-orphan','h-legacy'),
           (111,1,'7_5_audio','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'wrong-chat-prefix','h-legacy'),
           (112,1,'8_50_audio','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'wrong-msg-prefix','h-legacy'),
           (113,1,'805_audio','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'wrong-delim-prefix','h-legacy'),
           (114,1,'8_5_audio_v3','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'other-chat-media-owner','h-legacy'),
           (115,1,'8_5_audio_v4','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'other-chat-version-owner','h-legacy'),
           (116,1,'7_6_voice','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'other-chat-media','h-other'),
           (117,1,'7_6_old','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'other-chat-ver','h-other'),
           (118,2,'8_6_voice','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'other-account','h-other');",
    )
    .execute(pool)
    .await
    .unwrap();

    // Run the legacy OR query directly as the oracle for messages 1..=7.
    let oracle_rows: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT a.message_id, t.id FROM media a JOIN media_transcripts t ON t.account_id=a.account_id
         AND (a.id=t.media_id OR (t.status='done' AND t.idempotency_key=a.content_hash
             AND NOT EXISTS (SELECT 1 FROM media_transcripts d WHERE d.account_id=a.account_id AND d.media_id=a.id)
             AND (EXISTS (SELECT 1 FROM media o WHERE o.account_id=a.account_id AND o.id=t.media_id
                     AND o.chat_id=a.chat_id)
                 OR EXISTS (SELECT 1 FROM media_versions v WHERE v.account_id=a.account_id
                     AND v.media_id=t.media_id AND v.chat_id=a.chat_id)
                 OR (t.media_id LIKE (a.chat_id || '!_' || a.message_id || '!_%') ESCAPE '!'
                     AND NOT EXISTS (SELECT 1 FROM media o WHERE o.account_id=a.account_id AND o.id=t.media_id)
                     AND NOT EXISTS (SELECT 1 FROM media_versions v WHERE v.account_id=a.account_id
                         AND v.media_id=t.media_id)))))
         WHERE a.account_id=1 AND a.chat_id=8 AND a.message_id IN (1,2,3,4,5,6,7)
         ORDER BY t.id DESC",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    let mut oracle: std::collections::BTreeMap<i64, Vec<i64>> = std::collections::BTreeMap::new();
    for (msg_id, tid) in oracle_rows {
        oracle.entry(msg_id).or_default().push(tid);
    }

    let page = get(&app(&db, false), "empty/messages?limit=20", 200).await;
    let mut actual: std::collections::BTreeMap<i64, Vec<i64>> = std::collections::BTreeMap::new();
    let mut by_msg: std::collections::BTreeMap<i64, Value> = std::collections::BTreeMap::new();
    for row in page.as_array().unwrap() {
        let msg_id = row["id"].as_i64().unwrap();
        if (1..=7).contains(&msg_id) {
            let tids: Vec<i64> = row["media"]["transcripts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["id"].as_i64().unwrap())
                .collect();
            if !tids.is_empty() {
                actual.insert(msg_id, tids);
            }
            by_msg.insert(msg_id, row.clone());
        }
    }

    assert_eq!(
        actual, oracle,
        "two-step lookup must match legacy OR query exactly"
    );
    assert_eq!(actual.get(&1), Some(&vec![102, 101]));
    assert_eq!(by_msg[&1]["media"]["transcript"]["id"], 102);
    assert_eq!(actual.get(&2), Some(&vec![104]));
    assert_eq!(by_msg[&2]["media"]["transcript"], Value::Null);
    assert_eq!(actual.get(&3), Some(&vec![107, 106]));
    assert_eq!(by_msg[&3]["media"]["transcript"]["id"], 107);
    assert_eq!(actual.get(&4), Some(&vec![109]));
    assert_eq!(actual.get(&5), Some(&vec![110]));
    assert_eq!(actual.get(&6), None);
    assert_eq!(actual.get(&7), None);
    assert!(by_msg[&1]["media"].get("content_hash").is_none());
}

#[tokio::test]
#[ignore = "requires an empty disposable PostgreSQL database on a dedicated Unix socket"]
async fn postgres_nul_byte_and_permission_denied_return_500_not_503() {
    let socket = std::env::var("TA_MESSAGES_TEST_SOCKET").unwrap();
    let opts = sqlx::postgres::PgConnectOptions::new()
        .socket(&socket)
        .username("fixture")
        .database("messages_errors_test");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_with(opts)
        .await
        .unwrap();
    let db = Database::Postgres(pool.clone());
    db.migrate().await.unwrap();
    sqlx::raw_sql(DATA).execute(&pool).await.unwrap();

    // 22021 (NUL byte in UTF-8 text): 22021 & 0xff == 5, must NOT map to 503.
    let viewer = app(&db, false);
    let res = viewer
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/chats/%00/messages")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        500,
        "GET /api/chats/%00/messages on PostgreSQL (22021) must return 500, not 503"
    );

    // 42501 (insufficient_privilege): 42501 & 0xff == 5, must NOT map to 503.
    sqlx::raw_sql(
        "DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'fixture_noperm') THEN CREATE ROLE fixture_noperm LOGIN; END IF; END $$;
         REVOKE ALL ON ALL TABLES IN SCHEMA public FROM fixture_noperm;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let noperm_opts = sqlx::postgres::PgConnectOptions::new()
        .socket(&socket)
        .username("fixture_noperm")
        .database("messages_errors_test");
    let noperm_pool = sqlx::postgres::PgPoolOptions::new()
        .connect_with(noperm_opts)
        .await
        .unwrap();
    let err = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM chats")
        .fetch_one(&noperm_pool)
        .await
        .unwrap_err();
    assert!(
        !ta_db::is_unavailable_sqlx_error(&err),
        "PostgreSQL 42501 must not be classified as unavailable (503): {err}"
    );
    let noperm_db = Database::Postgres(noperm_pool);
    let noperm_viewer = app(&noperm_db, false);
    let res_42501 = noperm_viewer
        .oneshot(
            Request::builder()
                .uri("/api/chats/sample-room/messages")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res_42501.status(),
        500,
        "PostgreSQL 42501 must return 500, not 503"
    );
}
