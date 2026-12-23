// SPDX-License-Identifier: GPL-3.0-or-later
//! A SQLite archive whose values PostgreSQL refuses, moved to PostgreSQL and to SQLite.
#![cfg(unix)]
use cluster::{Cluster, huge, list, run, texts};
use std::path::Path;
use ta_db::Database;
use ta_merge::{MergeOptions, merge_archives};

#[path = "../../ta-backup/tests/refused/cluster.rs"]
mod cluster;

const SEED: &str = r#"UPDATE accounts SET telegram_user_id=43,label='incoming' WHERE id=1;
INSERT INTO users(id,is_bot,first_name) VALUES(20,0,'Person');
INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES(1,-9,'AAAAAAAAAAAAAAAAAAAAAA','group',1),(1,-10,'BBBBBBBBBBBBBBBBBBBBBB','group',1);
INSERT INTO chat_folders(account_id,id,ref,title) VALUES(1,2,'CCCCCCCCCCCCCCCCCCCCCC','F');
INSERT INTO forum_topics(account_id,id,chat_id,title) VALUES(1,1,-9,'T');
INSERT INTO sync_status(account_id,chat_id,last_message_id,message_count) VALUES(1,-9,1,1);
INSERT INTO messages(account_id,id,chat_id,date,text,is_outgoing,is_pinned) VALUES(1,1,-9,'2024-02-29 12:34:56','one',0,0),(1,1,-10,'2024-02-29 12:34:56','fine',0,0);
INSERT INTO media(account_id,id,chat_id,message_id,type,downloaded) VALUES(1,'file',-9,1,'document',0);
INSERT INTO message_versions(account_id,chat_id,message_id,date,change_hash,text) VALUES(1,-9,1,'2024-02-29 12:34:56','h','old');
INSERT INTO media_versions(account_id,chat_id,message_id,media_id,date,captured_at,downloaded) VALUES(1,-9,1,'before','2024-02-29 12:34:56','2024-02-29 12:34:56',0);
INSERT INTO message_snapshots(account_id,chat_id,message_id,kind,payload,observed_at) VALUES(1,-9,1,'poll','{}','2024-02-29 12:34:56');
INSERT INTO reactions(account_id,chat_id,message_id,emoji,count) VALUES(1,-9,1,'ok',1);
INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,observed_at,source) VALUES(1,-9,1,'ok',1,'2024-02-29 12:34:56','backup');
INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at,text) VALUES(1,'file','completed','2024-02-29 12:34:56','2024-02-29 12:34:56','Speech');
INSERT INTO custom_emoji(document_id) VALUES(5);"#;

/// An archive of 10.0 in a file, with what `change` makes of it.
async fn source(dir: &Path, change: &str) -> String {
    let url = format!("sqlite:///{}", dir.join("source.db").display());
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    run(&db, SEED).await;
    run(&db, change).await;
    db.close().await;
    url
}

async fn target(db: &Database) {
    run(db, "UPDATE accounts SET telegram_user_id=42 WHERE id=1").await;
}

async fn merge(source: String, target_url: String, dir: &Path) -> Result<(), String> {
    let options = MergeOptions {
        source,
        target_url,
        target_media: dir.join("media"),
        ..Default::default()
    };
    let merged = merge_archives(&options).await;
    merged.map(drop).map_err(|e| e.to_string())
}

/// SQLite holds a zero character, so a dry run finds the same ref there too.
#[tokio::test]
async fn a_dry_run_into_sqlite_finds_a_ref_with_a_zero_character() {
    let dir = tempfile::tempdir().unwrap();
    let change = "UPDATE chats SET ref='A'||char(0)||'B' WHERE id=-9";
    let source = source(dir.path(), change).await;
    let folder = dir.path().join("target");
    std::fs::create_dir(&folder).unwrap();
    let target_url = format!("sqlite:///{}", folder.join("target.db").display());
    let db = Database::connect(&target_url).await.unwrap();
    db.migrate().await.unwrap();
    target(&db).await;
    let chat = "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
                VALUES(1,-5,'A'||char(0)||'B','group',0)";
    run(&db, chat).await;
    db.close().await;
    let options = MergeOptions {
        source,
        target_url,
        target_media: folder.join("media"),
        dry_run: true,
        ..Default::default()
    };
    let error = merge_archives(&options).await.unwrap_err().to_string();
    assert!(error.contains("1 chat ref(s) in the source"), "{error}");
}

