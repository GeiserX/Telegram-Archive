use ta_db::{Database, Error, HEAD, connect, migrate};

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
        ("045", Error::UnknownRevision),
        ("44", Error::UnknownRevision),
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
    assert_eq!(db.migrate().await, Err(Error::UnknownRevision));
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
    assert!(matches!(connect(&url).await, Err(Error::UnknownRevision)));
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
async fn push_channels_gain_their_share_link_on_a_head_archive() {
    let db = connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let schema = db.capabilities().await.unwrap();
    assert!(schema.has_column("push_subscriptions", "source_token_id"));
    assert!(schema.has_index("idx_push_sub_source_token"));
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    // A 9.14.2 archive at the same revision has no such column.
    let long = "l".repeat(300);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP INDEX idx_push_sub_source_token;
        ALTER TABLE push_subscriptions DROP COLUMN source_token_id;
        INSERT INTO viewer_tokens
            (id,label,token_hash,token_salt,created_by,allowed_chat_ids,is_revoked) VALUES
            (1,'solo','h1','s','fixture','[]',0), (2,'pair','h2','s','fixture','[]',0),
            (3,'pair','h3','s','fixture','[]',0), (4,'old','h4','s','fixture','[]',1),
            (5,NULL,'h5','s','fixture','[]',0), (6,'{long}','h6','s','fixture','[]',0),
            (7,'mixed','h7','s','fixture','[]',0), (8,'mixed','h8','s','fixture','[]',1);
        -- A revoked link's surviving channel must not take its live sibling's ID.
        INSERT INTO push_subscriptions (endpoint,p256dh,auth,username) VALUES
            ('https://push.invalid/1','k','a','token:solo'),
            ('https://push.invalid/2','k','a','token:pair'),
            ('https://push.invalid/3','k','a','token:old'),
            ('https://push.invalid/4','k','a','token:token:5'),
            ('https://push.invalid/5','k','a','{}'),
            ('https://push.invalid/6','k','a','token:mixed'),
            ('https://push.invalid/7','k','a','operator'),
            ('https://push.invalid/8','k','a','token:missing');",
        format!("token:{long}")
            .chars()
            .take(255)
            .collect::<String>()
    )))
    .execute(pool)
    .await
    .unwrap();
    db.migrate().await.unwrap();
    let schema = db.capabilities().await.unwrap();
    assert_eq!(schema.revision.as_deref(), Some(HEAD));
    assert!(schema.has_index("idx_push_sub_source_token"));
    let sources = || async {
        sqlx::query_scalar::<_, Option<i64>>(
            "SELECT source_token_id FROM push_subscriptions ORDER BY endpoint",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    };
    assert_eq!(
        sources().await,
        [Some(1), None, None, Some(5), Some(6), None, None, None]
    );
    // The backfill runs once, when the column is added.
    sqlx::query("UPDATE push_subscriptions SET source_token_id=NULL")
        .execute(pool)
        .await
        .unwrap();
    db.migrate().await.unwrap();
    assert!(sources().await.iter().all(Option::is_none));
}

#[tokio::test]
async fn a_broken_head_archive_is_refused_before_it_is_extended() {
    let db = connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    // The backfill reads viewer_tokens, so running it first would fail with a
    // database error instead of reporting the archive as incompatible.
    sqlx::raw_sql(
        "DROP INDEX idx_push_sub_source_token;
        ALTER TABLE push_subscriptions DROP COLUMN source_token_id;
        DROP TABLE viewer_tokens;",
    )
    .execute(pool)
    .await
    .unwrap();
    assert_eq!(db.migrate().await, Err(Error::Incompatible));
    let after = db.capabilities().await.unwrap();
    assert!(!after.has_column("push_subscriptions", "source_token_id"));
    assert_eq!(after.revision.as_deref(), Some(HEAD));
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
