// SPDX-License-Identifier: GPL-3.0-or-later
//! An export with values that PostgreSQL refuses.
#![cfg(unix)]
use cluster::{Cluster, accept, huge, list, refuse, sqlite};
use serde_json::json;
use ta_db::Database;
use ta_import::{ChatKey, ChatPatch, Message, Storage, media::Media};
use ta_import_store::ImportStore;

#[path = "../../ta-backup/tests/refused/cluster.rs"]
mod cluster;

const Z: &str = "a\0b";
const KEY: ChatKey = ChatKey {
    account_id: 1,
    chat_id: -9,
};

fn message(id: i64, text: &str) -> Message {
    let raw = json!({"poll":{"question":Z,"answers":[Z]},"typed":"\\u0000"});
    Message {
        id,
        date: "2024-02-29T12:34:56".parse().unwrap(),
        sender_id: Some(21),
        sender_name: Some(Z.into()),
        text: text.into(),
        edit_date: None,
        reply_to_msg_id: None,
        is_outgoing: None,
        raw_data: raw.as_object().unwrap().clone(),
    }
}

fn file(id: &str, message_id: i64) -> Media {
    Media {
        id: id.into(),
        message_id,
        kind: "document".into(),
        file_name: format!("n\0{}", "ñ".repeat(300)),
        file_path: "-9/file".into(),
        file_size: 3,
        mime_type: Some(format!("m\0{}", "x".repeat(200))),
        width: Some(u64::MAX),
        height: Some(1 << 31),
        duration: Some(7),
        downloaded: true,
        download_date: None,
        content_hash: None,
    }
}

/// The import runs beside the runtime, as the command does.
async fn import<T: Send + 'static>(
    db: &Database,
    op: impl FnOnce(&mut ImportStore) -> T + Send + 'static,
) -> T {
    let mut store = ImportStore::new(db.clone(), tokio::runtime::Handle::current());
    tokio::task::spawn_blocking(move || op(&mut store))
        .await
        .unwrap()
}

