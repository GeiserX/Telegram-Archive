//! Legacy path repair and the pre-005 media link backfill. Synthetic rows only.
use ta_db::{Database, HEAD};

// The 021 fixture reduced to a 012 layout: no 014 to 020 additions.
const TO_012: &str = "DROP TABLE message_versions;
    ALTER TABLE messages DROP COLUMN is_deleted;
    ALTER TABLE messages DROP COLUMN deleted_at;
    ALTER TABLE messages DROP COLUMN sender_name;
    ALTER TABLE media DROP COLUMN download_attempts;
    ALTER TABLE reactions DROP COLUMN removed_at;
    CREATE INDEX idx_media_chat_type ON media (chat_id, type);";

const SEED: &str = "INSERT INTO chats (id,type,last_synced_message_id) VALUES
        (-1000000000042,'supergroup',4),(-42,'group',2);
    INSERT INTO messages(id,chat_id,date,is_outgoing,is_pinned) VALUES
        (1,-1000000000042,CURRENT_TIMESTAMP,0,0),(2,-1000000000042,CURRENT_TIMESTAMP,0,0),
        (3,-1000000000042,CURRENT_TIMESTAMP,0,0),(1,-42,CURRENT_TIMESTAMP,0,0),
        (2,-42,CURRENT_TIMESTAMP,0,0);
    INSERT INTO media(id,message_id,chat_id,downloaded,file_path) VALUES
        ('stale',1,-1000000000042,1,'files/42/a'),
        ('done',2,-1000000000042,1,'files/-1000000000042/b'),
        ('nested',3,-1000000000042,1,'files/-1000000000042/42/c'),
        ('basic',1,-42,1,'files/42/d'),
        ('basic_done',2,-42,1,'files/-42/e');";

async fn archive_012(stamp: Option<&str>) -> (Database, sqlx::SqlitePool) {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let Database::Sqlite(pool) = db.clone() else {
        unreachable!()
    };
    sqlx::raw_sql(include_str!("021.sql"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(TO_012).execute(&pool).await.unwrap();
    let stamp = match stamp {
        Some(rev) => format!("UPDATE alembic_version SET version_num='{rev}'"),
        None => "DROP TABLE alembic_version".to_owned(),
    };
    sqlx::raw_sql(sqlx::AssertSqlSafe(stamp))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::raw_sql(SEED).execute(&pool).await.unwrap();
    (db, pool)
}

async fn paths(pool: &sqlx::SqlitePool) -> Vec<(String, String)> {
    sqlx::query_as("SELECT id,file_path FROM media ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn unstamped_estimate_from_one_converted_row_still_repairs_stale_rows() {
    let (db, pool) = archive_012(None).await;
    // The converted rows alone make the archive look like 013.
    assert_eq!(
        db.capabilities().await.unwrap().legacy_revision,
        Some("013")
    );
    db.migrate().await.unwrap();
    assert_eq!(
        db.capabilities().await.unwrap().revision.as_deref(),
        Some(HEAD)
    );
    let want = [
        ("basic", "files/-42/d"),
        ("basic_done", "files/-42/e"),
        ("done", "files/-1000000000042/b"),
        // Already migrated: a later component equal to the old id stays.
        ("nested", "files/-1000000000042/42/c"),
        ("stale", "files/-1000000000042/a"),
    ]
    .map(|(id, path)| (id.to_owned(), path.to_owned()));
    assert_eq!(paths(&pool).await, want);
    // A second run is a no-op.
    db.migrate().await.unwrap();
    assert_eq!(paths(&pool).await, want);
}

#[tokio::test]
async fn unstamped_archive_without_converted_rows_repairs_every_stale_row() {
    let (db, pool) = archive_012(None).await;
    sqlx::raw_sql("DELETE FROM media WHERE id IN ('done','nested','basic_done')")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        db.capabilities().await.unwrap().legacy_revision,
        Some("012")
    );
    db.migrate().await.unwrap();
    assert_eq!(
        paths(&pool).await,
        [
            ("basic", "files/-42/d"),
            ("stale", "files/-1000000000042/a")
        ]
        .map(|(id, path)| (id.to_owned(), path.to_owned()))
    );
}

#[tokio::test]
async fn stamped_013_keeps_the_revision_gate() {
    let (db, pool) = archive_012(Some("013")).await;
    let before = paths(&pool).await;
    db.migrate().await.unwrap();
    assert_eq!(
        db.capabilities().await.unwrap().revision.as_deref(),
        Some(HEAD)
    );
    assert_eq!(paths(&pool).await, before);
}

const PRE_005: &str = "CREATE TABLE chats(id BIGINT PRIMARY KEY, type TEXT, title TEXT, username TEXT,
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
    CREATE TABLE metadata(key TEXT PRIMARY KEY,value TEXT);";

#[tokio::test]
async fn pre_005_link_backfill_uses_an_index_and_drops_it() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(PRE_005).execute(pool).await.unwrap();
    // Run 005 up to the backfill, then read its plan.
    let sql = include_str!("../sql/normalize.sql");
    let statements: Vec<String> = sql
        .split(';')
        .map(|s| {
            s.lines()
                .filter(|l| !l.trim_start().starts_with("--"))
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_owned()
        })
        .filter(|s| !s.is_empty())
        .collect();
    let update = statements
        .iter()
        .position(|s| s.starts_with("UPDATE media"))
        .unwrap();
    for setup in &statements[..update] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(setup.clone()))
            .execute(pool)
            .await
            .unwrap();
    }
    let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "EXPLAIN QUERY PLAN {}",
        statements[update]
    )))
    .fetch_all(pool)
    .await
    .unwrap();
    let details: Vec<&str> = plan.iter().map(|row| row.3.as_str()).collect();
    assert!(
        details.iter().any(|d| d.starts_with("SEARCH messages")),
        "{details:?}"
    );
    assert!(
        !details.iter().any(|d| d.starts_with("SCAN messages")),
        "{details:?}"
    );
}

