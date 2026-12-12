//! Invoked by parity.py with disposable SQLite files and a socket-only
//! PostgreSQL cluster. Never read DATABASE_URL or a developer's archive.
use ta_db::{Database, Error, HEAD};

#[tokio::test]
#[ignore = "requires fixtures from tests/parity.py"]
async fn python_archives() {
    let dir = std::env::var("TA_DB_FIXTURES").unwrap();
    assert!(std::path::Path::new(&dir).join("fixture-marker").is_file());
    for name in ["fresh", "orm", "alembic", "early", "avatar", "partial"] {
        for url in [
            format!("sqlite+aiosqlite:///{dir}/{name}.db"),
            format!("postgresql+asyncpg:///{name}?host={dir}&user=fixture"),
        ] {
            let db = Database::connect(&url).await.unwrap();
            let before = db.capabilities().await.unwrap();
            if name == "orm" {
                assert_eq!(before.legacy_revision, Some("018"));
                assert_eq!(db.migrate().await, Err(Error::Legacy));
                assert!(db.capabilities().await.unwrap().revision.is_none());
                db.close().await;
                continue;
            }
            if name == "avatar" {
                assert!(before.messages_fts && !before.transcripts_fts);
            }
            if name == "early" {
                assert!(!before.messages_fts && !before.transcripts_fts);
            }
            db.migrate().await.unwrap();
            db.migrate().await.unwrap();
            let after = db.capabilities().await.unwrap();
            assert_eq!(after.revision.as_deref(), Some(HEAD));
            assert!(after.messages_fts && after.transcripts_fts);
            if name == "fresh"
                && let Database::Postgres(pool) = &db
            {
                postgres_search(pool).await;
            }
            db.close().await;
        }
    }
}

async fn postgres_search(pool: &sqlx::PgPool) {
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO chats (id,ref,type,last_synced_message_id) VALUES (-7000000000,'scope','group',0);
         INSERT INTO messages (chat_id,id,date,text,is_outgoing,is_pinned)
             VALUES (-7000000000,1,CURRENT_TIMESTAMP,'orchard',0,0);
         INSERT INTO media_transcripts (account_id,media_id,status,requested_at,created_at,text)
             VALUES (1,'x','queued',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'orchard');",
    )
    .execute(&mut *tx).await.unwrap();
    const HITS: &str = "SELECT
        (SELECT count(*) FROM messages WHERE text_search @@ to_tsquery('simple', $1)),
        (SELECT count(*) FROM media_transcripts WHERE text_search @@ to_tsquery('simple', $1))";
    let hits: (i64, i64) = sqlx::query_as(HITS)
        .bind("orch:*")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(hits, (1, 1));
    sqlx::raw_sql("UPDATE messages SET text='garden'; DELETE FROM media_transcripts")
        .execute(&mut *tx)
        .await
        .unwrap();
    let hits: (i64, i64) = sqlx::query_as(HITS)
        .bind("orch:*")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(hits, (0, 0));
    let hits: (i64, i64) = sqlx::query_as(HITS)
        .bind("gard:*")
        .fetch_one(&mut *tx)
        .await
        .unwrap();
    assert_eq!(hits, (1, 0));
    tx.rollback().await.unwrap();
}
