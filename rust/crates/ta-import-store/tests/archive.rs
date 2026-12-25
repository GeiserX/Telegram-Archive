//! Only synthetic data. The PostgreSQL test expects a private, disposable
//! socket directory prepared by the test runner, never an archive URL.
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};
use ta_db::Database;
use ta_import::{ChatKey, ChatPatch, Error, Storage, media};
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
      {"id":1,"from_id":"user9","from":" One ","date_unixtime":"0","text":"café","file":"file.bin","mime_type":"test/data","width":34,"height":22,"duration_seconds":8},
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
        "SELECT value FROM metadata WHERE key='import_progress_v10_account_2'"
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
        "SELECT value FROM metadata WHERE key='import_progress_v10_account_2'"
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
        Err(Error::AlreadyImported {
            chat_id: 4,
            count: 1
        })
    ));

    run!(db, "UPDATE messages SET is_pinned=1,is_deleted=1,reply_to_top_id=7,reply_to_msg_id=6,
            edit_date='1970-01-01 00:00:01.000000',edit_hide=1,
            raw_data='{\"entities\":[{\"type\":\"bold\"}],\"rich_message\":{\"a\":1},\"poll\":{\"id\":3},\"grouped_id\":123}'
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
    assert!(!root.join("account_2_-5/import_-5_2_file.bin").exists());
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
        (Some(9), Some(6), 7, 1, 1, 1, None)
    );
    assert_eq!(
        serde_json::from_str::<Value>(&current.9).unwrap(),
        json!({"poll":{"id":3},"forward_from_name":"source","grouped_id":123})
    );
    assert_eq!(
        current.9,
        r#"{"forward_from_name": "source", "grouped_id": 123, "poll": {"id": 3}}"#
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
        assert_eq!((loaded.height, loaded.duration), (Some(22), Some(8)));
        // Backup reclassifies the row after the import verified it. The
        // refresh must not write the verified type and path back.
        let mut verified = loaded.clone();
        verified.message_id = 4;
        verified.id = "import_-5_4".into();
        store.upsert_media(key, verified.clone()).unwrap();
        let mut moved = verified.clone();
        moved.kind = "document".into();
        moved.file_path = "elsewhere/item.bin".into();
        store.upsert_media(key, moved).unwrap();
        assert!(!store.refresh_media(key, verified.clone()).unwrap());
        let rows = store.media_rows(key, 4).unwrap();
        assert_eq!(
            (rows[0].kind.as_str(), rows[0].file_path.as_str()),
            ("document", "elsewhere/item.bin")
        );
        // A repair requeues the verified row but keeps its type and path.
        // The refresh must leave it pending for backup to fetch again.
        let verified = rows[0].clone();
        assert!(verified.downloaded);
        store
            .upsert_media(
                key,
                media::Media {
                    downloaded: false,
                    ..verified.clone()
                },
            )
            .unwrap();
        assert!(!store.refresh_media(key, verified).unwrap());
        assert!(!store.media_rows(key, 4).unwrap()[0].downloaded);
        // Simulate another writer committing between preflight and publish.
        assert!(store.media_rows(key, 3).unwrap().is_empty());
        let mut competing = loaded.clone();
        competing.message_id = 3;
        competing.id = "-5_3_document".into();
        store.upsert_media(key, competing.clone()).unwrap();
        competing.id = "import_-5_3".into();
        assert!(!store.publish_media(key, competing).unwrap());
        let rows = store.media_rows(key, 3).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "-5_3_document");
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

    // A verification repair commits a replacement at the same path after
    // the import read the row. The refresh must not write the size and
    // metadata the import verified onto the new file.
    let key = ChatKey {
        account_id: 2,
        chat_id: -5,
    };
    let mut store = ImportStore::new(db.clone(), Handle::current());
    let (mut store, seen) = tokio::task::spawn_blocking(move || {
        let seen = store.media_rows(key, 1).unwrap().remove(0);
        (store, seen)
    })
    .await
    .unwrap();
    assert_eq!(
        (seen.file_size, seen.content_hash.as_deref()),
        (9, Some("keep"))
    );
    run!(
        db,
        "UPDATE media SET file_size=12,content_hash='replaced' WHERE id='import_-5_1' AND account_id=2"
    );
    let mut stale = seen.clone();
    stale.mime_type = Some("stale/type".into());
    let (mut store, refreshed) = tokio::task::spawn_blocking(move || {
        let refreshed = store.refresh_media(key, stale).unwrap();
        (store, refreshed)
    })
    .await
    .unwrap();
    assert!(!refreshed);
    let replaced: (i64, String, String) = one!(
        db,
        "SELECT file_size,content_hash,mime_type FROM media WHERE id='import_-5_1' AND account_id=2"
    );
    assert_eq!(replaced, (12, "replaced".into(), "test/data".into()));
    // Same size, new bytes: the hash alone tells the versions apart.
    run!(
        db,
        "UPDATE media SET file_size=9,content_hash='same size' WHERE id='import_-5_1' AND account_id=2"
    );
    let stale = seen.clone();
    let (mut store, refreshed) = tokio::task::spawn_blocking(move || {
        let refreshed = store.refresh_media(key, stale).unwrap();
        (store, refreshed)
    })
    .await
    .unwrap();
    assert!(!refreshed);
    // The version the import verified still refreshes.
    run!(
        db,
        "UPDATE media SET content_hash='keep' WHERE id='import_-5_1' AND account_id=2"
    );
    let mut gone = seen.clone();
    let (mut store, refreshed) = tokio::task::spawn_blocking(move || {
        let refreshed = store.refresh_media(key, seen).unwrap();
        (store, refreshed)
    })
    .await
    .unwrap();
    assert!(refreshed);
    // Cleanup removed the verified row: the refresh must not recreate it.
    run!(
        db,
        "DELETE FROM media WHERE id='import_-5_4' AND account_id=2"
    );
    gone.id = "import_-5_4".into();
    gone.message_id = 4;
    let refreshed = tokio::task::spawn_blocking(move || store.refresh_media(key, gone).unwrap())
        .await
        .unwrap();
    assert!(!refreshed);
    let (rows,): (i64,) = one!(
        db,
        "SELECT count(*) FROM media WHERE id='import_-5_4' AND account_id=2"
    );
    assert_eq!(rows, 0);

    // New bytes over the row the import read as reusable replace it and
    // drop its old hash. A row changed or removed since stays as it is.
    let mut store = ImportStore::new(db.clone(), Handle::current());
    let replaced = tokio::task::spawn_blocking(move || {
        let seen = store.media_rows(key, 1).unwrap().remove(0);
        let new = media::Media {
            content_hash: None,
            ..seen.clone()
        };
        let first = store.replace_media(key, &seen, new.clone()).unwrap();
        let again = store.replace_media(key, &seen, new).unwrap();
        let mut gone = seen;
        gone.id = "import_-5_4".into();
        gone.message_id = 4;
        let removed = store.replace_media(key, &gone.clone(), gone).unwrap();
        (first, again, removed)
    })
    .await
    .unwrap();
    assert_eq!(replaced, (true, false, false));
    let (hash, rows): (Option<String>, i64) = one!(
        db,
        "SELECT (SELECT content_hash FROM media WHERE id='import_-5_1' AND account_id=2),
            (SELECT count(*) FROM media WHERE id='import_-5_4' AND account_id=2)"
    );
    assert_eq!((hash, rows), (None, 0));
    run!(
        db,
        "UPDATE media SET content_hash='keep' WHERE id='import_-5_1' AND account_id=2"
    );

    // A later HTML header replaces only the placeholder title, in one
    // statement. A title another writer set first is kept.
    let mut store = ImportStore::new(db.clone(), Handle::current());
    let titles = tokio::task::spawn_blocking(move || {
        let (placeholder, named) = (
            ChatKey {
                account_id: 2,
                chat_id: -77,
            },
            ChatKey {
                account_id: 2,
                chat_id: -78,
            },
        );
        for (key, name) in [(placeholder, "Unknown"), (named, "Renamed")] {
            let patch = ChatPatch {
                title: Some(name.into()),
                ..Default::default()
            };
            store.upsert_chat(key, patch).unwrap();
            store
                .replace_placeholder_title(key, "Unknown", "Room")
                .unwrap();
        }
        [placeholder, named].map(|key| store.chat_names(key).unwrap().unwrap().title)
    })
    .await
    .unwrap();
    assert_eq!(titles, [Some("Room".into()), Some("Renamed".into())]);

    // A rejected message rolls back even earlier writes in the same batch.
    run!(
        db,
        "CREATE UNIQUE INDEX fail_batch ON messages(account_id)
            WHERE text IN ('also rolled back','latest')"
    );
    fs::write(
        dir.join("result.json"),
        r#"{"id":5,"type":"private_group","messages":[
        {"id":5,"date_unixtime":"6","text":"also rolled back"},
        {"id":1,"date_unixtime":"0","text":"latest","edited_unixtime":"6"},
        {"id":1,"date_unixtime":"0","text":"older","edited_unixtime":"5","forwarded_from":"stale"}
    ]}"#,
    )
    .unwrap();
    assert!(matches!(
        import(&db, dir, &root, &opts).await,
        Err(Error::Storage(_))
    ));
    let (still_current, count): (String, i64) = one!(
        db,
        "SELECT text,(SELECT COUNT(*) FROM messages WHERE account_id=2 AND chat_id=-5)
        FROM messages WHERE account_id=2 AND chat_id=-5 AND id=1"
    );
    assert_eq!(still_current, "revision");
    assert_eq!(count, 4);
    let (marker,): (String,) = one!(
        db,
        "SELECT value FROM metadata WHERE key='import_progress_v10_account_2'"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&marker).unwrap()["started"],
        -5
    );
    run!(db, "DROP INDEX fail_batch");
    opts.merge = false;
    import(&db, dir, &root, &opts).await.unwrap();
    let (latest, raw): (String, String) = one!(
        db,
        "SELECT text,raw_data FROM messages WHERE account_id=2 AND chat_id=-5 AND id=1"
    );
    assert_eq!(latest, "latest");
    assert_eq!(
        serde_json::from_str::<Value>(&raw).unwrap()["forward_from_name"],
        "source"
    );
    let (versions,): (i64,) = one!(db, "SELECT COUNT(*) FROM message_versions");
    assert_eq!(versions, 2);
    let (revision,): (String,) = one!(
        db,
        "SELECT text FROM message_versions WHERE text='revision'"
    );
    assert_eq!(revision, "revision");
    let cursor: (i64, i32) = one!(
        db,
        "SELECT last_message_id,message_count FROM sync_status WHERE account_id=2 AND chat_id=-5"
    );
    assert_eq!(cursor, (5, 5));
    // Replace an absent file with a differently named one lacking attributes.
    fs::remove_file(root.join(&path)).unwrap();
    fs::write(dir.join("new.bin"), b"new").unwrap();
    fs::write(
        dir.join("result.json"),
        r#"{"id":5,"type":"private_group","messages":[
        {"id":1,"date_unixtime":"0","text":"latest","file":"new.bin"}
    ]}"#,
    )
    .unwrap();
    opts.merge = true;
    assert_eq!(import(&db, dir, &root, &opts).await.unwrap().total_media, 1);
    type Attributes = (
        Option<String>,
        Option<String>,
        Option<i32>,
        Option<i32>,
        Option<i32>,
    );
    let (new_path,): (String,) = one!(
        db,
        "SELECT file_path FROM media WHERE id='import_-5_1' AND account_id=2"
    );
    assert_eq!(new_path, "account_2_-5/import_-5_1_new.bin");
    for same_path in [false, true] {
        if same_path {
            // Same name and size, different bytes. No old attribute applies.
            run!(db, "UPDATE media SET content_hash='old',mime_type='test/old',width=1,height=2,duration=3
                WHERE id='import_-5_1' AND account_id=2");
            fs::remove_file(root.join(&new_path)).unwrap();
            fs::write(dir.join("new.bin"), b"alt").unwrap();
            assert_eq!(import(&db, dir, &root, &opts).await.unwrap().total_media, 1);
            assert_eq!(fs::read(root.join(&new_path)).unwrap(), b"alt");
        }
        let attributes: Attributes = one!(
            db,
            "SELECT content_hash,mime_type,width,height,duration FROM media WHERE id='import_-5_1' AND account_id=2"
        );
        assert_eq!(attributes, (None, None, None, None, None));
    }

    // Recount when backfilling holes at the current cursor and below it.
    for (ids, expected) in [(vec![1, 3, 5], 3), (vec![1, 2, 3, 5], 4), (vec![1, 4], 5)] {
        let messages: Vec<_> = ids
            .into_iter()
            .map(|id| json!({"id":id,"date_unixtime":0}))
            .collect();
        fs::write(
            dir.join("result.json"),
            json!({"id":7,"messages":messages}).to_string(),
        )
        .unwrap();
        import(&db, dir, &root, &opts).await.unwrap();
        let status: (i64, i32) = one!(
            db,
            "SELECT last_message_id,message_count FROM sync_status WHERE account_id=2 AND chat_id=7"
        );
        assert_eq!(status, (5, expected));
    }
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
    if let Database::Postgres(pool) = &db {
        concurrent_recount(pool).await;
    }
    stored_texts_name_only_whom_the_export_names(&db).await;
    db.close().await;
}

