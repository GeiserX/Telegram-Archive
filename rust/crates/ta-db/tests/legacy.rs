//! Synthetic tables from the SQLite 021 schema, without secondary indexes.
use ta_db::{Database, Error, HEAD};

const SEED: &str = r#"
INSERT INTO chats (id,type,title,last_synced_message_id) VALUES (-42,'group','archived',7);
INSERT INTO messages(id,chat_id,text,date,is_outgoing,is_pinned) VALUES(7,-42,'orchard',CURRENT_TIMESTAMP,1,0);
INSERT INTO users(id,is_bot) VALUES (81,0);
INSERT INTO reactions(id,message_id,chat_id,emoji,user_id,count) VALUES(8,7,-42,'custom_71',81,2);
INSERT INTO media(id,message_id,chat_id,downloaded,file_path) VALUES('a',7,-42,1,'media/-42/a');
INSERT INTO message_versions(id,message_id,chat_id,date,change_hash) VALUES(5,7,-42,CURRENT_TIMESTAMP,'saved');
INSERT INTO chat_folders(id,title) VALUES (3,'folder');
INSERT INTO chat_folder_members VALUES (3,-42);
INSERT INTO forum_topics(id,chat_id,title) VALUES(1,-42,'topic');
INSERT INTO sync_status(chat_id,last_message_id,message_count) VALUES(-42,7,1);
INSERT INTO viewer_accounts(username,password_hash,salt,allowed_chat_ids)
    VALUES ('viewer','x','y','[-42, 999, "-42"]'), ('all','x','z',NULL);
INSERT INTO viewer_sessions(token,username,role,allowed_chat_ids,created_at,last_accessed)
    VALUES ('s','viewer','user','invalid',1,2);
INSERT INTO viewer_tokens(token_hash,token_salt,created_by,allowed_chat_ids) VALUES ('t','s','admin','[]');
INSERT INTO push_subscriptions(endpoint,p256dh,auth,allowed_chat_ids) VALUES('p','q','r','[-42]');
"#;

async fn fixture(url: &str) -> (Database, sqlx::SqlitePool) {
    let db = Database::connect(url).await.unwrap();
    let Database::Sqlite(pool) = db.clone() else {
        unreachable!()
    };
    let mut conn = pool.acquire().await.unwrap();
    sqlx::raw_sql(include_str!("021.sql"))
        .execute(&mut *conn)
        .await
        .unwrap();
    sqlx::raw_sql(SEED).execute(&mut *conn).await.unwrap();
    conn.return_to_pool().await;
    (db, pool)
}

