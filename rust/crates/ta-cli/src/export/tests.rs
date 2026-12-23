// SPDX-License-Identifier: GPL-3.0-or-later
//! Synthetic archives only. Exercise the real parser, handlers and writers.
use crate::Commands;
use serde_json::{Value, json};
use std::{fs, path::Path};
use ta_command::Environment;
use ta_db::Database;

const SEED: &str = r#"
INSERT INTO accounts(id,label) VALUES(2,'second');
INSERT INTO chats(account_id,id,ref,type,title,username,last_synced_message_id) VALUES
 (1,-7,'other','private','Other','sample',0),
 (2,-7,'42','private','Example!','Sample',0),
 (2,42,'sibling','group','Sibling','other',0);
INSERT INTO users(id,first_name,last_name,username,is_bot) VALUES(4,'Test','Sender','handle',0);
INSERT INTO users(id,is_bot) VALUES(5,0),(6,0);
INSERT INTO messages(account_id,chat_id,id,sender_id,sender_name,date,text,is_outgoing,is_pinned,created_at,raw_data) VALUES
 (1,-7,1,NULL,NULL,'2025-02-01 00:00:00.000000','other-account',0,0,'2025-02-01 00:00:00',NULL),
 (2,42,1,NULL,NULL,'2025-02-01 00:00:00.000000','sibling-chat',0,0,'2025-02-01 00:00:00',NULL),
 (2,-7,2,4,NULL,'2025-02-01 12:00:00.123400','second',0,0,'2025-02-01 12:00:00',NULL),
 (2,-7,1,4,'  Former  ','2025-02-01 00:00:00.000000','first & last',1,1,'2025-02-01 12:00:00','{"geo":{"lat":1},"extra":"private"}'),
 (2,-7,3,NULL,NULL,'2025-02-02 00:00:00','later',0,0,'2025-02-02 00:00:00',NULL);
UPDATE messages SET edit_hide=1,is_deleted=1,deleted_at='2025-02-02 12:00:00' WHERE id=1;
INSERT INTO media(account_id,chat_id,message_id,id,type,file_name,file_path,downloaded) VALUES
 (1,-7,1,'current','video','other-account','other-file',1),
 (2,42,1,'other','video','sibling-chat','sibling-file',1),
 (2,-7,1,'aaa','photo','pending.jpg','pending-file',0),
 (2,-7,1,'current','video','clip.mp4','-7/clip.mp4',1),
 (2,-7,1,'unsafe','photo','unsafe.jpg','../outside.jpg',1);
INSERT INTO message_versions(account_id,chat_id,message_id,date,change_hash,text,entities,captured_at) VALUES
 (1,-7,1,'2025-02-01 12:00:00','other','other-account',NULL,'2025-03-10 00:00:00'),
 (2,-7,1,'2025-01-31 12:00:00','old','draft','[]','2025-02-01 12:01:00'),
 (2,-7,1,'2025-01-31 12:00:00','new','revised','[{"type":"bold"}]','2025-02-01 12:03:00');
INSERT INTO media_versions(account_id,chat_id,message_id,media_id,date,captured_at,downloaded,file_path) VALUES
 (2,-7,1,'before','2025-01-01 00:00:00','2025-01-01 00:00:01',1,'old-path'),
 (2,-7,1,'prior','2025-01-31 12:00:00','2025-02-01 12:03:00',1,'old-path');
INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at,text,words,diarize,copied_from_id) VALUES
 (2,'prior','done','2025-02-01 12:00:00','2025-02-01 12:00:00','older','bad',NULL,22),
 (2,'current','done','2025-02-01 12:01:00','2025-02-01 12:01:00','newest','[1]',TRUE,22),
 (1,'current','done','2025-02-01 12:01:00','2025-02-01 12:01:00','other-account','[]',NULL,NULL);
INSERT INTO message_snapshots(account_id,chat_id,message_id,kind,payload,observed_at) VALUES
 (2,-7,1,'poll','{"votes":4}','2025-02-10 00:00:00'),
 (2,42,1,'poll','{"sibling-chat":true}','2025-03-10 00:00:00');
INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,observed_at) VALUES
 (2,-7,1,'👍',4,'2025-02-01 12:00:00.000001'),
 (2,-7,1,'👍',3,'2025-02-01 12:00:00');