// Two accounts import the same group. Only the second one's export names the
// people, and that fills the shared `users` row. What the first one stores
// before and after it names nobody.
async fn stored_texts_name_only_whom_the_export_names(db: &Database) {
    let plain = ensure_account(db, 611, 4, "plain").await.unwrap();
    let named = ensure_account(db, 612, 5, "named").await.unwrap();
    let export = |chat: i64, name: Option<&str>| {
        let origin = if name.is_some() {
            json!(name)
        } else {
            json!("")
        };
        json!({"id":chat,"type":"private_group","name":"Group","messages":[
            {"id":1,"type":"message","from_id":"user31","from":name,"date_unixtime":"3","text":"hello"},
            {"id":2,"type":"message","from_id":"user32","from":null,"forwarded_from":origin,
             "date_unixtime":"4","text":"passed on"},
            {"id":3,"type":"service","actor_id":"user31","actor":name,"action":"join_group_by_link",
             "date_unixtime":"5","text":""}
        ]})
        .to_string()
    };
    for (account, chat, name) in [
        (plain, 61, None),
        (named, 61, Some("Known Person")),
        (plain, 62, None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("result.json"), export(chat, name)).unwrap();
        let opts = Options {
            account_id: account,
            ..Default::default()
        };
        let media = dir.path().join("media");
        let summary = import(db, dir.path(), &media, &opts).await.unwrap();
        assert_eq!(summary.total_messages, 3);
    }
    let (shared,): (String,) = one!(db, "SELECT first_name FROM users WHERE id=31");
    assert_eq!(shared, "Known Person");
    type Row = (i64, Option<String>, Option<String>, Option<String>);
    const ROWS: &str = "SELECT id,sender_name,text,raw_data FROM messages
        WHERE account_id=$1 ORDER BY chat_id DESC,id";
    let stored = async |account: i64| {
        let rows: Vec<Row> = match db {
            Database::Sqlite(p) => sqlx::query_as(ROWS).bind(account).fetch_all(p).await,
            Database::Postgres(p) => sqlx::query_as(ROWS).bind(account).fetch_all(p).await,
        }
        .unwrap();
        rows.into_iter()
            .map(|(_, sender, text, raw)| {
                let raw: Value = serde_json::from_str(raw.as_deref().unwrap_or("{}")).unwrap();
                (
                    sender.filter(|s| !s.is_empty()),
                    text.unwrap_or_default(),
                    raw["forward_from_name"].as_str().map(str::to_owned),
                )
            })
            .collect::<Vec<_>>()
    };
    let name = || Some("Known Person".to_owned());
    assert_eq!(
        stored(named).await,
        [
            (name(), "hello".into(), None),
            (None, "passed on".into(), name()),
            (
                name(),
                "Known Person joined the group via invite link".into(),
                None
            ),
        ]
    );
    let nobody = [
        (None, "hello".into(), None),
        (None, "passed on".into(), None),
        (None, "joined the group via invite link".into(), None),
    ];
    assert_eq!(stored(plain).await, [nobody.clone(), nobody].concat());
}

