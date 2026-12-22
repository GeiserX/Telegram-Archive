use ta_db::{Database, Error, HEAD, OPTIONAL_INDEXES, connect, migrate, migrate_report};

#[tokio::test]
async fn fresh_sqlite_and_fts_triggers() {
    let db = connect("sqlite::memory:").await.unwrap();
    assert!(!db.capabilities().await.unwrap().has_table("chats"));
    migrate(&db).await.unwrap();
    db.migrate().await.unwrap();
    let schema = db.capabilities().await.unwrap();
    assert_eq!(schema.revision.as_deref(), Some(HEAD));
    assert!(schema.messages_fts && schema.transcripts_fts);
    assert!(schema.has_column("sync_status", "full_sync_completed_at"));
    assert_eq!(
        schema.primary_key("messages"),
        ["account_id", "chat_id", "id"]
    );
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let account: (i64, String) = sqlx::query_as("SELECT id,label FROM accounts")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(account, (1, "default".into()));
    sqlx::raw_sql(
        "INSERT INTO accounts (label) VALUES ('second');
        INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
            VALUES (1,-4000000001,'one','group',0), (2,-4000000001,'two','group',0);
        INSERT INTO messages (account_id,chat_id,id,date,text,is_outgoing,is_pinned)
            VALUES (1,-4000000001,7,CURRENT_TIMESTAMP,'café',0,0),
                   (2,-4000000001,7,CURRENT_TIMESTAMP,'cafe',0,0);
        INSERT INTO media_transcripts (account_id,media_id,status,requested_at,created_at,text)
            VALUES (1,'x','queued',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'café');",
    )
    .execute(pool)
    .await
    .unwrap();
    let hits = |word: &'static str| async move {
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT
            (SELECT count(*) FROM messages_fts WHERE messages_fts MATCH $1),
            (SELECT count(*) FROM media_transcripts_fts WHERE media_transcripts_fts MATCH $1)",
        )
        .bind(word)
        .fetch_one(pool)
        .await
        .unwrap()
    };
    assert_eq!(hits("caf*").await, (2, 1));
    assert!(
        sqlx::query(
            "INSERT INTO media_transcripts (account_id,media_id,status,requested_at,created_at)
        VALUES (1,'x','running',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP)"
        )
        .execute(pool)
        .await
        .is_err()
    );
    sqlx::raw_sql(
        "UPDATE messages SET text='other' WHERE account_id=1;
        UPDATE media_transcripts SET text='other'",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(hits("cafe").await, (1, 0));
    assert_eq!(hits("other").await, (1, 1));
    sqlx::raw_sql("DELETE FROM messages WHERE account_id=1; DELETE FROM media_transcripts;")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(hits("other").await, (0, 0));
    assert_eq!(hits("cafe").await, (1, 0));
}

#[tokio::test]
async fn opens_read_only_python_urls_without_ddl() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!(
        "sqlite+aiosqlite:///{}/nested/test.db",
        dir.path().display()
    );
    assert!(connect(&format!("{url}?mode=rw")).await.is_err());
    let db = connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    db.close().await;
    let ro = Database::connect(&format!("{url}?mode=ro")).await.unwrap();
    assert!(
        ro.capabilities()
            .await
            .unwrap()
            .has_table("message_snapshots")
    );
    let Database::Sqlite(pool) = &ro else {
        unreachable!()
    };
    assert!(
        sqlx::query("DELETE FROM accounts")
            .execute(pool)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn legacy_ladder_requires_both_reaction_artifacts_and_stops_at_018() {
    let db = connect("sqlite::memory:").await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "CREATE TABLE chats (id BIGINT);
        CREATE TABLE media (chat_id BIGINT,file_path TEXT,download_attempts INTEGER);
        INSERT INTO media VALUES (-42,'files/-42/name',0);
        CREATE TABLE messages (id BIGINT,sender_name TEXT);
        CREATE INDEX idx_messages_chat_id_id ON messages(id);
        CREATE TABLE reactions (removed_at DATETIME);
        CREATE TABLE message_versions (id INTEGER);",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(
        db.capabilities().await.unwrap().legacy_revision,
        Some("013")
    );
    sqlx::raw_sql(
        "ALTER TABLE messages ADD COLUMN is_deleted INTEGER;
        ALTER TABLE messages ADD COLUMN deleted_at DATETIME;",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(
        db.capabilities().await.unwrap().legacy_revision,
        Some("017")
    );
    sqlx::query("CREATE INDEX idx_reactions_chat_message ON reactions(removed_at)")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        db.capabilities().await.unwrap().legacy_revision,
        Some("018")
    );
    assert_eq!(db.migrate().await, Err(Error::Legacy));
    assert!(
        !db.capabilities()
            .await
            .unwrap()
            .has_table("alembic_version")
    );
}

