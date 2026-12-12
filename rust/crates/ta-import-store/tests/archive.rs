//! Only synthetic data. The PostgreSQL test expects a private, disposable
//! socket directory prepared by the test runner, never an archive URL.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};
use ta_db::Database;
use ta_import::{ChatKey, Error, Storage, media};
use ta_import_store::{
    ImportStore, Options, backfill_is_outgoing, ensure_account, import, reset_chat_sync_cursor,
};
use tokio::runtime::Handle;

macro_rules! run {
    ($db:expr,$sql:literal) => {
        match &$db {
            Database::Sqlite(pool) => {
                sqlx::raw_sql($sql).execute(pool).await.unwrap();
            }
            Database::Postgres(pool) => {
                sqlx::raw_sql($sql).execute(pool).await.unwrap();
            }
        }
    };
}

macro_rules! one {
    ($db:expr,$sql:literal) => {
        match &$db {
            Database::Sqlite(pool) => sqlx::query_as($sql).fetch_one(pool).await.unwrap(),
            Database::Postgres(pool) => sqlx::query_as($sql).fetch_one(pool).await.unwrap(),
        }
    };
}

#[tokio::test]
async fn sqlite() {
    let dir = tempfile::tempdir().unwrap();
    exercise(&format!("sqlite:///{}/synthetic.db", dir.path().display())).await;
}

#[tokio::test]
#[ignore = "requires a disposable socket-only PostgreSQL cluster"]
async fn postgres() {
    let dir = std::env::var("TA_IMPORT_TEST_SOCKET").unwrap();
    assert!(Path::new(&dir).join("import-store-fixture").is_file());
    exercise(&format!("postgresql:///postgres?host={dir}&user=fixture")).await;
}

const EXPORT: &str = r#"{
  "personal_information":{"user_id":9},
  "chats":{"list":[
    {"id":4,"type":"personal_chat","name":"First","messages":[{"id":1,"date_unixtime":"3"}]},
    {"id":5,"type":"private_group","name":"Group","messages":[
      {"id":1,"from_id":"user9","from":" One ","date_unixtime":"0","text":"café","file":"file.bin","mime_type":"test/data","width":34},
      {"id":2,"from_id":"user8","from":"Two","date_unixtime":"3","text":"second"},
      {"id":3,"date_unixtime":"4","text":"third"},
      {"id":4,"date_unixtime":"5","text":"fourth"}
    ]}
  ]}
}"#;