// The import has backfilled ids 1 through 5. Hold the backup commit for
// message 6 until the importer is waiting for this transaction. Without
// the separate account lock, ON CONFLICT waits with a count of five.
async fn concurrent_recount(pool: &sqlx::PgPool) {
    use tokio::time::{Duration, sleep, timeout};
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM accounts WHERE id=2 FOR UPDATE")
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
            VALUES(2,7,6,CURRENT_TIMESTAMP,0,0);
        UPDATE sync_status SET last_message_id=6,message_count=6 WHERE account_id=2 AND chat_id=7",
    )
    .execute(&mut *writer)
    .await
    .unwrap();

    let mut store = ImportStore::new(Database::Postgres(pool.clone()), Handle::current());
    let import = tokio::task::spawn_blocking(move || {
        store.advance_sync(
            ChatKey {
                account_id: 2,
                chat_id: 7,
            },
            5,
        )
    });
    timeout(Duration::from_secs(10), async {
        loop {
            let blocked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE NOT granted
                 AND pg_backend_pid()=ANY(pg_blocking_pids(pid)))",
            )
            .fetch_one(&mut *writer)
            .await
            .unwrap();
            if blocked {
                break;
            }
            assert!(!import.is_finished(), "the recount did not wait for backup");
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the recount did not reach the writer lock");
    writer.commit().await.unwrap();
    import.await.unwrap().unwrap();
    let status: (i64, i32) = sqlx::query_as(
        "SELECT last_message_id,message_count FROM sync_status WHERE account_id=2 AND chat_id=7",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(status, (6, 6));
}

/// The archive can store one version per account here, so the second never is.
async fn a_version_that_fails_costs_only_itself(db: Database) {
    db.migrate().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let opts = Options {
        merge: true,
        ..Default::default()
    };
    run!(
        db,
        "INSERT INTO chats(id,ref,type,last_synced_message_id) VALUES(4,'stable','private',0);
        INSERT INTO messages(chat_id,id,text,date,is_pinned,is_outgoing) VALUES
            (4,1,'old','2000-01-01 00:00:00',0,0),(4,2,'old','2000-01-01 00:00:00',0,0),
            (4,3,'old','2000-01-01 00:00:00',0,0);
        CREATE UNIQUE INDEX one_version ON message_versions(account_id)"
    );
    fs::write(
        dir.path().join("result.json"),
        r#"{"id":4,"type":"personal_chat","messages":[
        {"id":1,"date":"2000-01-01T00:00:00","edited":"2000-01-01T00:00:09","text":"new"},
        {"id":2,"date":"2000-01-01T00:00:00","edited":"2000-01-01T00:00:09","text":"new"},
        {"id":3,"date":"2000-01-01T00:00:00","edited":"2000-01-01T00:00:09","text":"new"},
        {"id":4,"date":"2000-01-01T00:00:00","text":"new"}
    ]}"#,
    )
    .unwrap();
    import(&db, dir.path(), &dir.path().join("media"), &opts)
        .await
        .unwrap();
    let state: (i64, i64) = one!(
        db,
        "SELECT (SELECT COUNT(*) FROM messages WHERE text='new'),
            (SELECT COUNT(*) FROM message_versions)"
    );
    assert_eq!(state, (4, 1));
}