INSERT INTO reactions(account_id,chat_id,message_id,emoji,user_id,count,removed_at) VALUES
 (2,-7,1,'👍',4,2,NULL),(2,-7,1,'👍',5,3,NULL),(2,-7,1,'gone',6,1,'2025-02-01 12:01:00');
WITH RECURSIVE ids(n) AS (SELECT 4 UNION ALL SELECT n+1 FROM ids WHERE n<260)
INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned,created_at)
SELECT 2,-7,n,'2025-02-03 00:00:00','page',0,0,'2025-02-03 00:00:00' FROM ids;
"#;

struct Fixture(Vec<(String, String)>);

impl Fixture {
    fn new(settings: &[(&str, &str)]) -> Self {
        let owned = |&(key, value): &(&str, &str)| (key.to_owned(), value.to_owned());
        Self(settings.iter().map(owned).collect())
    }
    async fn run(&mut self, args: &[&str], expected: u8) -> (String, String) {
        let (mut out, mut err) = (vec![], vec![]);
        let code = ta_command::run(
            "telegram-archive",
            args.iter().copied(),
            Environment::from_map(self.0.iter().cloned()),
            &mut Commands,
            &mut out,
            &mut err,
        )
        .await;
        let err = String::from_utf8(err).unwrap();
        assert_eq!(code, expected, "{args:?}: {err}");
        (String::from_utf8(out).unwrap(), err)
    }
}

/// One entry under the export's top folder, read in process.
fn read_zip(zip: &Path, entry: &str) -> Vec<u8> {
    let mut archive = zip::ZipArchive::new(fs::File::open(zip).unwrap()).unwrap();
    for i in 0..archive.len() {
        let mut file = archive.by_index(i).unwrap();
        if file
            .name()
            .unwrap()
            .split_once('/')
            .is_some_and(|(_, rest)| rest == entry)
        {
            let mut out = Vec::new();
            std::io::Read::read_to_end(&mut file, &mut out).unwrap();
            return out;
        }
    }
    panic!("{entry}")
}