async fn exercise(url: &str) {
    let db = Database::connect(url).await.unwrap();
    db.migrate().await.unwrap();
    assert_eq!(ensure_account(&db, 8, 2, "second").await.unwrap(), 2);
    assert_eq!(ensure_account(&db, 8, 1, "renamed").await.unwrap(), 2);
    assert_eq!(ensure_account(&db, 10, 1, "first").await.unwrap(), 1);
    assert_eq!(ensure_account(&db, 12, 1, "third").await.unwrap(), 3);
    let (label,): (String,) = one!(db, "SELECT label FROM accounts WHERE id=2");
    assert_eq!(label, "renamed");
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let root = dir.join("media");
    fs::write(dir.join("result.json"), EXPORT).unwrap();
    fs::write(dir.join("file.bin"), b"synthetic").unwrap();
    let mut opts = Options {
        account_id: 2,
        dry_run: true,
        batch_size: 2,
        ..Default::default()
    };
    let summary = import(&db, dir, &root, &opts).await.unwrap();
    assert_eq!((summary.total_messages, summary.total_media), (5, 1));
    assert!(!root.exists());
    let counts: (i64, i64) = one!(
        db,
        "SELECT (SELECT COUNT(*) FROM metadata),(SELECT COUNT(*) FROM chats)"
    );
    assert_eq!(counts, (0, 0));
    opts.dry_run = false;
    // Fail the last row of the second batch. The first batch and its file
    // survive, while neither row in the failing transaction should survive.
    run!(
        db,
        "CREATE UNIQUE INDEX fail_batch ON messages(chat_id) WHERE id>=3"
    );
    assert!(matches!(
        import(&db, dir, &root, &opts).await,
        Err(Error::Storage(_))
    ));
    db.close().await;
    let db = Database::connect(url).await.unwrap();
    let (count,): (i64,) = one!(
        db,
        "SELECT COUNT(*) FROM messages WHERE account_id=2 AND chat_id=-5"
    );
    assert_eq!(count, 2);
    let (marker,): (String,) = one!(
        db,
        "SELECT value FROM metadata WHERE key='import_progress_account_2'"
    );
    let progress: Value = serde_json::from_str(&marker).unwrap();
    assert_eq!(progress["completed"], json!([4]));
    assert_eq!(progress["started"], -5);
    let (path,): (String,) = one!(
        db,
        "SELECT file_path FROM media WHERE account_id=2 AND id='import_-5_1'"
    );
    assert_eq!(fs::read(root.join(&path)).unwrap(), b"synthetic");
    run!(db, "DROP INDEX fail_batch");
    let summary = import(&db, dir, &root, &opts).await.unwrap();
    assert_eq!(
        (
            summary.chats_imported,
            summary.chats_skipped,
            summary.total_messages
        ),
        (1, 1, 4)
    );
    let (marker,): (String,) = one!(
        db,
        "SELECT value FROM metadata WHERE key='import_progress_account_2'"
    );
    assert!(marker.is_empty());
    let (chat_ref,): (String,) = one!(db, "SELECT ref FROM chats WHERE account_id=2 AND id=-5");
    assert_eq!(chat_ref.len(), 22);
    let (owners,): (i64,) = one!(db, "SELECT COUNT(*) FROM accounts WHERE telegram_user_id=9");
    assert_eq!(owners, 0);
    let (outgoing,): (i32,) = one!(
        db,
        "SELECT is_outgoing FROM messages WHERE account_id=2 AND chat_id=-5 AND id=1"
    );
    assert_eq!(outgoing, 1);
    assert!(matches!(
        import(&db, dir, &root, &opts).await,
        Err(Error::AlreadyImported)
    ));

    run!(db, "UPDATE messages SET is_pinned=1,is_deleted=1,reply_to_top_id=7,reply_to_msg_id=6,
            edit_date='1970-01-01 00:00:01.000000',edit_hide=1,
            raw_data='{\"entities\":[{\"type\":\"bold\"}],\"rich_message\":{\"a\":1},\"poll\":{\"id\":3},\"obsolete\":true}'
            WHERE account_id=2 AND chat_id=-5 AND id=1;
        UPDATE users SET last_name='Kept',username='original' WHERE id=8;
        UPDATE media SET content_hash='keep',telegram_file_id='opaque',skip_reason='oversize' WHERE account_id=2;
        INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded)
            VALUES(2,-5,2,'unrelated','audio',0);");
    fs::write(dir.join("result.json"), r#"{"id":5,"type":"private_group","name":"Rename","messages":[
        {"id":1,"date_unixtime":"0","text":"revision","edited_unixtime":"2","forwarded_from":"source","file":"file.bin"},
        {"id":2,"date_unixtime":"3","from_id":"user8","from":"New","file":"file.bin","poll":{"answers":[{"text":"yes"}]}},
        {"id":3,"date_unixtime":"4","text":"ignored"},
        {"id":4,"date_unixtime":"5","text":"fourth"}
    ]}"#).unwrap();
    opts.merge = true;
    let summary = import(&db, dir, &root, &opts).await.unwrap();
    assert_eq!(
        (summary.total_media, summary.details[0].skipped_media),
        (1, 1)
    );
    assert!(!root.join("-5/import_-5_2_file.bin").exists());
    type Current = (
        String,
        String,
        Option<i64>,
        Option<i64>,
        i64,
        i32,
        i32,
        i32,
        Option<i32>,
        String,
    );
    let current: Current = one!(db,
        "SELECT text,sender_name,sender_id,reply_to_msg_id,reply_to_top_id,is_deleted,is_pinned,is_outgoing,edit_hide,raw_data
         FROM messages WHERE account_id=2 AND chat_id=-5 AND id=1");
    assert_eq!(
        (current.0.as_str(), current.1.as_str()),
        ("revision", "One")
    );
    assert_eq!(
        (
            current.2, current.3, current.4, current.5, current.6, current.7, current.8
        ),
        (None, None, 7, 1, 1, 1, None)
    );
    assert_eq!(
        serde_json::from_str::<Value>(&current.9).unwrap(),
        json!({"poll":{"id":3},"forward_from_name":"source"})
    );
    let (poll,): (String,) = one!(
        db,
        "SELECT raw_data FROM messages WHERE account_id=2 AND chat_id=-5 AND id=2"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&poll).unwrap()["poll"]["answers"][0]["text"],
        "yes"
    );
    let (text, source, hash, entities, rich): (String, String, String, String, String) = one!(
        db,
        "SELECT text,source,change_hash,entities,rich_message FROM message_versions WHERE account_id=2 AND chat_id=-5 AND message_id=1"
    );
    assert_eq!(text, "café");
    assert_eq!(source, "import");
    assert_eq!(entities, r#"[{"type":"bold"}]"#);
    assert_eq!(rich, r#"{"a":1}"#);
    assert_eq!(
        hash,
        hex::encode(Sha256::digest(
            r#"{"chat_id":-5,"date":"1970-01-01T00:00:00.000000","message_id":1,"text":"café"}"#
        ))
    );
    let (stable, title): (String, String) = one!(
        db,
        "SELECT ref,title FROM chats WHERE account_id=2 AND id=-5"
    );
    assert_eq!((stable, title), (chat_ref, "Rename".into()));
    let user: (String, String, String) = one!(
        db,
        "SELECT first_name,last_name,username FROM users WHERE id=8"
    );
    assert_eq!(user, ("Two".into(), "Kept".into(), "original".into()));
    let cursor: (i64, i32) = one!(
        db,
        "SELECT last_message_id,message_count FROM sync_status WHERE account_id=2 AND chat_id=-5"
    );
    assert_eq!(cursor, (4, 4));

    let mut store = ImportStore::new(db.clone(), Handle::current());
    tokio::task::spawn_blocking(move || {
        let key = ChatKey {
            account_id: 2,
            chat_id: -5,
        };
        let mut row = media::reconcile(&mut store, key, 1, "video")
            .unwrap()
            .unwrap();
        assert_eq!(row.id, "import_-5_1");
        row.width = None;
        row.mime_type = None;
        row.download_date = None;
        store.upsert_media(key, row).unwrap();
        assert!(
            media::lookup(&mut store, key, "1_document")
                .unwrap()
                .is_none()
        );
        let loaded = media::lookup(&mut store, key, "1_video").unwrap().unwrap();
        assert_eq!(loaded.width, Some(34));
        assert_eq!(loaded.mime_type.as_deref(), Some("test/data"));
        assert!(loaded.download_date.is_some());
        assert!(
            !store
                .has_messages(ChatKey {
                    account_id: 1,
                    ..key
                })
                .unwrap()
        );
    })
    .await
    .unwrap();
    let retained: (String, String, Option<String>) = one!(
        db,
        "SELECT content_hash,telegram_file_id,skip_reason FROM media WHERE id='import_-5_1' AND account_id=2"
    );
    assert_eq!(retained, ("keep".into(), "opaque".into(), None));

    // A best-effort version failure must not poison the PostgreSQL transaction.
    run!(
        db,
        "CREATE UNIQUE INDEX fail_history ON message_versions(account_id)"
    );
    fs::write(
        dir.join("result.json"),
        r#"{"id":5,"type":"private_group","messages":[
        {"id":1,"date_unixtime":"0","text":"latest","edited_unixtime":"6"},
        {"id":1,"date_unixtime":"0","text":"older","edited_unixtime":"5"}
    ]}"#,
    )
    .unwrap();
    import(&db, dir, &root, &opts).await.unwrap();
    let (latest,): (String,) = one!(
        db,
        "SELECT text FROM messages WHERE account_id=2 AND chat_id=-5 AND id=1"
    );
    assert_eq!(latest, "latest");
    let (versions,): (i64,) = one!(db, "SELECT COUNT(*) FROM message_versions");
    assert_eq!(versions, 1);
    run!(db,"INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES(1,-5,'other','group',9);
        INSERT INTO messages(account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
            VALUES(1,-5,2,8,CURRENT_TIMESTAMP,'other',0,0);
        UPDATE chats SET last_synced_message_id=7 WHERE account_id=2 AND id=-5;");
    assert_eq!(backfill_is_outgoing(&db, 2, 8).await.unwrap(), 1);
    assert_eq!(backfill_is_outgoing(&db, 2, 8).await.unwrap(), 0);
    let (other,): (i32,) = one!(
        db,
        "SELECT is_outgoing FROM messages WHERE account_id=1 AND chat_id=-5 AND id=2"
    );
    assert_eq!(other, 0);
    assert_eq!(reset_chat_sync_cursor(&db, -5).await.unwrap(), 2);
    assert_eq!(reset_chat_sync_cursor(&db, 99).await.unwrap(), 0);
    let status: (i64, i64, i64) = one!(
        db,
        "SELECT (SELECT MAX(last_synced_message_id) FROM chats WHERE id=-5),
        (SELECT last_message_id FROM sync_status WHERE chat_id=-5),
        (SELECT last_message_id FROM sync_status WHERE chat_id=4)"
    );
    assert_eq!(status, (0, 0, 1));
    db.close().await;
}

#[tokio::test]
async fn same_second_formatting_collision_and_no_op_replay() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("media");
    let export = dir.path().join("result.json");
    let opts = Options {
        merge: true,
        ..Default::default()
    };
    run!(db,"INSERT INTO chats(id,ref,type,last_synced_message_id) VALUES(4,'stable','private',0);
        INSERT INTO messages(chat_id,id,text,date,is_pinned,is_outgoing,raw_data)
            VALUES(4,7,'prior','2000-01-01 00:00:00.012345',0,0,'{\"entities\":[{\"type\":\"bold\"}]}');");
    fs::write(
        &export,
        r#"{"id":4,"type":"personal_chat","messages":[
        {"id":7,"date":"2000-01-01T00:00:00.012345","edited":"2000-01-01T00:00:01","text":"after"}
    ]}"#,
    )
    .unwrap();
    import(&db, dir.path(), &root, &opts).await.unwrap();
    for _ in 0..2 {
        run!(
            db,
            "UPDATE messages SET text='prior',edit_date=NULL,raw_data='{\"entities\":[{\"type\":\"italic\"}]}'"
        );
        import(&db, dir.path(), &root, &opts).await.unwrap();
    }
    let versions: Vec<(String, String)> =
        sqlx::query_as("SELECT date,entities FROM message_versions ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(
        versions,
        vec![
            (
                "2000-01-01 00:00:00.012345".into(),
                r#"[{"type":"bold"}]"#.into()
            ),
            (
                "2000-01-01 00:00:00.012345".into(),
                r#"[{"type":"italic"}]"#.into()
            )
        ]
    );
    // The same surviving row must not trip a write or advance a partial cursor.
    run!(
        db,
        "CREATE TRIGGER no_rewrite BEFORE UPDATE ON messages BEGIN SELECT RAISE(ABORT,'unexpected update'); END;"
    );
    import(&db, dir.path(), &root, &opts).await.unwrap();
    let (cursors,): (i64,) = one!(db, "SELECT COUNT(*) FROM sync_status");
    assert_eq!(cursors, 0);
    db.close().await;
}
