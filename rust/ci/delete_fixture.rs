// SPDX-License-Identifier: GPL-3.0-or-later
//! Two owners of the same dialog, with separate attachments and a shared avatar.
use std::{fs, path::Path};
use ta_config::Config;
use ta_db::Database;

pub const CHANNEL: i64 = -1_000_000_000_007;

pub async fn fixture(postgres: bool, suite: &str, root: &Path, id: i64) -> Database {
    let kind = match id {
        CHANNEL => "channel",
        -7 => "group",
        7 => "private",
        _ => unreachable!(),
    };
    let url = if postgres {
        let socket = std::env::var("TA_DELETE_TEST_SOCKET").unwrap();
        assert!(Path::new(&socket).join("delete-fixture").is_file());
        format!("postgresql://fixture@localhost/{suite}_{kind}?host={socket}")
    } else {
        "sqlite::memory:".into()
    };
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    let sql = format!("INSERT INTO accounts(id,telegram_user_id) VALUES(2,22);
        INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
            (1,{id},'first','{kind}',1),(2,{id},'second','{kind}',1);
        INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
            SELECT account_id,id,1,CURRENT_TIMESTAMP,0,0 FROM chats;
        INSERT INTO media(account_id,chat_id,message_id,id,downloaded,file_name,file_path)
            SELECT account_id,id,1,'clip',1,'clip'||account_id,'{id}/clip'||account_id FROM chats;
        INSERT INTO media_versions(account_id,chat_id,message_id,media_id,downloaded,date,captured_at,file_path)
            SELECT account_id,id,1,'old',1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'{id}/old'||account_id FROM chats;
        INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at)
            SELECT account_id,id,'done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP FROM media;");
    match &db {
        Database::Sqlite(pool) => sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(pool)
            .await
            .unwrap()
            .rows_affected(),
        Database::Postgres(pool) => sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(pool)
            .await
            .unwrap()
            .rows_affected(),
    };
    for path in ["clip1", "clip2", "old1", "old2", "thumb.jpg"]
        .map(|name| root.join(id.to_string()).join(name))
        .into_iter()
        .chain([root.join(format!("avatars/chats/{id}.jpg"))])
    {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"fixture").unwrap();
    }
    db
}

pub fn config(root: &Path, key: &str, id: i64, other: &str, extra: (&str, &str)) -> Config {
    let key1 = format!("TG_ACCOUNT_1_{key}");
    let key2 = format!("TG_ACCOUNT_2_{key}");
    let mut cfg = Config::from_map([
        ("TG_ACCOUNT_1_API_ID", "1"),
        ("TG_ACCOUNT_1_API_HASH", "example"),
        ("TG_ACCOUNT_1_PHONE_NUMBER", "+10000000001"),
        ("TG_ACCOUNT_2_API_ID", "2"),
        ("TG_ACCOUNT_2_API_HASH", "example"),
        ("TG_ACCOUNT_2_PHONE_NUMBER", "+10000000002"),
        (&key1, &id.to_string()),
        (&key2, other),
        extra,
        ("EXCLUDE_DELETE_EXISTING", "true"),
        ("SKIP_MEDIA_DELETE_EXISTING", "true"),
    ])
    .unwrap();
    cfg.media_path = root.to_owned();
    cfg
}

pub async fn check(db: &Database, root: &Path, id: i64, media: i64, chats: i64) {
    const COUNTS:&str="SELECT (SELECT count(*) FROM chats WHERE id=$1),(SELECT count(*) FROM messages WHERE chat_id=$1),
        (SELECT count(*) FROM media WHERE chat_id=$1),(SELECT count(*) FROM media_versions),(SELECT count(*) FROM media_transcripts)";
    let rows: (i64, i64, i64, i64, i64) = match db {
        Database::Sqlite(pool) => sqlx::query_as(COUNTS)
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap(),
        Database::Postgres(pool) => sqlx::query_as(COUNTS)
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap(),
    };
    let folder = root.join(id.to_string());
    let files =
        ["clip1", "old1", "clip2", "old2", "thumb.jpg"].map(|name| folder.join(name).is_file());
    assert_eq!(
        (rows, files),
        (
            (chats, chats, media, media, media),
            [media == 2, media == 2, true, true, true]
        ),
        "only the exact account may remove data for {id}"
    );
    assert!(root.join(format!("avatars/chats/{id}.jpg")).is_file());
}

// Re-run a real cleanup in a child so the test can inspect both stderr
// writers. The scheduler calls the same sweep again on each tick.
pub fn inspect_warnings(test: &str, option: &str, count: usize) -> bool {
    const CHILD: &str = "TA_TEST_EXACT_DELETE_WARNINGS";
    if std::env::var_os(CHILD).is_some() {
        // As the program does before it runs a command.
        ta_say::log_archive("INFO");
        return false;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    let warnings: Vec<_> = err.lines().filter(|line| line.contains(option)).collect();
    assert_eq!(
        warnings.len(),
        count,
        "expected one warning per corrected run: {err}"
    );
    for line in warnings {
        // Time, name, level and text. The time may hold any digit.
        let parts: Vec<_> = line.splitn(4, " - ").collect();
        let [_, name, "WARNING", text] = parts[..] else {
            panic!("{line}")
        };
        assert!(
            name.starts_with("telegram_archive.")
                && text.contains("1 ")
                && text.contains("full ID")
                && text.contains("-100...")
                && text.contains("basic group")
                && !text.contains('7')
                && !text.contains("Room"),
            "{line}"
        );
    }
    true
}