#[tokio::test]
async fn never_restamps_an_unknown_or_incomplete_archive() {
    let db = connect("sqlite::memory:").await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::query("CREATE TABLE alembic_version(version_num VARCHAR(32) PRIMARY KEY)")
        .execute(pool)
        .await
        .unwrap();
    for (stamp, expected) in [
        ("018", Error::Legacy),
        ("043", Error::Incompatible),
        ("045", Error::UnknownRevision(vec!["045".into()])),
        ("44", Error::UnknownRevision(vec!["44".into()])),
    ] {
        sqlx::query("INSERT INTO alembic_version VALUES (?)")
            .bind(stamp)
            .execute(pool)
            .await
            .unwrap();
        assert_eq!(db.migrate().await, Err(expected));
        assert_eq!(
            sqlx::query_scalar::<_, String>("SELECT version_num FROM alembic_version")
                .fetch_one(pool)
                .await
                .unwrap(),
            stamp
        );
        sqlx::query("DELETE FROM alembic_version")
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query("INSERT INTO alembic_version VALUES ('043'), ('044')")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(
        db.migrate().await,
        Err(Error::UnknownRevision(vec!["043".into(), "044".into()]))
    );
}

#[tokio::test]
async fn late_failure_rolls_back_ddl_and_version() {
    let db = connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "ALTER TABLE sync_status DROP COLUMN full_sync_cursor;
        UPDATE alembic_version SET version_num='043';
        CREATE TRIGGER deny_stamp BEFORE UPDATE ON alembic_version
        BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END;",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(db.migrate().await, Err(Error::Sql));
    let after = db.capabilities().await.unwrap();
    assert!(!after.has_column("sync_status", "full_sync_cursor"));
    assert_eq!(after.revision.as_deref(), Some("043"));
    sqlx::query("DROP TRIGGER deny_stamp")
        .execute(pool)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    assert!(
        db.capabilities()
            .await
            .unwrap()
            .has_column("sync_status", "full_sync_cursor")
    );
}

#[tokio::test]
async fn future_stamp_is_rejected_on_open_without_rewriting_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("future.db");
    let url = format!("sqlite:///{}", file.display());
    let db = connect(&url).await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "CREATE TABLE alembic_version(version_num VARCHAR(32) PRIMARY KEY);
                   INSERT INTO alembic_version VALUES ('045')",
    )
    .execute(pool)
    .await
    .unwrap();
    db.close().await;
    let original = std::fs::read(&file).unwrap();
    assert!(matches!(
        connect(&url).await,
        Err(Error::UnknownRevision(_))
    ));
    assert_eq!(std::fs::read(&file).unwrap(), original);
}

#[tokio::test]
async fn missing_history_is_not_silently_replaced() {
    let db = connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql("DROP TABLE reaction_history; UPDATE alembic_version SET version_num='043'")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(db.migrate().await, Err(Error::Incompatible));
    let after = db.capabilities().await.unwrap();
    assert!(!after.has_table("reaction_history"));
    assert_eq!(after.revision.as_deref(), Some("043"));
}