async fn assert_changed_since_flat_paging(url: &str, f: &mut Fixture, root: &Path) {
    use super::source::Source;
    use jiff::civil::date;
    use ta_export::{
        ChatQuery, ChatSource,
        backup::{BackupQuery, BackupSource},
    };

    let db = Database::connect(url).await.unwrap();

    // 1. Recovery backup export: 261 qualifying rows span 3 pages (128 + 128 + 5).
    let mut source = Source::begin(&db).await.unwrap();
    let (backup_rows, backup_queries) = tokio::task::spawn_blocking(move || {
        let rows = BackupSource::messages(
            &mut source,
            BackupQuery {
                chat_id: None,
                start: None,
                end: None,
                changed_since: Some(date(2025, 2, 2).at(0, 0, 0, 0)),
            },
        )
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
        let queries = source.recorded_sql();
        (rows, queries)
    })
    .await
    .unwrap();
    assert_eq!(backup_rows.len(), 261);
    assert!(
        backup_queries.iter().all(|sql| !sql.contains("OFFSET")),
        "export paging must not use OFFSET"
    );
    assert_eq!(
        backup_queries
            .iter()
            .filter(|sql| sql.contains("captured_at>="))
            .count(),
        1,
        "change-key subqueries must run once per snapshot, not once per page"
    );
    let backup_parent_pages: Vec<_> = backup_queries
        .iter()
        .filter(|sql| sql.contains("FROM messages m") && !sql.contains("captured_at>="))
        .collect();
    assert_eq!(backup_parent_pages.len(), 3);
    for sql in backup_parent_pages {
        assert!(
            sql.contains("(m.account_id,m.chat_id,m.id) IN (VALUES "),
            "per-page parent query must look up bounded keys: {sql}"
        );
    }

    // 2. Chat export: 259 qualifying rows span 3 pages (128 + 128 + 3), skipping id=2.
    let mut source = Source::begin(&db).await.unwrap();
    let (chat_rows, chat_queries) = tokio::task::spawn_blocking(move || {
        let rows = ChatSource::messages(
            &mut source,
            ChatQuery {
                account_id: 2,
                chat_id: -7,
                from: None,
                to: None,
                changed_since: Some(date(2025, 2, 2).at(0, 0, 0, 0)),
            },
            false,
        )
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
        let queries = source.recorded_sql();
        (rows, queries)
    })
    .await
    .unwrap();
    let chat_ids: Vec<_> = chat_rows
        .iter()
        .map(|row| row["id"].as_i64().unwrap())
        .collect();
    let mut expected_ids = vec![1];
    expected_ids.extend(3..=260);
    assert_eq!(chat_ids, expected_ids);
    assert!(chat_queries.iter().all(|sql| !sql.contains("OFFSET")));
    assert_eq!(
        chat_queries
            .iter()
            .filter(|sql| sql.contains("captured_at>="))
            .count(),
        1
    );
    let chat_parent_pages: Vec<_> = chat_queries
        .iter()
        .filter(|sql| sql.contains("FROM messages m") && !sql.contains("captured_at>="))
        .collect();
    assert_eq!(chat_parent_pages.len(), 3);
    for sql in chat_parent_pages {
        assert!(sql.contains("(m.account_id,m.chat_id,m.id) IN (VALUES "));
    }

    // 3. Empty change set runs only the key query and zero page/child queries.
    let mut source = Source::begin(&db).await.unwrap();
    let (empty_len, empty_queries) = tokio::task::spawn_blocking(move || {
        let len = ChatSource::messages(
            &mut source,
            ChatQuery {
                account_id: 2,
                chat_id: -7,
                from: None,
                to: None,
                changed_since: Some(date(2099, 1, 1).at(0, 0, 0, 0)),
            },
            false,
        )
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .len();
        (len, source.recorded_sql())
    })
    .await
    .unwrap();
    assert_eq!(empty_len, 0);
    assert_eq!(empty_queries.len(), 1);
    db.close().await;

    // 4. Full export equality across multiple pages when every row qualifies.
    let full_backup = root.join("nested/full-backup.json");
    let changed_backup = root.join("nested/changed-backup.json");
    f.run(&["export", "-o", full_backup.to_str().unwrap()], 0)
        .await;
    f.run(
        &[
            "export",
            "-o",
            changed_backup.to_str().unwrap(),
            "--changed-since",
            "2025-01-01",
        ],
        0,
    )
    .await;
    let full_json: Value = serde_json::from_slice(&fs::read(&full_backup).unwrap()).unwrap();
    let changed_json: Value = serde_json::from_slice(&fs::read(&changed_backup).unwrap()).unwrap();
    assert_eq!(changed_json["statistics"], full_json["statistics"]);
    assert_eq!(changed_json["chats"], full_json["chats"]);
    assert_eq!(changed_json["messages"], full_json["messages"]);

    let (full_chat, _) = f
        .run(
            &["export-chat", "--chat=-7", "--account", "2", "-o", "-"],
            0,
        )
        .await;
    let (changed_chat, _) = f
        .run(
            &[
                "export-chat",
                "--chat=-7",
                "--account",
                "2",
                "--changed-since",
                "2025-01-01",
                "-o",
                "-",
            ],
            0,
        )
        .await;
    let full_messages = full_chat.split_once("\n  \"messages\": ").unwrap().1;
    let changed_messages = changed_chat.split_once("\n  \"messages\": ").unwrap().1;
    assert_eq!(changed_messages, full_messages);
}