/// Every text and number column of every copied table, at once.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn every_column_takes_a_bad_value() {
    let cluster = Cluster::new();
    let db = cluster.database("walk").await;
    target(&db).await;
    let columns = texts(
        &db,
        "SELECT table_name||' '||column_name||' '||data_type||' '||COALESCE(character_maximum_length,0)||' '||is_nullable
         FROM information_schema.columns WHERE table_schema='public' AND table_name IN ('users','chats',
         'chat_folders','forum_topics','sync_status','messages','media','message_versions','media_versions',
         'message_snapshots','reactions','reaction_history','media_transcripts','custom_emoji')
         AND data_type IN ('text','character varying','integer','bigint') AND column_name NOT LIKE '%\\_id'
         AND column_name NOT IN ('id','ref','file_path','downloaded','text_search') ORDER BY 1",
    )
    .await;
    assert!(columns.len() >= 90, "{}", columns.len());
    let json = ["raw_data", "entities", "rich_message", "payload"];
    let (mut change, mut checks) = (String::new(), vec![]);
    for column in columns.iter().flatten() {
        let words: Vec<_> = column.split(' ').collect();
        let (table, field, nullable) = (words[0], words[1], words[words.len() - 1] == "YES");
        let limit: usize = words[words.len() - 2].parse().unwrap();
        let (value, expected) = if column.contains(" integer ") || column.contains(" bigint ") {
            let highest = if column.contains(" bigint ") {
                i64::MAX
            } else {
                i32::MAX.into()
            };
            let expected = if nullable {
                "NULL".into()
            } else {
                highest.to_string()
            };
            ("1e30".to_owned(), expected)
        } else if json.contains(&field) {
            let expected = r#"{"a":"x\ufffdy","typed":"\\u0000"}"#;
            (
                r#"'{"a":"x\u0000y","typed":"\\u0000"}'"#.into(),
                expected.into(),
            )
        } else {
            let tail = "ñ".repeat(600);
            let all = format!("x\u{fffd}{tail}");
            let limit = if limit == 0 { usize::MAX } else { limit };
            (
                format!("'x'||char(0)||'{tail}'"),
                all.chars().take(limit).collect(),
            )
        };
        let only = if table == "messages" || table == "chats" {
            " WHERE rowid=1"
        } else {
            ""
        };
        change += &format!("UPDATE {table} SET {field}={value}{only};\n");
        let field = format!("COALESCE(CAST({field} AS TEXT),'NULL')");
        checks.push((
            column,
            format!(
                "SELECT {field} FROM {table} ORDER BY {field}={}",
                quoted(&expected)
            ),
            expected,
        ));
    }
    let dir = tempfile::tempdir().unwrap();
    let source = source(dir.path(), &change).await;
    merge(source, cluster.url("walk"), dir.path())
        .await
        .unwrap();
    for (column, sql, expected) in checks {
        let rows = texts(&db, &sql).await;
        assert!(
            rows.last().unwrap().as_ref() == Some(&expected),
            "{column}: {:?}",
            rows.last()
        );
    }
    // The other chat is as it was.
    let fine = "SELECT text||(SELECT count(*) FROM messages) FROM messages WHERE chat_id=-10";
    assert_eq!(list(&db, fine).await, "fine2");
}