#[tokio::test]
async fn concurrent_installers_share_one_stamp_and_seed() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:///{}/race.db", dir.path().display());
    let first = connect(&url).await.unwrap();
    let second = connect(&url).await.unwrap();
    let (left, right) = tokio::join!(first.migrate(), second.migrate());
    left.unwrap();
    right.unwrap();
    let Database::Sqlite(pool) = &first else {
        unreachable!()
    };
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM accounts), (SELECT count(*) FROM alembic_version)",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(counts, (1, 1));
}

#[tokio::test]
async fn unrelated_database_is_not_provisioned() {
    let db = connect("sqlite::memory:").await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::query("CREATE TABLE unrelated (payload TEXT)")
        .execute(pool)
        .await
        .unwrap();
    assert_eq!(db.migrate().await, Err(Error::Legacy));
    let schema = db.capabilities().await.unwrap();
    assert!(schema.has_table("unrelated"));
    assert!(!schema.has_table("accounts"));
    assert!(!schema.has_table("alembic_version"));
}

#[tokio::test]
async fn unstamped_phantoms_remove_only_their_own_history() {
    let db = connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        r#"INSERT INTO accounts (label) VALUES ('second');
           INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
               VALUES (1,-7,'one','group',0),(2,-7,'two','group',0);
           INSERT INTO messages (account_id,chat_id,id,date,raw_data,is_outgoing,is_pinned)
               VALUES (1,-7,9,CURRENT_TIMESTAMP,'{"action_type":"user_left"}',0,0),
                      (2,-7,9,CURRENT_TIMESTAMP,'{}',0,0);
           INSERT INTO message_snapshots(account_id,chat_id,message_id,kind,payload,observed_at)
               SELECT account_id,chat_id,id,'webpage','{}',CURRENT_TIMESTAMP FROM messages;
           INSERT INTO media_versions(account_id,chat_id,message_id,media_id,downloaded,date,captured_at)
               SELECT account_id,chat_id,id,'same',0,date,CURRENT_TIMESTAMP FROM messages;
           DROP TABLE alembic_version;"#,
    ).execute(pool).await.unwrap();
    db.migrate().await.unwrap();
    for sql in [
        "SELECT account_id FROM messages",
        "SELECT account_id FROM message_snapshots",
        "SELECT account_id FROM media_versions",
    ] {
        let survivors: Vec<i32> = sqlx::query_scalar(sql).fetch_all(pool).await.unwrap();
        assert_eq!(survivors, [2], "{sql}");
    }
    assert!(
        sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(pool)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn sqlite_change_pages_read_in_index_order() {
    let db = connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    // A 9.14.2 archive at the same revision gains the indexes on open.
    for name in [
        "ix_message_versions_event_at",
        "ix_reaction_history_event_at",
        "ix_messages_deleted_event_at",
        "ix_media_transcripts_event_at",
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP INDEX {name}")))
            .execute(pool)
            .await
            .unwrap();
    }
    db.migrate().await.unwrap();
    let plan = |sql: String| async move {
        let rows: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
                .fetch_all(pool)
                .await
                .unwrap();
        rows.into_iter().map(|r| r.3).collect::<Vec<_>>().join("\n")
    };
    for (table, column, keys, filter, index) in [
        (
            "message_versions",
            "captured_at",
            "id",
            "",
            "ix_message_versions_event_at",
        ),
        (
            "reaction_history",
            "observed_at",
            "id",
            "count<previous_count AND",
            "ix_reaction_history_event_at",
        ),
        (
            "messages",
            "deleted_at",
            "account_id DESC, chat_id DESC, id",
            "is_deleted=1 AND deleted_at IS NOT NULL AND",
            "ix_messages_deleted_event_at",
        ),
        (
            "media_transcripts",
            "completed_at",
            "id",
            "status='done' AND completed_at IS NOT NULL AND",
            "ix_media_transcripts_event_at",
        ),
    ] {
        let at = format!(
            "substr(replace({column},'T',' '),1,19) || '.' || substr(substr({column},21) || '000000',1,6)"
        );
        let found = plan(format!(
            "SELECT * FROM {table} WHERE {filter} {at} < '2026-01-01 00:00:00.000000'
             ORDER BY {at} DESC, {keys} DESC LIMIT 1"
        ))
        .await;
        assert!(found.contains(index), "{table}: {found}");
        assert!(!found.contains("TEMP B-TREE"), "{table}: {found}");
    }
}

/// A file archive at the head revision without v10's optional indexes, as
/// 9.x leaves it.
async fn head_archive_without_indexes(path: &std::path::Path) -> String {
    let url = format!("sqlite:///{}", path.display());
    let db = connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    for name in OPTIONAL_INDEXES {
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP INDEX {name}")))
            .execute(pool)
            .await
            .unwrap();
    }
    db.close().await;
    url
}

async fn indexes(url: &str) -> Vec<String> {
    let db = Database::connect(&format!("{url}?mode=ro")).await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let names = sqlx::query_scalar(
        "SELECT name FROM sqlite_schema WHERE type='index' AND name LIKE 'ix_%_event_at' ORDER BY name",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    db.close().await;
    names
}

/// Put the archive in SQLite's rollback journal. A WAL archive, which is what
/// 9.14.2 and v10 write, needs its -shm file: SQLite cannot read one in a
/// folder it cannot write, and opening one while the file is read-only leaves
/// read-only -wal and -shm files behind. The tests that need a rollback
/// archive call this.
async fn use_rollback_journal(path: &std::path::Path) {
    use sqlx::{ConnectOptions, Connection};
    let mut conn = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(path)
        .connect()
        .await
        .unwrap();
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode=DELETE")
        .fetch_one(&mut conn)
        .await
        .unwrap();
    assert_eq!(mode, "delete");
    conn.close().await.unwrap();
}

fn set_read_only(path: &std::path::Path, read_only: bool) {
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(read_only);
    std::fs::set_permissions(path, permissions).unwrap();
}

/// Migrate once through `url` and return the warnings it reports.
async fn warnings(url: &str) -> ta_db::Result<Vec<String>> {
    let db = connect(url).await.unwrap();
    let report = migrate_report(&db).await;
    db.close().await;
    report.map(|report| report.warning().into_iter().collect())
}

const SKIPPED: &str = "read-only archive: skipping 4 optional indexes; queries on the change feed will be slower (ix_message_versions_event_at, ix_reaction_history_event_at, ix_messages_deleted_event_at, ix_media_transcripts_event_at)";

#[tokio::test]
async fn read_only_archive_at_head_skips_only_the_optional_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let url = head_archive_without_indexes(&path).await;
    let before = std::fs::read(&path).unwrap();
    // Opened read-only by its URL, and as a file the process cannot write.
    let mut seen = warnings(&format!("{url}?mode=ro")).await.unwrap();
    set_read_only(&path, true);
    seen.extend(warnings(&url).await.unwrap());
    set_read_only(&path, false);
    assert_eq!(seen, [SKIPPED, SKIPPED]);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(indexes(&url).await.is_empty());
    // The same archive, writable, gains all four and warns about nothing.
    assert_eq!(warnings(&url).await.unwrap(), Vec::<String>::new());
    let mut expected = OPTIONAL_INDEXES.map(String::from).to_vec();
    expected.sort();
    assert_eq!(indexes(&url).await, expected);
}

/// A rollback-journal archive only: SQLite reads it without writing to the
/// folder. A WAL archive in a read-only folder fails at open, with the
/// read-only advice (ta-db's connect tests).
#[cfg(unix)]
#[tokio::test]
async fn read_only_folder_at_head_skips_the_optional_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("archive");
    std::fs::create_dir(&folder).unwrap();
    let path = folder.join("archive.db");
    let url = head_archive_without_indexes(&path).await;
    use_rollback_journal(&path).await;
    let before = std::fs::read(&path).unwrap();
    // The file is writable, but its folder cannot hold a journal.
    set_read_only(&folder, true);
    let seen = warnings(&url).await;
    set_read_only(&folder, false);
    assert_eq!(seen.unwrap(), [SKIPPED]);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// A file archive at the head as 9.x writes it: no optional indexes and no
/// folder ref, with two accounts that both have folder 2 (#719). It uses the
/// rollback journal, so making the file writable again is enough for the
/// upgrade (see `read_only_archive_behind_head_still_fails`).
async fn head_archive_without_folder_refs(path: &std::path::Path) -> String {
    let url = head_archive_without_indexes(path).await;
    let db = connect(&url).await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "ALTER TABLE chat_folders DROP COLUMN ref;
         INSERT INTO accounts (id,label) VALUES (2,'second') ON CONFLICT(id) DO NOTHING;
         INSERT INTO chat_folders (account_id,id,title) VALUES (1,2,'Work'),(2,2,'Family');",
    )
    .execute(pool)
    .await
    .unwrap();
    db.close().await;
    use_rollback_journal(path).await;
    url
}

