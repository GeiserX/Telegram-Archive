//! Invoked by parity.py after Python 9.x wrote to a SQLite archive that v10
//! had upgraded. Never read DATABASE_URL or a developer's archive.
use ta_db::{Database, HEAD};

#[tokio::test]
#[ignore = "requires fixtures from tests/parity.py"]
async fn reopens_an_archive_python_wrote_after_a_rollback() {
    let dir = std::env::var("TA_DB_FIXTURES").unwrap();
    let db = Database::connect(&format!("sqlite+aiosqlite:///{dir}/fresh.db"))
        .await
        .unwrap();
    db.migrate().await.unwrap();
    let schema = db.capabilities().await.unwrap();
    assert_eq!(schema.revision.as_deref(), Some(HEAD));
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    // Every index, the four v10 indexes included, holds exactly the rows of
    // its table, the ones Python wrote among them.
    let check: Vec<String> = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(check, ["ok"]);
    for (index, rows) in [
        (
            "ix_message_versions_event_at",
            "SELECT count(*) FROM message_versions WHERE chat_id=-100",
        ),
        (
            "ix_reaction_history_event_at",
            "SELECT count(*) FROM reaction_history WHERE chat_id=-100 AND count<previous_count",
        ),
        (
            "ix_messages_deleted_event_at",
            "SELECT count(*) FROM messages WHERE chat_id=-100 AND is_deleted=1",
        ),
        (
            "ix_media_transcripts_event_at",
            "SELECT count(*) FROM media_transcripts WHERE media_id='rollback' AND completed_at IS NOT NULL",
        ),
    ] {
        assert!(schema.has_index(index), "{index}");
        let found: i64 = sqlx::query_scalar(rows).fetch_one(pool).await.unwrap();
        assert_eq!(found, 1, "{index}");
    }
    // The folder Python wrote without a ref gets one.
    let refs: Vec<Option<String>> = sqlx::query_scalar("SELECT ref FROM chat_folders")
        .fetch_all(pool)
        .await
        .unwrap();
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].as_deref().map(str::len), Some(22));
}