#[tokio::test]
async fn a_failed_message_version_costs_only_itself() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    a_version_that_fails_costs_only_itself(db).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_failed_message_version_costs_only_itself_on_postgres() {
    let (_cluster, db) = people::postgres().await;
    a_version_that_fails_costs_only_itself(db).await;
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

#[tokio::test]
async fn unchanged_text_advances_edit_time_without_versioning_or_dropping_metadata() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let opts = Options {
        merge: true,
        ..Default::default()
    };
    run!(db, "INSERT INTO chats(id,ref,type,title,last_synced_message_id) VALUES(-4,'stable','group','Existing',0);
        INSERT INTO messages(chat_id,id,text,date,edit_date,sender_id,reply_to_msg_id,is_pinned,is_outgoing,raw_data)
        VALUES(-4,1,'A','1970-01-01 00:00:00.000000','1970-01-01 00:00:03.000000',8,7,0,0,
          '{\"grouped_id\":42,\"entities\":[{}],\"rich_message\":{\"bold\":true},\"contact\":{\"first_name\":\"known\"}}'),
          (-4,2,'','1970-01-01 00:00:00.000000','1970-01-01 00:00:05.000000',8,7,0,0,'{}');");
    let path = dir.path().join("result.json");
    for messages in [
        r#"[{"id":1,"date_unixtime":0,"edited_unixtime":5,"text":"A"},
            {"id":2,"date_unixtime":0,"edited_unixtime":2,"text":"filled"}]"#,
        r#"[{"id":1,"date_unixtime":0,"edited_unixtime":4,"text":"B","forwarded_from":"source","contact_information":{}},
            {"id":2,"date_unixtime":0,"edited_unixtime":4,"text":"older","from_id":"user9","reply_to_message_id":1}]"#,
    ] {
        fs::write(
            &path,
            format!(r#"{{"id":4,"type":"private_group","messages":{messages}}}"#),
        )
        .unwrap();
        import(&db, dir.path(), dir.path(), &opts).await.unwrap();
    }
    let (text, edit, sender, reply, raw): (String, String, i64, i64, String) = one!(
        db,
        "SELECT text,edit_date,sender_id,reply_to_msg_id,raw_data FROM messages WHERE id=1"
    );
    assert_eq!(
        (text.as_str(), edit.as_str(), sender, reply),
        ("A", "1970-01-01 00:00:05.000000", 8, 7)
    );
    assert_eq!(
        serde_json::from_str::<Value>(&raw).unwrap(),
        json!({
            "grouped_id":42,"entities":[{}],"rich_message":{"bold":true},
            "contact":{"first_name":"known"},"forward_from_name":"source"
        })
    );
    let row: (String, String, i64, i64) = one!(
        db,
        "SELECT text,edit_date,sender_id,reply_to_msg_id FROM messages WHERE id=2"
    );
    assert_eq!(
        row,
        ("filled".into(), "1970-01-01 00:00:05.000000".into(), 9, 1)
    );
    let (versions, title): (i64, String) = one!(
        db,
        "SELECT (SELECT COUNT(*) FROM message_versions WHERE message_id=1),title FROM chats WHERE id=-4"
    );
    assert_eq!((versions, title), (0, "Existing".into()));
    db.close().await;
}