async fn each_value(db: Database) {
    let pg = db.is_postgres();
    for _ in 0..2 {
        // The second run of the same export changes nothing.
        import(&db, |store| {
            let patch = ChatPatch {
                kind: Some("group"),
                first_name: Some(Z.into()),
                title: Some(format!("t\0{}", "ñ".repeat(300))),
            };
            store.upsert_chat(KEY, patch).unwrap();
            store
                .set_first_name(21, &format!("f\0{}", "ñ".repeat(300)))
                .unwrap();
            let batch = vec![message(1, "one"), message(3, Z), message(4, "four")];
            store.upsert_messages(KEY, batch).unwrap();
            store.upsert_media(KEY, file("a", 3)).unwrap();
            assert!(store.publish_media(KEY, file("b", 4)).unwrap());
        })
        .await;
    }
    let mark = if pg { '\u{fffd}' } else { '\0' };
    let wide = |c: char, n: usize| format!("{c}{mark}{}", "ñ".repeat(if pg { n - 2 } else { 300 }));
    let z = Z.replace('\0', &mark.to_string());
    for (sql, value) in [
        ("SELECT text FROM messages WHERE id=3", z.clone()),
        ("SELECT sender_name FROM messages WHERE id=3", z.clone()),
        ("SELECT first_name FROM chats", z),
        ("SELECT title FROM chats", wide('t', 255)),
        ("SELECT first_name FROM users WHERE id=21", wide('f', 255)),
        ("SELECT DISTINCT file_name FROM media", wide('n', 255)),
        (
            "SELECT DISTINCT mime_type FROM media",
            wide('m', 100)
                .replace('ñ', "x")
                .chars()
                .take(if pg { 100 } else { 202 })
                .collect(),
        ),
        (
            "SELECT DISTINCT CAST(COALESCE(width,-1)+COALESCE(height,-1) AS TEXT)||' '||duration FROM media",
            "-2 7".into(),
        ),
        (
            "SELECT CAST(count(*) AS TEXT) FROM message_versions",
            "0".into(),
        ),
    ] {
        let stored = list(&db, sql).await;
        assert!(stored == value, "{sql} {pg}: {stored:?}");
    }
    let raw = list(&db, "SELECT raw_data FROM messages WHERE id=3").await;
    assert_eq!(raw.contains(r"a\ufffdb"), pg, "{raw}");
    assert_eq!(raw.contains(r"a\u0000b"), !pg, "{raw}");
    assert!(raw.contains(r#""typed": "\\u0000""#), "{raw}");
}

#[tokio::test]
async fn sqlite_takes_each_value_as_it_is() {
    each_value(sqlite().await).await;
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn postgres_takes_each_value_as_9x_does() {
    let cluster = Cluster::new();
    each_value(cluster.database("values").await).await;
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_text_too_big_to_search_is_shortened() {
    let cluster = Cluster::new();
    let db = cluster.database("big").await;
    for _ in 0..2 {
        import(&db, |store| {
            store.upsert_chat(KEY, ChatPatch::default()).unwrap();
            store
                .upsert_messages(KEY, vec![message(3, &huge())])
                .unwrap();
        })
        .await;
    }
    let start: String = huge().chars().take(100_000).collect();
    assert!(list(&db, "SELECT text FROM messages").await == start);
    assert_eq!(
        list(&db, "SELECT CAST(count(*) AS TEXT) FROM message_versions").await,
        "0"
    );
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_refused_message_costs_only_itself_and_another_error_stops_the_import() {
    let cluster = Cluster::new();
    let db = cluster.database("rows").await;
    refuse(&db, "messages", "NEW.id=3", "22P05").await;
    let batch = || vec![message(1, "one"), message(3, "three"), message(4, "four")];
    import(&db, move |store| {
        store.upsert_chat(KEY, ChatPatch::default()).unwrap();
        store.upsert_messages(KEY, batch()).unwrap();
    })
    .await;
    assert_eq!(
        list(&db, "SELECT CAST(id AS TEXT) FROM messages ORDER BY id").await,
        "1,4"
    );
    refuse(&db, "messages", "NEW.id=3", "53100").await;
    let full = import(&db, move |store| store.upsert_messages(KEY, batch())).await;
    assert!(full.is_err());
    accept(&db, "messages").await;
    import(&db, move |store| store.upsert_messages(KEY, batch()))
        .await
        .unwrap();
    assert_eq!(
        list(&db, "SELECT CAST(id AS TEXT) FROM messages ORDER BY id").await,
        "1,3,4"
    );
}

const EXPORT: &str = r#"{"chats":{"list":[
  {"id":9,"type":"private_group","name":"First","messages":[
    {"id":1,"date_unixtime":"1","text":"one","file":"good.bin"},
    {"id":3,"date_unixtime":"3","text":"three","file":"bad.bin"},
    {"id":4,"date_unixtime":"4","text":"four"}]},
  {"id":10,"type":"private_group","name":"Second","messages":[
    {"id":1,"date_unixtime":"1","text":"later"}]}
]}}"#;

/// The files under this folder, but not the folders.
fn on_disk(root: &std::path::Path) -> Vec<String> {
    let mut names = vec![];
    for chat in std::fs::read_dir(root).unwrap() {
        for file in std::fs::read_dir(chat.unwrap().path()).unwrap() {
            names.push(file.unwrap().file_name().into_string().unwrap());
        }
    }
    names.sort();
    names
}

/// A real import, with one batch for all and with one for each message.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_refused_message_leaves_its_file_and_the_count_out() {
    let cluster = Cluster::new();
    for (name, batch_size) in [("whole", 500), ("single", 1)] {
        let db = cluster.database(name).await;
        refuse(&db, "messages", "NEW.id=3", "22P05").await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("result.json"), EXPORT).unwrap();
        std::fs::write(dir.path().join("good.bin"), b"good").unwrap();
        std::fs::write(dir.path().join("bad.bin"), b"bad").unwrap();
        let root = dir.path().join("media");
        let mut options = ta_import_store::Options {
            batch_size,
            ..Default::default()
        };
        let run = async |options: &ta_import_store::Options| {
            let done = ta_import_store::import(&db, dir.path(), &root, options).await;
            let done = done.unwrap();
            let chats: Vec<_> = done.details.iter().map(|c| (c.messages, c.media)).collect();
            (chats, done.total_messages, done.total_media)
        };
        let rows = "SELECT chat_id||' '||id FROM messages ORDER BY chat_id DESC,id";
        let files = "SELECT CAST(message_id AS TEXT) FROM media ORDER BY message_id";
        let sync =
            "SELECT last_message_id||' '||message_count FROM sync_status ORDER BY chat_id DESC";
        // No file waits for another try, so the import leaves no marker.
        let key = ta_import::marker_key(options.account_id);
        let marker = format!("SELECT value FROM metadata WHERE key='{key}'");
        // The same export again changes nothing.
        for merge in [false, true] {
            options.merge = merge;
            assert_eq!(run(&options).await, (vec![(2, 1), (1, 0)], 3, 1), "{name}");
            assert_eq!(list(&db, rows).await, "-9 1,-9 4,-10 1", "{name}");
            assert_eq!(list(&db, files).await, "1", "{name}");
            assert_eq!(on_disk(&root).len(), 1, "{name}");
            assert_eq!(list(&db, sync).await, "4 2,1 1", "{name}");
            assert_eq!(list(&db, &marker).await, "", "{name}");
        }
        // Once the database takes it, the next import brings both.
        accept(&db, "messages").await;
        assert_eq!(run(&options).await, (vec![(3, 2), (1, 0)], 4, 2), "{name}");
        assert_eq!(list(&db, files).await, "1,3", "{name}");
        assert_eq!(on_disk(&root).len(), 2, "{name}");
        assert_eq!(list(&db, sync).await, "4 3,1 1", "{name}");
        db.close().await;
    }
}

/// As in 9.x, a chat of which nothing was stored gets no sync position.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_chat_with_only_refused_messages_has_no_position() {
    let cluster = Cluster::new();
    let db = cluster.database("none").await;
    refuse(&db, "messages", "NEW.chat_id=-9", "22P05").await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("result.json"), EXPORT).unwrap();
    std::fs::write(dir.path().join("good.bin"), b"good").unwrap();
    std::fs::write(dir.path().join("bad.bin"), b"bad").unwrap();
    let options = ta_import_store::Options::default();
    let root = dir.path().join("media");
    let done = ta_import_store::import(&db, dir.path(), &root, &options).await;
    let done = done.unwrap();
    assert_eq!((done.total_messages, done.total_media), (1, 0));
    assert!(!root.join("-9").exists());
    let sync = "SELECT chat_id||' '||last_message_id FROM sync_status";
    assert_eq!(list(&db, sync).await, "-10 1");
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_refused_message_is_named_by_its_number() {
    if !cluster::logged_again(
        "a_refused_message_is_named_by_its_number",
        &[
            "The database refused a message, trying each of its batch alone: 22P05",
            "The database refused a message, set aside: message 3: 22P05",
        ],
    ) {
        return;
    }
    let cluster = Cluster::new();
    let db = cluster.database("named").await;
    refuse(&db, "messages", "NEW.id=3", "22P05").await;
    import(&db, |store| {
        store.upsert_chat(KEY, ChatPatch::default()).unwrap();
        let batch = vec![message(1, "one"), message(3, "three")];
        assert_eq!(store.upsert_messages(KEY, batch).unwrap(), [3]);
    })
    .await;
}