async fn folder_refs(url: &str) -> Vec<Option<String>> {
    let db = Database::connect(&format!("{url}?mode=ro")).await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let refs = sqlx::query_scalar("SELECT ref FROM chat_folders ORDER BY account_id,id")
        .fetch_all(pool)
        .await
        .unwrap();
    db.close().await;
    refs
}

#[tokio::test]
async fn head_archive_from_9x_gains_folder_refs_and_opens_read_only_without_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let url = head_archive_without_folder_refs(&path).await;
    let before = std::fs::read(&path).unwrap();
    // Read-only by its URL and as a file: v10 opens it, as 9.x does, and
    // writes nothing.
    let mut seen = warnings(&format!("{url}?mode=ro")).await.unwrap();
    set_read_only(&path, true);
    seen.extend(warnings(&url).await.unwrap());
    set_read_only(&path, false);
    assert_eq!(seen, [SKIPPED, SKIPPED]);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    // Writable: every folder gets its own well-formed ref, and they stay.
    assert_eq!(warnings(&url).await.unwrap(), Vec::<String>::new());
    let refs = folder_refs(&url).await;
    assert_eq!(refs.len(), 2);
    assert_ne!(refs[0], refs[1]);
    for reference in &refs {
        let reference = reference.as_deref().unwrap();
        assert_eq!(reference.len(), 22);
        assert!(
            reference
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        );
    }
    assert_eq!(warnings(&url).await.unwrap(), Vec::<String>::new());
    assert_eq!(folder_refs(&url).await, refs);
}