/// `--changed-since` must return exactly the qualifying subset of the full
/// export, in the full export's order. The fixture puts every page boundary
/// inside a date tie that spans three accounts and three chats, and uses all
/// six change sources (one exactly at the bound). The expected key set comes
/// from the generator rule, not from SQL.
async fn assert_changed_since_is_ordered_subset(url: &str, f: &mut Fixture, root: &Path) {
    use std::collections::HashSet;
    const DATES: [&str; 6] = [
        "2026-02-01 00:00:00",
        "2026-02-01 00:00:00.123400",
        "2026-02-02 00:00:00",
        "2026-02-03 00:00:00",
        "2026-02-03 00:00:00.000001",
        "2026-03-01 12:00:00",
    ];
    const CHATS: [i64; 3] = [9001, -9002, 9003];
    let values = |rows: Vec<String>| rows.join(",");
    let (mut chats, mut msgs, mut versions, mut media, mut snaps, mut history) =
        (vec![], vec![], vec![], vec![], vec![], vec![]);
    let mut expected = HashSet::new();
    for a in 1..=3i64 {
        for (ci, c) in CHATS.into_iter().enumerate() {
            chats.push(format!("({a},{c},'q{a}_{ci}','group','Q',0)"));
            let n = match (a, c) {
                (2, 9001) => 400,
                (3, 9001) => 300,
                _ => 60,
            };
            for i in 1..=n {
                let date = DATES[(a as usize * 7 + ci * 3 + i as usize) % DATES.len()];
                let created = if i % 5 == 0 {
                    "2026-02-20 00:00:00"
                } else {
                    "2026-01-01 00:00:00"
                };
                let deleted = match (i % 7, i % 11) {
                    (0, _) => "'2026-02-21 00:00:00'",
                    (_, 0) => "'2026-01-10 00:00:00'",
                    _ => "NULL",
                };
                msgs.push(format!(
                    "({a},{c},{i},'{date}','t',0,0,'{created}',{deleted})"
                ));
                if i % 3 == 0 {
                    versions.push(format!(
                        "({a},{c},{i},'{date}','h{c}_{i}','v','2026-02-22 00:00:00')"
                    ));
                }
                if i % 13 == 0 {
                    versions.push(format!(
                        "({a},{c},{i},'{date}','g{c}_{i}','v','2026-01-05 00:00:00')"
                    ));
                }
                if i % 17 == 0 {
                    media.push(format!(
                        "({a},{c},{i},'q{a}_{c}_{i}','{date}','2026-02-25 00:00:00',1,'p')"
                    ));
                }
                if i % 19 == 0 {
                    snaps.push(format!("({a},{c},{i},'poll','{{}}','2026-03-01 00:00:00')"));
                }
                if i % 4 == 1 {
                    history.push(format!("({a},{c},{i},'x',2,'2026-02-15 00:00:00')"));
                }
                if i % 5 == 0
                    || i % 7 == 0
                    || i % 3 == 0
                    || i % 17 == 0
                    || i % 19 == 0
                    || i % 4 == 1
                {
                    expected.insert((a, c, i));
                }
            }
        }
    }
    let seed = format!(
        "INSERT INTO accounts(id,label) VALUES(3,'third');
        INSERT INTO chats(account_id,id,ref,type,title,last_synced_message_id) VALUES {};
        INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned,created_at,deleted_at) VALUES {};
        INSERT INTO message_versions(account_id,chat_id,message_id,date,change_hash,text,captured_at) VALUES {};
        INSERT INTO media_versions(account_id,chat_id,message_id,media_id,date,captured_at,downloaded,file_path) VALUES {};
        INSERT INTO message_snapshots(account_id,chat_id,message_id,kind,payload,observed_at) VALUES {};
        INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,observed_at) VALUES {};",
        values(chats), values(msgs), values(versions), values(media), values(snaps), values(history)
    );
    let db = Database::connect(url).await.unwrap();
    match &db {
        Database::Sqlite(pool) => drop(
            sqlx::raw_sql(sqlx::AssertSqlSafe(seed.clone()))
                .execute(pool)
                .await
                .unwrap(),
        ),
        Database::Postgres(pool) => drop(
            sqlx::raw_sql(sqlx::AssertSqlSafe(seed.clone()))
                .execute(pool)
                .await
                .unwrap(),
        ),
    }
    db.close().await;

    let (full, changed) = (
        root.join("subset-full.json"),
        root.join("subset-changed.json"),
    );
    f.run(&["export", "-o", full.to_str().unwrap()], 0).await;
    f.run(
        &[
            "export",
            "-o",
            changed.to_str().unwrap(),
            "--changed-since",
            "2026-02-15 00:00:00",
        ],
        0,
    )
    .await;
    let read = |p: &Path| serde_json::from_slice::<Value>(&fs::read(p).unwrap()).unwrap();
    let key = |m: &Value| {
        (
            m["account_id"].as_i64().unwrap(),
            m["chat_id"].as_i64().unwrap(),
            m["id"].as_i64().unwrap(),
        )
    };
    let want: Vec<Value> = read(&full)["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| expected.contains(&key(m)))
        .cloned()
        .collect();
    assert_eq!(want.len(), expected.len());
    assert!(want.len() > 3 * 128, "the subset must span several pages");
    assert_eq!(read(&changed)["messages"].as_array().unwrap(), &want);

    // One account's chat: same subset rule, chat export shape.
    let (all, _) = f
        .run(&["export-chat", "--chat", "q2_0", "-o", "-"], 0)
        .await;
    let (some, _) = f
        .run(
            &[
                "export-chat",
                "--chat",
                "q2_0",
                "--changed-since",
                "2026-02-15 00:00:00",
                "-o",
                "-",
            ],
            0,
        )
        .await;
    let (all, some): (Value, Value) = (
        serde_json::from_str(&all).unwrap(),
        serde_json::from_str(&some).unwrap(),
    );
    let want: Vec<Value> = all["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| expected.contains(&(2, 9001, m["id"].as_i64().unwrap())))
        .cloned()
        .collect();
    assert!(want.len() > 2 * 128);
    assert_eq!(some["messages"].as_array().unwrap(), &want);
}

async fn exercise(root: &Path, url: &str) {
    let db = Database::connect(url).await.unwrap();
    db.migrate().await.unwrap();
    match &db {
        Database::Sqlite(pool) => {
            sqlx::raw_sql(SEED).execute(pool).await.unwrap();
        }
        Database::Postgres(pool) => {
            sqlx::raw_sql(SEED).execute(pool).await.unwrap();
        }
    }
    db.close().await;
    let mut f = Fixture::new(&[
        ("BACKUP_PATH", root.to_str().unwrap()),
        ("SESSION_DIR", root.join("session").to_str().unwrap()),
        ("DATABASE_URL", url),
        ("THUMBNAIL_CACHE_DIR", root.join("thumbs").to_str().unwrap()),
        ("LOG_LEVEL", "ERROR"),
    ]);
    let (_, err) = f.run(&["export-chat", "--chat=-7", "-o", "-"], 2).await;
    assert!(err.contains("accounts 1, 2 all hold that chat; pass --account."));
    let (_, err) = f
        .run(
            &["export-chat", "--chat", "42", "--account", "9", "-o", "-"],
            1,
        )
        .await;
    assert!(err.contains("Chat not found."));
    let (out, _) = f
        .run(
            &[
                "export-chat",
                "--chat",
                "@sAmPle",
                "--account",
                "2",
                "--from",
                "2025-02-01",
                "--to",
                "2025-02-01",
                "-o",
                "-",
            ],
            0,
        )
        .await;
    for secret in [
        "other-account",
        "sibling-chat",
        "-7/clip.mp4",
        "copied_from_id",
        "file_path",
        "old-path",
        "raw_data",
        "extra",
    ] {
        assert!(!out.contains(secret), "{secret}");
    }
    let chat: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        chat["chat"],
        json!({"id":-7,"ref":"42","type":"private","title":"Example!","username":"Sample"})
    );
    let rows = chat["messages"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let first = &rows[0];
    assert_eq!(first["date"], "2025-02-01T00:00:00");
    assert_eq!(first["sender"]["name"], "Former");
    assert_eq!(first["is_deleted"], true);
    assert_eq!(first["edit_hide"], 1);
    assert_eq!(first["media_payload"], json!({"geo":{"lat":1}}));
    assert_eq!(first["media"][0]["media_id"], "current");
    assert_eq!(first["versions"][0]["media_only"], true);
    assert_eq!(first["versions"][1]["media"], json!([]));
    assert_eq!(first["versions"][2]["media"][0]["media_id"], "prior");
    assert_eq!(first["versions"][2]["entities"], json!([{"type":"bold"}]));
    assert_eq!(first["transcripts"][0]["diarize"], true);
    assert_eq!(first["transcripts"][0]["words"], json!([1]));
    assert_eq!(first["transcripts"][1]["words"], json!([]));
    assert_eq!(first["transcripts"][1]["text"], "older");
    assert_eq!(first["snapshots"][0]["payload"], json!({"votes":4}));
    let history = &first["reaction_history"];
    assert_eq!(history[0]["count"], 3);
    assert_eq!(history[0]["observed_at"], "2025-02-01T12:00:00");
    assert_eq!(history[1]["observed_at"], "2025-02-01T12:00:00.000001");
    assert_eq!(rows[1]["date"], "2025-02-01T12:00:00.123400");
    assert_eq!(rows[1]["sender"]["name"], "Test Sender");
    assert!(rows[1].get("transcripts").is_none());

    // Python iter_export_json uses one compact, spaced object per line,
    // with filters in their original spelling and no final newline.
    let json_file = root.join("one.json");
    f.run(
        &[
            "export-chat",
            "--chat",
            "42",
            "--from",
            "2025-02-01T12:00:00.1234",
            "--to",
            "2025-02-02T00:00:00",
            "-o",
            json_file.to_str().unwrap(),
        ],
        0,
    )
    .await;
    assert_eq!(
        fs::read_to_string(json_file).unwrap(),
        r#"{
  "chat": {"id": -7, "ref": "42", "type": "private", "title": "Example!", "username": "Sample"},
  "filters": {"from": "2025-02-01T12:00:00.1234", "to": "2025-02-02T00:00:00"},
  "messages": [
    {"id": 2, "date": "2025-02-01T12:00:00.123400", "sender": {"name": "Test Sender", "username": "handle"}, "text": "second", "is_outgoing": false, "reply_to": null, "is_deleted": false, "deleted_at": null, "edit_date": null, "edit_hide": null, "media": [], "versions": [], "reaction_history": [], "snapshots": []}
  ]
}"#
    );

    // The numeric ref outranks the chat id. A new poll state qualifies
    // the parent, and older edits and media must travel with it.
    let (out, _) = f
        .run(
            &[
                "export-chat",
                "--chat",
                "42",
                "--changed-since",
                "2025-02-10T01:00+01:00",
                "-o",
                "-",
            ],
            0,
        )
        .await;
    let delta: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(delta["filters"]["changed_since"], "2025-02-10T00:00:00");
    assert_eq!(delta["messages"], json!([first]));
    let (out, _) = f
        .run(
            &[
                "export-chat",
                "--chat=-7",
                "--account",
                "2",
                "--from",
                "2025-02-01",
                "-o",
                "-",
            ],
            0,
        )
        .await;
    let all: Value = serde_json::from_str(&out).unwrap();
    let ids: Vec<_> = all["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, (1..=260).collect::<Vec<_>>());

    let file = root.join("nested/backup.json");
    let path = file.to_str().unwrap();
    f.run(
        &[
            "export",
            "-o",
            path,
            "-c",
            "-7",
            "-s",
            "2025-02-01",
            "-e",
            "2025-02-01",
        ],
        0,
    )
    .await;
    let backup: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(
        backup["statistics"],
        json!({"total_messages":2,"total_chats":3,"total_message_versions":4,"total_transcripts":3,"total_message_snapshots":1})
    );
    assert_eq!(backup["chats"].as_array().unwrap().len(), 3);
    assert_eq!(
        backup["chats"][0]["last_message_date"],
        "2025-02-03 00:00:00"
    );
    assert_eq!(backup["messages"][0]["account_id"], 1);
    let saved = &backup["messages"][1];
    assert_eq!(saved["account_id"], 2);
    assert_eq!(saved["sender_name"], "Former");
    assert_eq!(saved["raw_data"], r#"{"geo":{"lat":1},"extra":"private"}"#);
    assert_eq!(saved["is_deleted"], 1);
    assert_eq!(saved["date"], "2025-02-01 00:00:00");
    assert_eq!(saved["versions"][2]["date"], "2025-01-31 12:00:00");
    assert_eq!(saved["transcripts"], first["transcripts"]);
    assert!(!saved.to_string().contains("file_path"));
    f.run(&["export", "-o", path, "--changed-since", "2025-02-10"], 0)
        .await;
    let changed: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(changed["statistics"]["total_messages"], 3);
    f.run(&["export", "-o", path], 0).await;
    let unfiltered: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    assert_eq!(unfiltered["statistics"]["total_messages"], 262);
    assert_eq!(unfiltered["messages"][261]["id"], 260);

    fs::create_dir_all(root.join("media/-7")).unwrap();
    fs::write(root.join("media/-7/clip.mp4"), b"fixture-video").unwrap();
    // The viewer scopes a configured cache by the media root it serves.
    let posters =
        ta_export::media::thumbnail_cache_dir(&root.join("media"), Some(&root.join("thumbs")))
            .join("320/-7");
    fs::create_dir_all(&posters).unwrap();
    fs::write(posters.join("clip.mp4.webp"), b"fixture-poster").unwrap();
    fs::write(root.join("outside.jpg"), b"private").unwrap();
    let zip = root.join("export.zip");
    let path = zip.to_str().unwrap();
    fs::write(&zip, b"keep").unwrap();
    f.run(&["export-chat", "--chat", "42", "-o", path], 2).await;
    assert_eq!(fs::read(&zip).unwrap(), b"keep");
    f.run(
        &[
            "export-chat",
            "--chat",
            "42",
            "--format",
            "html",
            "--to",
            "2025-02-01",
            "--media",
            "video,photo",
            "-o",
            path,
            "--force",
        ],
        0,
    )
    .await;
    let index = String::from_utf8(read_zip(&zip, "index.html")).unwrap();
    assert!(index.contains(&format!("by Archive-TG {}.</p>", ta_export::APP_VERSION)));
    assert_eq!(read_zip(&zip, "video_files/1_1.mp4"), b"fixture-video");
    assert_eq!(
        read_zip(&zip, "video_files/1_1_thumb.webp"),
        b"fixture-poster"
    );
    let html = String::from_utf8(read_zip(&zip, "messages.html")).unwrap();
    for expected in [
        "first &amp; last",
        "👍 5",
        "newest",
        "Missing from the archive",
        "Not downloaded",
    ] {
        assert!(html.contains(expected), "{expected}");
    }
    assert!(
        !html.contains("other-account") && !html.contains("gone") && !html.contains("photos/1_2")
    );
    f.run(
        &[
            "export-chat",
            "--chat",
            "42",
            "--format",
            "html",
            "--to",
            "2025-02-01",
            "--media",
            "video",
            "--no-players",
            "-o",
            path,
            "--force",
        ],
        0,
    )
    .await;
    let html = String::from_utf8(read_zip(&zip, "messages.html")).unwrap();
    assert!(html.contains("video_files/1_1.mp4") && !html.contains("<video "));
    fs::File::create(root.join("media/-7/clip.mp4"))
        .unwrap()
        .set_len(1_048_577)
        .unwrap();
    f.run(
        &[
            "export-chat",
            "--chat",
            "42",
            "--format",
            "html",
            "--to",
            "2025-02-01",
            "--media",
            "video",
            "--max-file-mb",
            "1",
            "-o",
            path,
            "--force",
        ],
        0,
    )
    .await;
    let html = String::from_utf8(read_zip(&zip, "messages.html")).unwrap();
    assert!(html.contains("Larger than the 1 MB limit") && !html.contains("video_files/"));
    assert_changed_since_flat_paging(url, &mut f, root).await;
    assert_changed_since_is_ordered_subset(url, &mut f, root).await;
}

#[tokio::test]
async fn failed_read_preserves_existing_destination() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let url = ta_db::sqlite_url(&dir.join("test.db")).unwrap();
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = db else {
        unreachable!()
    };
    sqlx::raw_sql("INSERT INTO chats(id,ref,type,title,last_synced_message_id) VALUES (1,'sample','group','Chat',0);
        INSERT INTO messages(id,chat_id,date,is_outgoing,is_pinned) VALUES(1,1,'invalid synthetic date',0,0);").execute(&pool).await.unwrap();
    pool.close().await;
    let mut f = Fixture::new(&[
        ("BACKUP_PATH", dir.to_str().unwrap()),
        ("SESSION_DIR", dir.join("session").to_str().unwrap()),
        ("DATABASE_URL", &url),
        ("LOG_LEVEL", "ERROR"),
    ]);
    let file = dir.join("original");
    fs::write(&file, "keep").unwrap();
    let (_, err) = f
        .run(
            &[
                "export-chat",
                "--chat",
                "sample",
                "-o",
                file.to_str().unwrap(),
                "--force",
            ],
            1,
        )
        .await;
    assert!(err.contains("Export failed") && !err.contains("invalid synthetic date"));
    assert_eq!(fs::read(&file).unwrap(), b"keep");
    assert!(
        dir.read_dir().unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".part"))
    );
}

#[tokio::test]
async fn sqlite_commands() {
    let root = tempfile::tempdir().unwrap();
    exercise(
        root.path(),
        &ta_db::sqlite_url(&root.path().join("test.db")).unwrap(),
    )
    .await;
}

#[tokio::test]
#[ignore = "set TA_CLI_EXPORT_TEST_POSTGRES to an empty disposable PostgreSQL database"]
async fn postgres_commands() {
    let root = tempfile::tempdir().unwrap();
    let url = std::env::var("TA_CLI_EXPORT_TEST_POSTGRES").unwrap();
    exercise(root.path(), &url).await;
}
