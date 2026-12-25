use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    http::Request,
};
use serde_json::{Value, json};
use ta_db::Database;
use ta_scope::{ChatScope, Principal};
use ta_viewer_chats::router_with_media_path;
use tower::ServiceExt;

const FIXTURE: &str = r#"
    UPDATE accounts SET label='sample-room' WHERE id=1;
    INSERT INTO accounts (id,label) VALUES (2,''),(3,'empty');
    INSERT INTO chats (account_id,id,ref,type,title,username,is_archived,last_synced_message_id,created_at,updated_at)
    VALUES (1,7,'sample-room','private','sample-room','first',0,1,'2024-01-02 12:00:00','2024-01-02 12:00:00'),
           (2,7,'other-room','private','other-room','second',0,1,'2024-01-02 12:00:00','2024-01-02 12:00:00'),
           (1,-4,'one','group','Shared 100%','a_b',0,0,'2024-01-01 00:00:00','2024-01-01 00:00:00'),
           (2,-4,'two','group','Archived copy','axb',1,0,'2024-01-01 00:00:00','2024-01-01 00:00:00'),
           (2,-6,'six','channel','Archive',NULL,1,0,'2024-01-01 00:00:00','2024-01-01 00:00:00');
    UPDATE chats SET first_name='First',last_name='Last' WHERE ref='sample-room';
    INSERT INTO messages (account_id,chat_id,id,date,text,is_outgoing,is_pinned,is_deleted,edit_date,edit_hide,reply_to_top_id)
    VALUES (1,7,1,'2024-01-02 12:00:00','  sample   #sample',0,1,0,'2024-01-02',NULL,NULL),
           (1,7,2,'2024-01-03 12:00:00.012000','retained',0,0,1,'2024-01-03',1,1),
           (2,7,1,'2024-01-02 12:00:00','other-room #sample',1,0,0,NULL,NULL,NULL),
           (2,-4,1,'2024-02-01 00:00:00','second copy',0,0,0,NULL,NULL,NULL);
    INSERT INTO message_versions (account_id,chat_id,message_id,date,change_hash)
    VALUES (1,7,1,'2024-01-02','before'),(2,7,1,'2024-01-01 00:00:00','v1'),(2,7,1,'2024-01-01 00:00:00','v2');
    INSERT INTO media (account_id,id,message_id,chat_id,type,file_size,downloaded)
    VALUES (1,'image',1,7,'photo',1048576,1),(1,'file',2,7,'file',NULL,0);
    INSERT INTO avatar_history (account_id,chat_id,photo_id,seen_at)
    VALUES (2,7,9,'2024-01-01 00:00:00'),(2,7,NULL,'2024-01-01 00:00:00');
    INSERT INTO forum_topics (account_id,id,chat_id,title,is_pinned)
    VALUES (1,1,7,'General',0),(1,2,7,'Pinned',1),(2,1,7,'Other',0);
    INSERT INTO chat_folders (account_id,id,ref,title,sort_order) VALUES (1,2,'folder-first-ref','First',2),(2,2,'folder-second-ref','Second',1),(1,3,'folder-empty-ref','Empty',0);
    INSERT INTO chat_folder_members (account_id,folder_id,chat_id) VALUES (1,2,7),(2,2,7),(2,2,-4);
"#;

fn as_user(app: &Router, scope: ChatScope) -> Router {
    app.clone().layer(Extension(Principal {
        username: "reader".into(),
        role: "viewer".into(),
        scope,
        no_download: true,
    }))
}

async fn request(app: &Router, uri: &str, status: u16) -> Value {
    let response = app
        .clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), status, "{uri}");
    assert_eq!(response.headers()["content-type"], "application/json");
    serde_json::from_slice(&to_bytes(response.into_body(), 1_000_000).await.unwrap()).unwrap()
}

async fn get(app: &Router, uri: &str) -> Value {
    request(app, uri, 200).await
}