#[tokio::test]
async fn migrate_repairs_null_malformed_and_repeated_folder_refs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let url = head_archive_without_folder_refs(&path).await;
    assert_eq!(warnings(&url).await.unwrap(), Vec::<String>::new());
    let db = connect(&url).await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    // Account 1 gets folders 3 and 4 as well; plant a repeated pair, a
    // malformed ref, a good ref and a NULL.
    let good = "g".repeat(22);
    let pair = "p".repeat(22);
    sqlx::raw_sql(
        "INSERT INTO chat_folders (account_id,id,title) VALUES (1,3,'c'),(1,4,'d'),(1,5,'e')",
    )
    .execute(pool)
    .await
    .unwrap();
    for (account, id, value) in [
        (1, 2, Some(pair.as_str())),
        (2, 2, Some(pair.as_str())),
        (1, 3, Some("bad!")),
        (1, 4, Some(good.as_str())),
        (1, 5, None),
    ] {
        sqlx::query("UPDATE chat_folders SET ref=$1 WHERE account_id=$2 AND id=$3")
            .bind(value)
            .bind(account)
            .bind(id)
            .execute(pool)
            .await
            .unwrap();
    }
    db.close().await;
    assert_eq!(warnings(&url).await.unwrap(), Vec::<String>::new());
    let refs = folder_refs(&url).await;
    // Order: (1,2) (1,3) (1,4) (1,5) (2,2).
    assert_eq!(
        refs[0].as_deref(),
        Some(pair.as_str()),
        "the first of a pair keeps it"
    );
    assert_eq!(refs[2].as_deref(), Some(good.as_str()), "a good ref stays");
    let distinct: std::collections::HashSet<_> = refs.iter().collect();
    assert_eq!(distinct.len(), refs.len(), "{refs:?}");
    for reference in &refs {
        let reference = reference.as_deref().unwrap();
        assert_eq!(reference.len(), 22, "{refs:?}");
        assert!(
            reference
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        );
    }
}