#[tokio::test]
async fn pre_005_link_backfill_keeps_linked_and_unmatched_rows() {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(PRE_005).execute(pool).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO chats(id,type) VALUES(-42,'group');
         INSERT INTO messages(id,chat_id,date,media_id,media_type,media_path) VALUES
            (7,-42,CURRENT_TIMESTAMP,'linked','photo','files/42/x'),
            (8,-42,CURRENT_TIMESTAMP,'loose','photo','files/42/y'),
            (9,-42,CURRENT_TIMESTAMP,NULL,NULL,NULL);
         INSERT INTO media(id,message_id,chat_id,file_path,downloaded) VALUES
            ('linked',9,-42,'files/42/kept',1),
            ('loose',NULL,NULL,'files/42/loose',1),
            ('orphan',NULL,NULL,'files/orphan',0);",
    )
    .execute(pool)
    .await
    .unwrap();
    db.migrate().await.unwrap();
    let media: Vec<(String, Option<i64>, Option<i64>, String)> =
        sqlx::query_as("SELECT id,message_id,chat_id,file_path FROM media ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap();
    assert_eq!(
        media,
        [
            ("linked", Some(9), Some(-42), "files/-42/kept"),
            ("loose", Some(8), Some(-42), "files/-42/loose"),
            ("orphan", None, None, "files/orphan"),
        ]
        .map(|(id, m, c, p)| (id.to_owned(), m, c, p.to_owned()))
    );
    let leftover: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='_ta_normalize_media_id')",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert!(!leftover);
}

#[tokio::test]
async fn path_repair_keeps_numeric_root_and_nested_components() {
    for stamp in [None, Some("012")] {
        let (db, pool) = archive_012(stamp).await;
        sqlx::raw_sql(
            "UPDATE media SET file_path='/mnt/42/media/42/a' WHERE id='basic';
            UPDATE media SET file_path='/mnt/-42/media/42/b' WHERE id='basic_done';
            UPDATE media SET file_path='/mnt/42/media/-1000000000042/42/c' WHERE id='nested';",
        )
        .execute(&pool)
        .await
        .unwrap();
        db.migrate().await.unwrap();
        let rows = paths(&pool).await;
        assert_eq!(rows[0].1, "/mnt/42/media/-42/a");
        assert_eq!(rows[1].1, "/mnt/-42/media/-42/b");
        assert_eq!(rows[3].1, "/mnt/42/media/-1000000000042/42/c");
    }
}