async fn check_routes(db: Database) {
    // Each run uses an empty, disposable archive.
    assert!(!db.capabilities().await.unwrap().has_table("chats"));
    db.migrate().await.unwrap();
    let media = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(media.path().join("avatars/users")).unwrap();
    std::fs::write(media.path().join("avatars/users/7_1.jpg"), b"synthetic").unwrap();
    let app = router_with_media_path(db.clone(), media.path().to_owned());
    let all = as_user(&app, ChatScope::from_columns([], None, None, false));
    assert_eq!(
        get(&all, "/api/chats").await,
        json!({"chats":[],"total":0,"offset":0,"limit":50,"has_more":false})
    );
    match &db {
        Database::Sqlite(pool) => {
            sqlx::raw_sql(FIXTURE).execute(pool).await.unwrap();
        }
        Database::Postgres(pool) => {
            sqlx::raw_sql(FIXTURE).execute(pool).await.unwrap();
        }
    }
    let direct_private = get(&all, "/api/chats/sample-room").await;
    assert_eq!(
        direct_private,
        json!({
            "id":7, "account_id":1, "ref":"sample-room", "type":"private",
            "title":"sample-room", "username":"first", "first_name":"First", "last_name":"Last",
            "phone":null, "description":null, "participants_count":null, "is_forum":0, "is_archived":0,
            "avatar_photo_id":null, "account_deleted_at":null, "avatar_url":"/media/avatar/sample-room",
            "accounts":[1]
        })
    );
    let page = get(&all, "/api/chats?limit=1").await;
    assert_eq!(page["total"], 4);
    assert_eq!(page["has_more"], true);
    let first = &page["chats"][0];
    assert_eq!(first["ref"], "sample-room");
    assert_eq!(first["accounts"], json!([1]));
    assert_eq!(first["avatar_url"], "/media/avatar/sample-room");
    assert_eq!(first["last_message_date"], "2024-01-03T12:00:00.012000");
    assert_eq!(
        first["preview"],
        json!({"message_id":1,"date":"2024-01-02T12:00:00",
        "text":"sample #sample","sender":null,"kind":"photo","outgoing":false,"action":null,"action_title":null})
    );
    let rest = get(&all, "/api/chats?offset=1&limit=3").await;
    assert_eq!(rest["has_more"], false);
    assert_eq!(rest["chats"][0]["ref"], "other-room");
    assert_eq!(rest["chats"][0]["preview"]["sender"], "You");
    assert_eq!(rest["chats"][0]["avatar_url"], Value::Null);
    assert_eq!(rest["chats"][1]["accounts"], json!([1, 2]));
    assert_eq!(rest["chats"][1]["ref"], "one");
    assert_eq!(rest["chats"][1]["preview"], Value::Null);
    assert_eq!(rest["chats"][2]["ref"], "six");
    let direct = get(&all, "/api/chats/two").await;
    assert_eq!(direct["accounts"], json!([1, 2]));
    assert_eq!(direct["title"], "Archived copy");
    assert!(direct.get("preview").is_none() && direct.get("created_at").is_none());
    assert_eq!(get(&all, "/api/archived/count").await, json!({"count":1}));
    for (filter, total) in [
        ("archived=true", 1),
        ("archived=off", 3),
        ("folder_id=2", 3),
        ("search=%40A_B", 1),
        ("search=%25", 1),
        ("search=first+LAST", 1),
        ("search=archived+copy", 0),
        ("limit=1.0&offset=90", 4),
    ] {
        assert_eq!(
            get(&all, &format!("/api/chats?{filter}")).await["total"],
            total,
            "{filter}"
        );
    }
    assert_eq!(
        get(&all, "/api/folders").await["folders"],
        json!([
        {"ref":"folder-second-ref","id":2,"title":"Second","sort_order":1,"chat_count":2,"emoticon":null},
        {"ref":"folder-first-ref","id":2,"title":"First","sort_order":2,"chat_count":1,"emoticon":null}])
    );
    // #719: both accounts have folder 2, and each opaque ref selects only
    // its own members. The numeric form remains for older clients.
    let refs = |page: Value| {
        page["chats"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["ref"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        refs(get(&all, "/api/chats?folder=folder-first-ref").await),
        ["sample-room"]
    );
    // Account 2's folder holds its copy of the shared group too. The opaque
    // tab reference lists that copy, so it shows the two chats its count names.
    let second_folder = get(&all, "/api/chats?folder=folder-second-ref").await;
    assert_eq!(second_folder["total"], 2);
    assert_eq!(refs(second_folder), ["two", "other-room"]);
    assert_eq!(
        get(&all, "/api/chats?folder=folder-first-ref").await["total"],
        1
    );
    assert_eq!(
        refs(get(&all, "/api/chats?folder_id=2&folder_account_id=1").await),
        ["sample-room"]
    );
    let bad = request(&all, "/api/chats?folder_id=2&folder_account_id=x", 422).await;
    assert_eq!(
        bad["detail"][0]["loc"],
        json!(["query", "folder_account_id"])
    );
    let topics = get(&all, "/api/chats/sample-room/topics").await;
    assert_eq!(topics["topics"][0]["title"], "Pinned");
    assert_eq!(topics["topics"][1]["message_count"], 2);
    assert_eq!(
        topics["topics"][1]["last_message_date"],
        "2024-01-03T12:00:00.012000"
    );
    assert_eq!(
        get(&all, "/api/chats/sample-room/stats").await,
        json!({
        "chat_id":7,"messages":2,"media_files":2,"total_size_bytes":1048576,"total_size_mb":1.0,
        "first_message_date":"2024-01-02T12:00:00","last_message_date":"2024-01-03T12:00:00.012000",
        "edited_messages":1,"deleted_messages":1})
    );
    let other = get(&all, "/api/chats/other-room/stats").await;
    assert_eq!(other["edited_messages"], 1);
    assert_eq!(other["total_size_mb"], json!(0));
    assert_eq!(
        get(&all, "/api/chats/one/stats").await["first_message_date"],
        Value::Null
    );
    let second = as_user(
        &app,
        ChatScope::from_columns([-4], Some("[2,3]"), None, false),
    );
    assert_eq!(
        get(&second, "/api/accounts").await["accounts"],
        json!([{"id":2,"label":"account 2"},{"id":3,"label":"empty"}])
    );
    let shared = get(&second, "/api/chats?archived=on&folder_id=2").await;
    assert_eq!(shared["chats"][0]["accounts"], json!([2]));
    assert_eq!(shared["chats"][0]["preview"]["text"], "second copy");
    assert_eq!(
        get(&second, "/api/folders").await["folders"],
        json!([{"ref":"folder-second-ref","id":2,"title":"Second","sort_order":1,"chat_count":1,"emoticon":null}])
    );
    // The SQL grant predicates and fold must agree with the shared in-memory
    // policy for every combination, including an empty intersection.
    let candidates = [
        (1, 7, "sample-room", "private"),
        (2, 7, "other-room", "private"),
        (1, -4, "one", "group"),
        (2, -4, "two", "group"),
        (2, -6, "six", "channel"),
    ]
    .map(|(account_id, chat_id, chat_ref, kind)| ta_scope::Chat {
        account_id,
        chat_id,
        chat_ref,
        kind,
    });
    for display in [vec![], vec![-4], vec![7, -6]] {
        for accounts in [None, Some("[]"), Some("[1]"), Some("[2]")] {
            for refs in [
                None,
                Some("[]"),
                Some(r#"["one","other-room"]"#),
                Some(r#"["two","six"]"#),
            ] {
                let scope = ChatScope::from_columns(display.clone(), accounts, refs, false);
                let mut expected = scope
                    .displayed(&candidates)
                    .into_iter()
                    .map(|c| c.chat_ref)
                    .collect::<Vec<_>>();
                expected.sort_unstable();
                let result = get(&as_user(&app, scope), "/api/chats").await;
                let mut actual = result["chats"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|c| c["ref"].as_str().unwrap())
                    .collect::<Vec<_>>();
                actual.sort_unstable();
                assert_eq!(actual, expected);
                assert_eq!(result["total"], expected.len());
            }
        }
    }
    let restricted = as_user(
        &app,
        ChatScope::from_columns([], None, Some(r#"["sample-room"]"#), false),
    );
    assert_eq!(
        get(&restricted, "/api/accounts").await,
        json!({"accounts":[{"id":1,"label":"sample-room"}]})
    );
    assert_eq!(get(&restricted, "/api/chats").await["total"], 1);
    for path in [
        "other-room",
        "other-room/stats",
        "other-room/topics",
        "missing",
        "7",
        "Sample-room",
    ] {
        assert_eq!(
            request(&restricted, &format!("/api/chats/{path}"), 404).await,
            json!({"detail":"Chat not found"})
        );
    }
    for raw in ["[]", "bad"] {
        let denied = as_user(&app, ChatScope::from_columns([], None, Some(raw), false));
        assert_eq!(get(&denied, "/api/chats").await["total"], 0);
        assert_eq!(get(&denied, "/api/accounts").await["accounts"], json!([]));
        assert_eq!(get(&denied, "/api/folders").await["folders"], json!([]));
        assert_eq!(get(&denied, "/api/archived/count").await["count"], 0);
    }
    assert_eq!(
        request(&all, "/api/chats?limit=0", 422).await,
        json!({"detail":[{
        "type":"greater_than_equal","loc":["query","limit"],"msg":"Input should be greater than or equal to 1",
        "input":"0","ctx":{"ge":1}}]})
    );
    let bad = request(
        &all,
        "/api/chats?limit=1001&offset=-1&archived=maybe&folder_id=x",
        422,
    )
    .await;
    assert_eq!(bad["detail"][2]["type"], "bool_parsing");
    assert_eq!(bad["detail"][3]["type"], "int_parsing");
    db.close().await;
    assert_eq!(
        request(&all, "/api/chats", 503).await,
        json!({"detail":"Database temporarily unavailable"})
    );
}

#[tokio::test]
async fn sqlite_routes() {
    check_routes(Database::connect("sqlite::memory:").await.unwrap()).await;
}

#[tokio::test]
#[ignore = "requires a fresh disposable PostgreSQL archive"]
async fn postgres_routes() {
    let url = std::env::var("TA_VIEWER_CHATS_TEST_POSTGRES").unwrap();
    let db = Database::connect(&url).await.unwrap();
    assert!(matches!(db, Database::Postgres(_)));
    check_routes(db).await;
}

#[tokio::test]
async fn sqlite_lock_returns_temporary_unavailability_then_recovers() {
    use sqlx::{
        Connection, SqliteConnection,
        sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    };
    let temp = tempfile::tempdir().unwrap();
    let opts = SqliteConnectOptions::new()
        .filename(temp.path().join("archive.db"))
        .busy_timeout(std::time::Duration::from_millis(50))
        .create_if_missing(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(opts.clone())
        .await
        .unwrap();
    let db = Database::Sqlite(pool.clone());
    db.migrate().await.unwrap();
    let app = as_user(
        &router_with_media_path(db, temp.path().join("media")),
        ChatScope::from_columns([], None, None, false),
    );
    let mut writer = SqliteConnection::connect_with(&opts).await.unwrap();
    // An old archive can retain a membership without its chat. It must not
    // create an empty tab when the reader resumes after the write lock.
    sqlx::raw_sql(
        "PRAGMA foreign_keys=OFF;
        INSERT INTO chat_folders(account_id,id,title,sort_order) VALUES(1,2,'Legacy',1);
        INSERT INTO chat_folder_members(account_id,folder_id,chat_id) VALUES(1,2,99);
        PRAGMA foreign_keys=ON; PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE",
    )
    .execute(&mut writer)
    .await
    .unwrap();
    for path in ["/api/chats", "/api/folders"] {
        assert_eq!(
            request(&app, path, 503).await,
            json!({"detail":"Database temporarily unavailable"})
        );
    }
    sqlx::raw_sql("ROLLBACK")
        .execute(&mut writer)
        .await
        .unwrap();
    assert_eq!(get(&app, "/api/folders").await, json!({"folders":[]}));
    pool.close().await;
}

// F052 follow-on: once this account recorded photo ids, the list advertises an
// avatar only when one of those files is on disk, as the avatar route serves.
#[tokio::test]
async fn avatar_url_ignores_photos_only_another_account_recorded() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "INSERT INTO accounts (id,label) VALUES (2,'second');
        INSERT INTO chats (account_id,id,ref,type,avatar_photo_id,last_synced_message_id)
        VALUES (1,7,'mine','private',4,0),(2,7,'theirs','private',8,0),(1,9,'legacy','private',NULL,0);
        INSERT INTO avatar_history (account_id,chat_id,photo_id,seen_at)
        VALUES (1,7,4,'2024-01-02 00:00:00'),(2,7,8,'2024-01-02 00:00:00');",
    )
    .execute(pool)
    .await
    .unwrap();
    let media = tempfile::tempdir().unwrap();
    let users = media.path().join("avatars/users");
    std::fs::create_dir_all(&users).unwrap();
    std::fs::write(users.join("7_8.jpg"), b"other account").unwrap();
    std::fs::write(users.join("9.jpg"), b"legacy").unwrap();
    // A legacy file carries no photo id, so it never stands for a record.
    std::fs::write(users.join("7.jpg"), b"legacy").unwrap();
    let app = as_user(
        &router_with_media_path(db.clone(), media.path().to_owned()),
        ChatScope::from_columns([], None, None, false),
    );
    let url = |chat: Value| chat["avatar_url"].clone();
    assert_eq!(url(get(&app, "/api/chats/mine").await), Value::Null);
    assert_eq!(
        url(get(&app, "/api/chats/theirs").await),
        "/media/avatar/theirs"
    );
    // No record at all: any cached file for the id still counts.
    assert_eq!(
        url(get(&app, "/api/chats/legacy").await),
        "/media/avatar/legacy"
    );
    // An older sighting of this account that is on disk is served instead.
    sqlx::raw_sql(
        "INSERT INTO avatar_history (account_id,chat_id,photo_id,seen_at)
         VALUES (1,7,3,'2024-01-01 00:00:00');",
    )
    .execute(pool)
    .await
    .unwrap();
    std::fs::write(users.join("7_3.jpg"), b"older").unwrap();
    assert_eq!(
        url(get(&app, "/api/chats/mine").await),
        "/media/avatar/mine"
    );
}

/// web/main.py:2160. The list is still complete when the lookup fails.
#[tokio::test]
async fn a_failed_lookup_of_removed_avatars_is_logged_and_keeps_the_list() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(FIXTURE).execute(pool).await.unwrap();
    let media = tempfile::tempdir().unwrap();
    let app = as_user(
        &router_with_media_path(db.clone(), media.path().to_owned()),
        ChatScope::from_columns([], None, None, false),
    );
    let ids = |list: Value| -> Vec<Value> {
        let chats = list["chats"].as_array().unwrap();
        chats.iter().map(|chat| chat["ref"].clone()).collect()
    };
    let complete = ids(get(&app, "/api/chats").await);
    assert!(!complete.is_empty());
    sqlx::raw_sql("DROP TABLE avatar_history")
        .execute(pool)
        .await
        .unwrap();
    let lines = ta_db::viewer_log::capture(async || {
        assert_eq!(ids(get(&app, "/api/chats").await), complete);
    })
    .await;
    let lines: Vec<_> = lines.iter().filter(|l| l.contains("removals")).collect();
    assert_eq!(
        lines,
        ["ERROR - Error reading avatar removals: DatabaseError (code 1)"]
    );
}

// F011: a chat deleted and archived again keeps its account and Telegram id
// but gets a new ref. Its stats must not come from the old row's cache entry.
#[tokio::test]
async fn stats_cache_does_not_outlive_the_chat_ref() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id) VALUES (1,7,'before','private',0);
        INSERT INTO messages (account_id,chat_id,id,date,is_outgoing,is_pinned)
        VALUES (1,7,1,'2024-01-01 00:00:00',0,0),(1,7,2,'2024-01-02 00:00:00',0,0);",
    )
    .execute(pool)
    .await
    .unwrap();
    let media = tempfile::tempdir().unwrap();
    let app = as_user(
        &router_with_media_path(db.clone(), media.path().to_owned()),
        ChatScope::from_columns([], None, None, false),
    );
    assert_eq!(get(&app, "/api/chats/before/stats").await["messages"], 2);
    sqlx::raw_sql(
        "DELETE FROM messages; DELETE FROM chats;
        INSERT INTO chats (account_id,id,ref,type,last_synced_message_id) VALUES (1,7,'after','private',0);
        INSERT INTO messages (account_id,chat_id,id,date,is_outgoing,is_pinned)
        VALUES (1,7,5,'2024-03-01 00:00:00',0,0);",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(get(&app, "/api/chats/after/stats").await["messages"], 1);
}

#[tokio::test]
async fn pre022_folder_refs_are_backfilled_and_listed() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(include_str!("../../ta-db/tests/021.sql"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO chats (id,type,title,last_synced_message_id)
             VALUES (-42,'group','folder chat',0);
         INSERT INTO messages (id,chat_id,date,is_outgoing,is_pinned)
             VALUES (1,-42,'2024-01-01 00:00:00',0,0);
         INSERT INTO chat_folders (id,title) VALUES (3,'folder');
         INSERT INTO chat_folder_members (folder_id,chat_id) VALUES (3,-42);",
    )
    .execute(pool)
    .await
    .unwrap();
    db.migrate().await.unwrap();
    let media = tempfile::tempdir().unwrap();
    let app = as_user(
        &router_with_media_path(db, media.path().to_owned()),
        ChatScope::from_columns([], None, None, false),
    );
    let folders = get(&app, "/api/folders").await["folders"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(folders.len(), 1);
    let reference = folders[0]["ref"].as_str().unwrap();
    assert_eq!(reference.len(), 22);
    assert!(
        reference
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    );
}

#[tokio::test]
async fn folder_routes_tolerate_a_python_schema_without_ref() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::query("ALTER TABLE chat_folders DROP COLUMN ref")
        .execute(pool)
        .await
        .unwrap();
    let media = tempfile::tempdir().unwrap();
    let app = as_user(
        &router_with_media_path(db, media.path().to_owned()),
        ChatScope::from_columns([], None, None, false),
    );
    assert_eq!(get(&app, "/api/folders").await["folders"], json!([]));
    assert_eq!(
        get(&app, "/api/chats?folder=legacy-folder-ref").await,
        json!({"chats":[],"total":0,"offset":0,"limit":50,"has_more":false})
    );
}