#[tokio::test]
async fn a_failure_other_than_read_only_still_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let url = head_archive_without_indexes(&path).await;
    let db = connect(&url).await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    // Another object holds the first index's name, so creating it fails.
    sqlx::query("CREATE TABLE ix_message_versions_event_at (x)")
        .execute(pool)
        .await
        .unwrap();
    db.close().await;
    assert!(warnings(&url).await.is_err());
}

/// A rollback-journal archive, so that making the file writable again is
/// enough for the upgrade. A WAL archive opened while its file is read-only
/// keeps read-only -wal and -shm files after the chmod, in 9.14.2 too.
#[tokio::test]
async fn read_only_archive_behind_head_still_fails() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.db");
    let url = head_archive_without_indexes(&path).await;
    use_rollback_journal(&path).await;
    // One required migration is missing: the archive is stamped one revision
    // behind the head.
    let db = connect(&url).await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let behind = format!("{:03}", HEAD.parse::<u32>().unwrap() - 1);
    sqlx::query("UPDATE alembic_version SET version_num=$1")
        .bind(&behind)
        .execute(pool)
        .await
        .unwrap();
    db.close().await;
    let before = std::fs::read(&path).unwrap();
    assert!(warnings(&format!("{url}?mode=ro")).await.is_err());
    set_read_only(&path, true);
    let locked = warnings(&url).await;
    set_read_only(&path, false);
    assert!(locked.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    // Writable, the same archive upgrades: only the open mode failed it.
    assert_eq!(warnings(&url).await.unwrap(), Vec::<String>::new());
    let db = connect(&url).await.unwrap();
    assert_eq!(
        db.capabilities().await.unwrap().revision.as_deref(),
        Some(HEAD)
    );
    db.close().await;
}

#[test]
fn parity_lists_the_same_optional_indexes() {
    // The Python parity harness allows exactly these extra indexes.
    let parity = include_str!("parity.py");
    let block = parity.split("V10_INDEXES = {").nth(1).unwrap();
    let mut listed: Vec<&str> = block[..block.find('}').unwrap()]
        .split(',')
        .map(|name| name.trim().trim_matches('"'))
        .filter(|name| !name.is_empty())
        .collect();
    listed.sort_unstable();
    let mut optional = OPTIONAL_INDEXES.to_vec();
    optional.sort_unstable();
    assert_eq!(listed, optional);
}

#[tokio::test]
async fn unknown_stamps_are_explained_at_migration_and_viewer_start() {
    let db = connect("sqlite::memory:").await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql("CREATE TABLE alembic_version(version_num TEXT); INSERT INTO alembic_version VALUES ('999')")
        .execute(pool).await.unwrap();
    for multiple in [false, true] {
        if multiple {
            sqlx::query("INSERT INTO alembic_version VALUES ('998')")
                .execute(pool)
                .await
                .unwrap();
        }
        let reason = db.migrate().await.unwrap_err().to_string();
        let viewer =
            ta_db::viewer_startup("Cannot open archive database", async || db.migrate().await)
                .await
                .unwrap_err();
        for message in [&reason, &viewer] {
            assert!(
                message.contains("999") && message.contains("044") && message.contains("restore"),
                "{message}"
            );
            assert!(!multiple || message.contains("998"), "{message}");
        }
        assert_eq!(reason, viewer);
    }
}