#[tokio::test]
async fn preserve_account_rows_refs_and_grants() {
    let (db, pool) = fixture("sqlite::memory:").await;
    sqlx::raw_sql("PRAGMA foreign_keys=OFF;
        INSERT INTO sync_status(chat_id,last_message_id,message_count) VALUES(-1000000000099,1,1);
        INSERT INTO forum_topics(id,chat_id,title) VALUES(5,-13,'other');
        INSERT INTO chat_folder_members VALUES(3,52);
        INSERT INTO messages(id,chat_id,text,date,is_outgoing,is_pinned) VALUES(7,88,'second',CURRENT_TIMESTAMP,0,1);
        PRAGMA foreign_keys=ON;").execute(&pool).await.unwrap();
    db.migrate().await.unwrap();
    let token: String = sqlx::query_scalar("SELECT ref FROM chats WHERE id=-42")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(token.len(), 22);
    assert!(
        token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    );
    let folder_refs: Vec<Option<String>> =
        sqlx::query_scalar("SELECT ref FROM chat_folders ORDER BY account_id,id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(folder_refs.len(), 1);
    let folder_ref = folder_refs[0].as_deref().unwrap();
    assert_eq!(folder_ref.len(), 22);
    assert!(
        folder_ref
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM chat_folders WHERE ref IS NOT NULL
             AND ref IN (SELECT ref FROM chat_folders GROUP BY ref HAVING COUNT(*) > 1)",
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        0
    );
    db.migrate().await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT ref FROM chats WHERE id=-42")
            .fetch_one(&pool)
            .await
            .unwrap(),
        token
    );
    let types: Vec<String> =
        sqlx::query_scalar("SELECT type FROM chats WHERE account_id=1 AND title='' ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(types, ["supergroup", "group", "private", "private"]);
    let grants: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT allowed_accounts,allowed_chat_refs FROM (SELECT allowed_accounts, allowed_chat_refs FROM viewer_accounts ORDER BY id)
        UNION ALL SELECT allowed_accounts,allowed_chat_refs FROM viewer_sessions
        UNION ALL SELECT allowed_accounts,allowed_chat_refs FROM viewer_tokens
        UNION ALL SELECT allowed_accounts,allowed_chat_refs FROM push_subscriptions",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        grants,
        vec![
            (
                Some("[1]".into()),
                Some(format!(r#"["{token}", "{token}"]"#))
            ),
            (None, None),
            (Some("[]".into()), Some("[]".into())),
            (Some("[1]".into()), Some("[]".into())),
            (Some("[1]".into()), Some(format!(r#"["{token}"]"#)))
        ]
    );
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM messages m
        JOIN reactions r ON r.account_id=m.account_id AND r.chat_id=m.chat_id AND r.message_id=m.id
        JOIN message_versions v ON v.account_id=m.account_id AND v.chat_id=m.chat_id AND v.message_id=m.id
        JOIN media a ON a.account_id=m.account_id AND a.chat_id=m.chat_id AND a.message_id=m.id
        JOIN chat_folder_members f ON f.account_id=m.account_id AND f.chat_id=m.chat_id
        JOIN forum_topics t ON t.account_id=m.account_id AND t.chat_id=m.chat_id
        WHERE m.account_id=1 AND m.id=7 AND m.is_outgoing=1 AND r.id=8 AND r.user_id=81
          AND v.id=5 AND v.change_hash='saved' AND a.file_path='media/-42/a' AND f.folder_id=3 AND t.id=1")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(count, 1);
    assert!(
        sqlx::query("PRAGMA foreign_key_check")
            .fetch_optional(&pool)
            .await
            .unwrap()
            .is_none()
    );
    sqlx::raw_sql("INSERT INTO accounts(label) VALUES('other');
        INSERT INTO chats(account_id,id,type,ref,last_synced_message_id) VALUES(2,-42,'group','other',0);
        INSERT INTO messages(account_id,id,chat_id,date,is_outgoing,is_pinned) VALUES(2,7,-42,CURRENT_TIMESTAMP,0,0);
        INSERT INTO message_versions(account_id,message_id,chat_id,date,change_hash) VALUES(2,7,-42,CURRENT_TIMESTAMP,'saved');
        INSERT INTO reactions(account_id,message_id,chat_id,emoji,user_id,count) VALUES(2,7,-42,'custom_71',81,2);")
        .execute(&pool).await.unwrap();
}

#[tokio::test]
async fn late_failure_restores_legacy_schema_and_rows() {
    assert_late_rollback("sqlite::memory:").await;
    let dir = tempfile::tempdir().unwrap();
    assert_late_rollback(&format!("sqlite:///{}/late.db", dir.path().display())).await;
}

async fn assert_late_rollback(url: &str) {
    let (db, pool) = fixture(url).await;
    let mut conn = pool.acquire().await.unwrap();
    if url != "sqlite::memory:" {
        sqlx::query("PRAGMA journal_mode=WAL")
            .execute(&mut *conn)
            .await
            .unwrap();
    }
    sqlx::raw_sql("CREATE TRIGGER deny BEFORE UPDATE ON alembic_version BEGIN SELECT RAISE(ABORT,'failure'); END;")
        .execute(&mut *conn).await.unwrap();
    conn.return_to_pool().await;
    assert_eq!(db.migrate().await, Err(Error::Sql));
    let after = db.capabilities().await.unwrap();
    assert_eq!(after.revision.as_deref(), Some("021"));
    assert!(!after.has_column("chats", "ref") && !after.has_table("accounts"));
    let mut conn = pool.acquire().await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM chat_folder_members")
            .fetch_one(&mut *conn)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("PRAGMA foreign_keys")
            .fetch_one(&mut *conn)
            .await
            .unwrap(),
        1
    );
    conn.return_to_pool().await;
    drop_denial(&pool).await;
    db.migrate().await.unwrap();
}

async fn drop_denial(pool: &sqlx::SqlitePool) {
    // Pool executors return the WAL handle in a background task. Make
    // it idle before the exclusive upgrade drains this pool's readers.
    let mut conn = pool.acquire().await.unwrap();
    sqlx::query("DROP TRIGGER deny")
        .execute(&mut *conn)
        .await
        .unwrap();
    conn.return_to_pool().await;
}

#[tokio::test]
async fn legacy_upgrade_waits_for_returning_wal_readers() {
    use std::sync::Arc;
    use tokio::sync::Semaphore;
    use tokio::time::{Duration, timeout};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("retry.db");
    let url = ta_db::sqlite_url(&path).unwrap();
    let (setup, _) = fixture(&url).await;
    setup.close().await;

    let entered = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .after_release({
            let (entered, release) = (entered.clone(), release.clone());
            move |_, _| {
                let (entered, release) = (entered.clone(), release.clone());
                Box::pin(async move {
                    entered.add_permits(1);
                    release.acquire().await.unwrap().forget();
                    Ok(true)
                })
            }
        })
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(path))
        .await
        .unwrap();
    let db = Database::Sqlite(pool.clone());

    // Both reads have finished, but neither WAL handle is idle yet.
    for _ in 0..2 {
        sqlx::query("SELECT count(*) FROM users")
            .fetch_one(&pool)
            .await
            .unwrap();
    }
    entered.acquire_many(2).await.unwrap().forget();
    assert_eq!((pool.size(), pool.num_idle()), (2, 0));

    // Keep polling the same upgrade while the two readers return separately.
    let mut upgrade = std::pin::pin!(db.migrate());
    for _ in 0..2 {
        if let Ok(early) = timeout(Duration::from_millis(30), &mut upgrade).await {
            panic!("upgrade finished with a WAL reader still returning: {early:?}");
        }
        release.add_permits(1);
    }
    assert_eq!(upgrade.await, Ok(()));
}

#[tokio::test]
async fn checked_out_wal_reader_cannot_stall_upgrade_forever() {
    let dir = tempfile::tempdir().unwrap();
    let url = ta_db::sqlite_url(&dir.path().join("held.db")).unwrap();
    let (db, pool) = fixture(&url).await;
    let mut reader = pool.acquire().await.unwrap();
    sqlx::query("SELECT id FROM chats")
        .fetch_one(&mut *reader)
        .await
        .unwrap();
    let result = tokio::time::timeout(std::time::Duration::from_secs(2), db.migrate())
        .await
        .expect("upgrade waited indefinitely for its own reader");
    assert_eq!(result, Err(Error::UpgradeBusy));
    reader.close().await.unwrap();
    db.migrate().await.unwrap();
}

#[tokio::test]
async fn independent_wal_connection_still_blocks_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let url = ta_db::sqlite_url(&dir.path().join("reader.db")).unwrap();
    let (db, _) = fixture(&url).await;
    let reader = Database::connect(&url).await.unwrap();
    assert_eq!(db.migrate().await, Err(Error::UpgradeBusy));
    assert_eq!(
        reader.capabilities().await.unwrap().revision.as_deref(),
        Some("021")
    );
    reader.close().await;
    db.migrate().await.unwrap();
}

// Python never enforces foreign keys on SQLite. A folder delete leaves its
// members, as can reaction, user and media deletes. Python 022 and 037 carry
// these rows forward, so the upgrade must too, without weakening the pool.
const ORPHANS: &str = "PRAGMA foreign_keys=OFF;
    DELETE FROM chat_folders WHERE id=3;
    INSERT INTO reactions(message_id,chat_id,emoji,count) VALUES(99,-42,'x',1);
    INSERT INTO media(id,message_id,chat_id,downloaded) VALUES('o',99,-42,0);
    UPDATE reactions SET user_id=424242 WHERE id=8;
    PRAGMA foreign_keys=ON;";

async fn counts(pool: &sqlx::SqlitePool) -> Vec<i64> {
    let mut counts = Vec::new();
    for table in [
        "chats",
        "messages",
        "media",
        "reactions",
        "message_versions",
        "chat_folders",
        "chat_folder_members",
        "forum_topics",
        "sync_status",
        "users",
    ] {
        counts.push(
            sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
                .fetch_one(pool)
                .await
                .unwrap(),
        );
    }
    counts
}

async fn violations(pool: &sqlx::SqlitePool) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> =
        sqlx::query_as("SELECT \"table\", parent FROM pragma_foreign_key_check")
            .fetch_all(pool)
            .await
            .unwrap();
    rows.sort();
    rows
}

async fn enforced(pool: &sqlx::SqlitePool) -> bool {
    sqlx::query_scalar("PRAGMA foreign_keys")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn orphan_rows_upgrade_like_python() {
    for url in ["sqlite::memory:", "file"] {
        let dir = tempfile::tempdir().unwrap();
        let url = if url == "file" {
            format!("sqlite:///{}/orphans.db", dir.path().display())
        } else {
            url.to_owned()
        };
        let (db, pool) = fixture(&url).await;
        let mut conn = pool.acquire().await.unwrap();
        sqlx::raw_sql(ORPHANS).execute(&mut *conn).await.unwrap();
        drop(conn);
        let before = counts(&pool).await;
        db.migrate().await.unwrap();
        assert_eq!(counts(&pool).await, before, "{url}");
        let carried = [
            ("chat_folder_members", "chat_folders"),
            ("media", "messages"),
            ("reaction_history", "messages"),
            ("reactions", "messages"),
            ("reactions", "users"),
        ]
        .map(|(t, p)| (t.to_owned(), p.to_owned()));
        assert_eq!(violations(&pool).await, carried, "{url}");
        assert_eq!(
            sqlx::query_scalar::<_, Option<i64>>("SELECT user_id FROM reactions WHERE id=8")
                .fetch_one(&pool)
                .await
                .unwrap(),
            Some(424242)
        );
        assert!(enforced(&pool).await, "{url}");

        // A stamped 022-036 archive still backfills 037 from such rows.
        sqlx::raw_sql("DROP TABLE reaction_history; UPDATE alembic_version SET version_num='036'")
            .execute(&pool)
            .await
            .unwrap();
        db.migrate().await.unwrap();
        assert_eq!(violations(&pool).await, carried, "{url}");
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM reaction_history WHERE message_id IN (7,99)"
            )
            .fetch_one(&pool)
            .await
            .unwrap(),
            2
        );
        assert!(enforced(&pool).await, "{url}");
        db.migrate().await.unwrap();
        db.close().await;
    }
}

#[tokio::test]
async fn failed_orphan_upgrade_rolls_back_and_keeps_enforcement() {
    let (db, pool) = fixture("sqlite::memory:").await;
    sqlx::raw_sql(ORPHANS).execute(&pool).await.unwrap();
    // A failed upgrade must leave the pooled connection enforcing keys.
    sqlx::raw_sql("CREATE TRIGGER deny BEFORE UPDATE ON alembic_version BEGIN SELECT RAISE(ABORT,'failure'); END;")
        .execute(&pool).await.unwrap();
    let before = counts(&pool).await;
    assert_eq!(db.migrate().await, Err(Error::Sql));
    assert_eq!(counts(&pool).await, before);
    assert!(!db.capabilities().await.unwrap().has_table("accounts"));
    assert!(enforced(&pool).await);
    sqlx::query("DROP TRIGGER deny")
        .execute(&pool)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    assert!(enforced(&pool).await);
}

#[tokio::test]
async fn interrupted_021_retries_only_empty_batch_copies() {
    let (db, pool) = fixture("sqlite::memory:").await;
    sqlx::raw_sql(
        "UPDATE alembic_version SET version_num='020';
         CREATE TABLE _alembic_tmp_media(id TEXT);
         INSERT INTO _alembic_tmp_media VALUES ('unmerged');",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(db.migrate().await, Err(Error::Legacy));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT id FROM _alembic_tmp_media")
            .fetch_one(&pool)
            .await
            .unwrap(),
        "unmerged"
    );

    sqlx::raw_sql(
        "DELETE FROM _alembic_tmp_media;
         CREATE TRIGGER deny BEFORE UPDATE ON alembic_version
         BEGIN SELECT RAISE(ABORT,'failure'); END;",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(db.migrate().await, Err(Error::Sql));
    let failed = db.capabilities().await.unwrap();
    assert_eq!(failed.revision.as_deref(), Some("020"));
    assert!(failed.has_table("_alembic_tmp_media"));
    assert!(!failed.has_column("chats", "ref"));

    sqlx::query("DROP TRIGGER deny")
        .execute(&pool)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    let upgraded = db.capabilities().await.unwrap();
    assert_eq!(upgraded.revision.as_deref(), Some(HEAD));
    assert!(!upgraded.has_table("_alembic_tmp_media"));
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT file_path FROM media WHERE account_id=1 AND id='a'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        "media/-42/a"
    );
}

#[tokio::test]
async fn unstamped_orm_runs_cleanup_without_rekeying_or_crossing_accounts() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.initialize_viewer().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(r#"INSERT INTO accounts(label) VALUES ('first'),('second');
        INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES(1,2,'one','group',0),(2,2,'two','group',0);
        INSERT INTO messages(account_id,id,chat_id,date,is_outgoing,is_pinned,raw_data) VALUES
            (1,3,2,CURRENT_TIMESTAMP,0,0,'{"action_type":"user_joined"}'),
            (2,3,2,CURRENT_TIMESTAMP,0,0,'{"action_type": "userXjoined"}');
        INSERT INTO media(account_id,id,chat_id,message_id,downloaded) VALUES(1,'a',2,3,0),(2,'a',2,3,0);
        INSERT INTO reaction_history(account_id,chat_id,message_id,emoji,count,observed_at)
            VALUES(1,2,3,'g',1,CURRENT_TIMESTAMP),(2,2,3,'g',1,CURRENT_TIMESTAMP);
        INSERT INTO metadata VALUES ('cached_stats','123'),('stats_calculated_at','456'),('keep','789');"#).execute(pool).await.unwrap();
    db.migrate().await.unwrap();
    assert_eq!(
        db.capabilities().await.unwrap().revision.as_deref(),
        Some(HEAD)
    );
    for query in [
        "SELECT account_id FROM messages",
        "SELECT account_id FROM reaction_history",
        "SELECT account_id FROM media",
    ] {
        assert_eq!(
            sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query))
                .fetch_all(pool)
                .await
                .unwrap(),
            [2]
        );
    }
    let row:(i64,String,String)=sqlx::query_as("SELECT m.account_id,c.ref,a.id FROM messages m
        JOIN chats c ON c.account_id=m.account_id AND c.id=m.chat_id JOIN media a ON a.account_id=m.account_id")
        .fetch_one(pool).await.unwrap();
    assert_eq!(row, (2, "two".into(), "a".into()));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT key FROM metadata")
            .fetch_all(pool)
            .await
            .unwrap(),
        ["keep"]
    );
}