fn quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// A value that says what a row is, or that a grant names, is never changed:
/// not cut, not cleaned, and not stored without the spaces at its end.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_name_that_does_not_fit_stops_the_whole_move() {
    let cluster = Cluster::new();
    let mut failed = vec![];
    for (table, column, limit) in [
        ("chats", "ref", 22),
        ("chat_folders", "ref", 22),
        ("media", "id", 255),
        ("media", "telegram_file_id", 32),
    ] {
        let fits = "r".repeat(limit);
        for (case, bad) in [
            format!("'{fits}x'"),
            // Equal up to the limit: two of them must never become one.
            format!("'{fits}'||rowid"),
            format!("'{fits}   '"),
            "'secret'||char(0)".into(),
        ]
        .into_iter()
        .enumerate()
        {
            // A target of its own: what one case writes says nothing of the next.
            let name: &'static str = format!("{table}_{column}_{case}").leak();
            let db = cluster.database(name).await;
            target(&db).await;
            let dir = tempfile::tempdir().unwrap();
            let change = format!("UPDATE {table} SET {column}={bad}");
            // Two chats cannot have the same ref.
            let only = if table == "chats" && !bad.contains("rowid") {
                " WHERE id=-9"
            } else {
                ""
            };
            let source = source(dir.path(), &(change + only)).await;
            let value = format!("SELECT {column} FROM {table} ORDER BY 1");
            let before = read(&source, &value).await;
            let out = std::process::Command::new(env!("CARGO_BIN_EXE_ta-merge"))
                .env("DATABASE_URL", cluster.url(name))
                .env("BACKUP_PATH", dir.path())
                .args(["merge", "--source", &source])
                .output()
                .unwrap();
            let error = String::from_utf8(out.stderr).unwrap();
            let mut rows = String::new();
            for table in [
                "accounts",
                "users",
                "chats",
                "chat_folders",
                "messages",
                "media",
            ] {
                rows += &list(&db, &format!("SELECT CAST(count(*) AS TEXT) FROM {table}")).await;
            }
            let named = error.contains(&format!(" {table} row"));
            let shown = error.contains("secret") || error.contains(&fits);
            if (out.status.code(), named, shown, &*rows) != (Some(1), true, false, "100000") {
                let stored = list(&db, &value).await;
                failed.push(format!("{table}.{column}={bad}: {rows} {stored:?} {error}"));
                continue;
            }
            assert_eq!(read(&source, &value).await, before, "{table}.{column}");
            assert!(!dir.path().join("media").exists());
            db.close().await;
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
}

async fn read(url: &str, sql: &str) -> String {
    let db = Database::connect(url).await.unwrap();
    let rows = list(&db, sql).await;
    db.close().await;
    rows
}

/// Logins, share links and sessions stay in their own install.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn no_login_moves_with_the_archive() {
    let cluster = Cluster::new();
    let db = cluster.database("logins").await;
    target(&db).await;
    let long = "n".repeat(300);
    let dir = tempfile::tempdir().unwrap();
    let change = format!(
        "INSERT INTO viewer_accounts(username,password_hash,salt) VALUES('{long}a','h','s'),('{long}b','h','s'),('n'||char(0),'h','s');
         INSERT INTO viewer_tokens(label,token_hash,token_salt,created_by,allowed_chat_ids) VALUES('{long}','h','s','m','[]');
         INSERT INTO viewer_sessions(token,username,role,created_at,last_accessed) VALUES('t','{long}','viewer',1,1);"
    );
    let source = source(dir.path(), &change).await;
    merge(source, cluster.url("logins"), dir.path())
        .await
        .unwrap();
    for table in [
        "viewer_accounts",
        "viewer_tokens",
        "viewer_sessions",
        "push_subscriptions",
    ] {
        let count = format!("SELECT CAST(count(*) AS TEXT) FROM {table}");
        assert_eq!(list(&db, &count).await, "0", "{table}");
    }
    assert_eq!(
        list(&db, "SELECT CAST(count(*) AS TEXT) FROM messages").await,
        "2"
    );
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_text_too_big_to_search_is_shortened() {
    let cluster = Cluster::new();
    let db = cluster.database("big").await;
    target(&db).await;
    let dir = tempfile::tempdir().unwrap();
    let big = huge();
    let change = format!(
        "UPDATE messages SET text='{big}' WHERE chat_id=-9; UPDATE media_transcripts SET text='{big}';
         UPDATE messages SET text='{}' WHERE chat_id=-10",
        "word ".repeat(60_000)
    );
    let source = source(dir.path(), &change).await;
    merge(source, cluster.url("big"), dir.path()).await.unwrap();
    let start: String = big.chars().take(100_000).collect();
    for sql in [
        "SELECT text FROM messages WHERE chat_id=-9",
        "SELECT text FROM media_transcripts",
    ] {
        assert!(list(&db, sql).await == start, "{sql}");
    }
    // Long, and still small enough to search.
    let whole = "SELECT CAST(length(text) AS TEXT) FROM messages WHERE chat_id=-10";
    assert_eq!(list(&db, whole).await, "300000");
}

#[tokio::test]
async fn a_sqlite_target_takes_each_value_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:///{}", dir.path().join("target.db").display());
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    target(&db).await;
    let change = "UPDATE messages SET text='a'||char(0)||'b' WHERE chat_id=-9;
        UPDATE users SET first_name=printf('%.300c','x'); UPDATE chats SET ref='r'||char(0) WHERE id=-9";
    let source = source(dir.path(), change).await;
    merge(source, url, dir.path()).await.unwrap();
    assert_eq!(
        list(&db, "SELECT text FROM messages WHERE chat_id=-9").await,
        "a\0b"
    );
    assert_eq!(
        list(&db, "SELECT first_name FROM users").await,
        "x".repeat(300)
    );
    assert_eq!(list(&db, "SELECT ref FROM chats WHERE id=-9").await, "r\0");
}