#[tokio::test]
async fn sqlite_import_preserves_creation_microseconds() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    ensure_account(&db, 9, 1, "Synthetic").await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("result.json"), EXPORT).unwrap();
    fs::write(dir.path().join("file.bin"), "synthetic").unwrap();
    import(
        &db,
        dir.path(),
        &dir.path().join("media"),
        &Options {
            account_id: 1,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let Database::Sqlite(pool) = db else {
        unreachable!()
    };
    for sql in [
        "SELECT created_at FROM messages",
        "SELECT created_at FROM chats",
        "SELECT created_at FROM users",
    ] {
        let values: Vec<String> = sqlx::query_scalar(sql).fetch_all(&pool).await.unwrap();
        assert!(!values.is_empty(), "{sql}");
        for stamp in values {
            assert_eq!(
                stamp.split_once('.').map(|(_, fraction)| fraction.len()),
                Some(6),
                "{sql}: {stamp}"
            );
        }
    }
}

#[path = "../../ta-db/tests/people/mod.rs"]
mod people;

/// An export knows only an id and one display name. It names a person without
/// a name, adds a missing one, and empties or replaces nothing.
async fn people_of_an_export(db: Database) {
    let phone = Some("+10000000000");
    let full = [Some("First"), Some("Last"), Some("handle"), phone];
    let mut wrong = Vec::new();
    for (stored, kept) in [
        (Some(full), full),
        (
            Some([None, None, Some("handle"), phone]),
            [Some("Export"), None, Some("handle"), phone],
        ),
        (
            Some([Some(" "), None, Some("handle"), None]),
            [Some("Export"), None, Some("handle"), None],
        ),
        (
            Some([Some("\u{a0}"), None, Some("handle"), None]),
            [Some("Export"), None, Some("handle"), None],
        ),
        (None, [Some("Export"), None, None, None]),
    ] {
        people::seed(&db, 8, stored, false).await;
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("result.json"),
            r#"{"id":5,"type":"private_group","name":"Group","messages":[
            {"id":1,"date_unixtime":"3","from_id":"user8","from":"Export","text":"x"}]}"#,
        )
        .unwrap();
        let options = Options {
            account_id: 1,
            ..Default::default()
        };
        import(&db, dir.path(), &dir.path().join("media"), &options)
            .await
            .unwrap();
        let row = people::read(&db, "users", 8).await;
        if row != (kept.map(|f| f.map(str::to_owned)), false) {
            wrong.push(format!("{stored:?}: {row:?}"));
        }
    }
    assert_eq!(wrong, Vec::<String>::new());
}

#[tokio::test]
async fn an_import_empties_no_field_of_a_stored_user() {
    people_of_an_export(people::sqlite().await).await;
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn an_import_empties_no_field_of_a_stored_user_on_postgres() {
    let (_cluster, db) = people::postgres().await;
    people_of_an_export(db).await;
}