#[tokio::test]
async fn ambiguous_layouts_are_untouched() {
    for change in [
        "ALTER TABLE media ADD COLUMN account_id INTEGER",
        "ALTER TABLE viewer_tokens ADD COLUMN allowed_accounts TEXT",
        "ALTER TABLE messages ADD COLUMN private_extension TEXT",
        "DROP TABLE viewer_sessions",
        "CREATE TABLE old022_chats (id INTEGER)",
        "DELETE FROM alembic_version",
    ] {
        let (db, pool) = fixture("sqlite::memory:").await;
        sqlx::raw_sql(change).execute(&pool).await.unwrap();
        assert!(db.migrate().await.is_err(), "{change}");
        let after = db.capabilities().await.unwrap();
        assert!(!after.has_table("accounts") && !after.has_column("chats", "ref"));
    }
}

#[tokio::test]
async fn file_rebuild_releases_wal_lock() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:///{}/test.db", dir.path().display());
    let (db, pool) = fixture(&url).await;
    sqlx::query("PRAGMA journal_mode=WAL")
        .execute(&pool)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    let reopened = Database::connect(&url).await.unwrap();
    assert_eq!(
        reopened.capabilities().await.unwrap().revision.as_deref(),
        Some(HEAD)
    );
}

#[tokio::test]
async fn immediately_upgrade_a_reopened_wal_archive() {
    for extra_readers in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite:///{}/reopen.db", dir.path().display());
        let (writer, pool) = fixture(&url).await;
        sqlx::query("PRAGMA journal_mode=WAL")
            .execute(&pool)
            .await
            .unwrap();
        writer.close().await;
        let db = Database::connect(&url).await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        assert_eq!(
            db.capabilities().await.unwrap().revision.as_deref(),
            Some("021")
        );
        if extra_readers {
            let mut first = pool.acquire().await.unwrap();
            let mut second = pool.acquire().await.unwrap();
            for conn in [&mut first, &mut second] {
                sqlx::query("SELECT id FROM chats")
                    .fetch_one(&mut **conn)
                    .await
                    .unwrap();
                conn.return_to_pool().await;
            }
        }
        db.migrate().await.unwrap();
        assert_eq!(
            db.capabilities().await.unwrap().revision.as_deref(),
            Some(HEAD)
        );
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE text='orchard'")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
    }
}

#[tokio::test]
async fn occupied_wal_archive_stays_at_021() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:///{}/busy.db", dir.path().display());
    let (db, pool) = fixture(&url).await;
    sqlx::raw_sql("PRAGMA journal_mode=WAL; PRAGMA busy_timeout=10;")
        .execute(&pool)
        .await
        .unwrap();
    let reader = Database::connect(&url).await.unwrap();
    let Database::Sqlite(other) = &reader else {
        unreachable!()
    };
    let mut snapshot = other.begin().await.unwrap();
    sqlx::query("SELECT id FROM chats")
        .fetch_one(&mut *snapshot)
        .await
        .unwrap();
    assert_eq!(db.migrate().await, Err(Error::UpgradeBusy));
    snapshot.rollback().await.unwrap();
    assert_eq!(
        reader.capabilities().await.unwrap().revision.as_deref(),
        Some("021")
    );
    reader.close().await;
    db.migrate().await.unwrap();
}

#[tokio::test]
async fn unstamped_initial_media_normalization_keeps_the_original_payload() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "CREATE TABLE chats(id BIGINT PRIMARY KEY, type TEXT, title TEXT, username TEXT,
            first_name TEXT, last_name TEXT, phone TEXT, description TEXT, participants_count INTEGER,
            last_synced_message_id BIGINT, created_at DATETIME, updated_at DATETIME);
         CREATE TABLE users(id BIGINT PRIMARY KEY, username TEXT, first_name TEXT, last_name TEXT,
            phone TEXT, is_bot INTEGER, created_at DATETIME, updated_at DATETIME);
         CREATE TABLE messages(id BIGINT, chat_id BIGINT, sender_id BIGINT, date DATETIME,
            text TEXT, reply_to_msg_id BIGINT, reply_to_text TEXT, forward_from_id BIGINT,
            edit_date DATETIME, raw_data TEXT, created_at DATETIME, is_outgoing INTEGER,
            media_id TEXT, media_type TEXT, media_path TEXT, PRIMARY KEY(id,chat_id));
         CREATE TABLE media(id TEXT PRIMARY KEY, message_id BIGINT, chat_id BIGINT, type TEXT,
            file_path TEXT, file_name TEXT, file_size BIGINT, mime_type TEXT, width INTEGER,
            height INTEGER, duration INTEGER, downloaded INTEGER, download_date DATETIME, created_at DATETIME);
         CREATE TABLE reactions(id INTEGER PRIMARY KEY, message_id BIGINT, chat_id BIGINT,
            emoji TEXT, user_id BIGINT, count INTEGER, created_at DATETIME);
         CREATE TABLE sync_status(chat_id BIGINT PRIMARY KEY, last_message_id BIGINT,
            last_sync_date DATETIME, message_count INTEGER);
         CREATE TABLE metadata(key TEXT PRIMARY KEY,value TEXT);
         INSERT INTO chats(id,type) VALUES(-1000000000042,'supergroup');
         INSERT INTO messages(id,chat_id,date,media_id,media_type,media_path) VALUES
            (7,-1000000000042,CURRENT_TIMESTAMP,'m','photo','media/42/a'),
            (8,-1000000000042,CURRENT_TIMESTAMP,'n','video','media/42/b');
         INSERT INTO media(id,file_path,downloaded) VALUES('n','media/42/original',1);
         INSERT INTO reactions(message_id,chat_id,emoji,user_id) VALUES(7,-1000000000042,'like',55);"
    ).execute(pool).await.unwrap();
    assert_eq!(
        db.capabilities().await.unwrap().legacy_revision,
        Some("002")
    );
    db.migrate().await.unwrap();
    let media: Vec<(i64, String, i64)> =
        sqlx::query_as("SELECT message_id,file_path,downloaded FROM media ORDER BY message_id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(
        media,
        [
            (7, "media/-1000000000042/a".to_owned(), 1),
            (8, "media/-1000000000042/original".to_owned(), 1)
        ]
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>(
            "SELECT media_path FROM _messages_media_backup ORDER BY id"
        )
        .fetch_all(pool)
        .await
        .unwrap(),
        ["media/42/a", "media/42/b"]
    );
    assert_eq!(
        sqlx::query_as::<_, (Option<i64>, i64)>("SELECT user_id,count FROM reactions")
            .fetch_one(pool)
            .await
            .unwrap(),
        (None, 1)
    );
}

#[tokio::test]
async fn reject_changed_index_semantics_before_rebuild() {
    for ddl in [
        "CREATE UNIQUE INDEX idx_media_type ON media(type)",
        "CREATE INDEX idx_media_type ON media(type) WHERE downloaded=1",
    ] {
        let (db, pool) = fixture("sqlite::memory:").await;
        sqlx::query(sqlx::AssertSqlSafe(ddl))
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(db.migrate().await, Err(Error::Legacy));
        let stored: String =
            sqlx::query_scalar("SELECT sql FROM main.sqlite_schema WHERE name='idx_media_type'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored, ddl);
        assert_eq!(
            db.capabilities().await.unwrap().revision.as_deref(),
            Some("021")
        );
    }
}

#[tokio::test]
async fn absent_key_cannot_grant_orphan_allowance() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let schema = include_str!("021.sql").replace(
        ",\n\tCONSTRAINT fk_media_message FOREIGN KEY(message_id, chat_id) REFERENCES messages (id, chat_id) ON DELETE CASCADE", "");
    assert!(!schema.contains("fk_media_message"));
    sqlx::raw_sql(sqlx::AssertSqlSafe(schema))
        .execute(pool)
        .await
        .unwrap();
    sqlx::raw_sql(SEED).execute(pool).await.unwrap();
    sqlx::raw_sql(ORPHANS).execute(pool).await.unwrap();
    let before = counts(pool).await;
    assert_eq!(db.migrate().await, Err(Error::Incompatible));
    assert_eq!(counts(pool).await, before);
    assert!(enforced(pool).await);
    assert_eq!(
        db.capabilities().await.unwrap().revision.as_deref(),
        Some("021")
    );
}

#[tokio::test]
async fn attached_database_keeps_its_message_indexes() {
    let (db, pool) = fixture("sqlite::memory:").await;
    sqlx::raw_sql(
        "ATTACH ':memory:' AS other;
        CREATE TABLE other.messages(chat_id INTEGER, topic INTEGER);
        CREATE INDEX other.idx_messages_chat_id ON messages(chat_id);
        CREATE INDEX other.idx_messages_topic ON messages(topic);",
    )
    .execute(&pool)
    .await
    .unwrap();
    db.migrate().await.unwrap();
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM other.sqlite_schema WHERE type='index'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(count, 2);
}

#[tokio::test]
async fn rejects_extra_global_unique_constraint_before_rebuild() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let ddl = include_str!("021.sql");
    let (prefix, users) = ddl.split_once("CREATE TABLE \"users\" (").unwrap();
    let ddl = format!(
        "{prefix}CREATE TABLE \"users\" ({}",
        users.replacen("username VARCHAR(255),", "username VARCHAR(255) UNIQUE,", 1)
    );
    sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
        .execute(pool)
        .await
        .unwrap();
    assert!(matches!(db.migrate().await, Err(Error::Legacy)));
    assert_eq!(
        db.capabilities().await.unwrap().revision.as_deref(),
        Some("021")
    );
}

#[tokio::test]
async fn migration_preserves_disabled_foreign_keys_in_memory() {
    let (db, pool) = fixture("sqlite::memory:").await;
    sqlx::query("PRAGMA foreign_keys=OFF")
        .execute(&pool)
        .await
        .unwrap();
    assert!(!enforced(&pool).await);
    db.migrate().await.unwrap();
    assert!(!enforced(&pool).await);
}
