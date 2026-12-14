//! Invoked by parity.py with disposable SQLite files and a socket-only
//! PostgreSQL cluster. Never read DATABASE_URL or a developer's archive.
use ta_db::{Database, HEAD};

// push_owner and purge_channels on each backend, in a transaction that is
// rolled back so the archive stays as the oracle wrote it.
macro_rules! push_ownership {
    ($pool:expr) => {{
        use ta_db::{Claimant, Collision, PushOwner};
        let mut tx = $pool.begin().await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO viewer_tokens
                (id,label,token_hash,token_salt,created_by,allowed_chat_ids,is_revoked,expires_at)
             VALUES (901,'solo','p1','s','f','[]',0,NULL), (902,'pair','p2','s','f','[]',1,NULL),
                    (903,'pair','p3','s','f','[]',0,NULL), (904,'old','p4','s','f','[]',0,'2020-01-01 00:00:00'),
                    (905,NULL,'p5','s','f','[]',0,NULL);
             INSERT INTO viewer_accounts (username,password_hash,salt,created_by,is_active)
             VALUES ('token:old','h','s','f',1), ('plain','h','s','f',1);
             INSERT INTO push_subscriptions (endpoint,p256dh,auth,username)
             VALUES ('https://push.invalid/a','k','a','token:solo'), ('https://push.invalid/b','k','a','plain')",
        )
        .execute(&mut *tx)
        .await
        .unwrap();
        let configured = ["operator".to_owned()].into();
        let now = chrono::NaiveDate::from_ymd_opt(2024, 1, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        for (name, expected) in [
            ("token:solo", PushOwner::Owner(Claimant::Share(901))),
            ("token:pair", PushOwner::Collision(Collision::SharedLabel)),
            ("token:old", PushOwner::Collision(Collision::DeadLink)),
            ("token:token:905", PushOwner::Owner(Claimant::Share(905))),
            ("plain", PushOwner::Owner(Claimant::Viewer)),
            ("operator", PushOwner::Owner(Claimant::Configured)),
            ("nobody", PushOwner::Nobody),
        ] {
            assert_eq!(
                ta_db::push_owner(&mut *tx, name, &configured, now).await.unwrap(),
                expected,
                "{name}"
            );
        }
        assert_eq!(
            ta_db::share_link_name(&mut *tx, 905).await.unwrap().as_deref(),
            Some("token:token:905")
        );
        ta_db::purge_channels(&mut *tx, "token:solo").await.unwrap();
        let left: Vec<String> =
            sqlx::query_scalar("SELECT username FROM push_subscriptions WHERE endpoint LIKE 'https://push.invalid/%'")
                .fetch_all(&mut *tx)
                .await
                .unwrap();
        assert_eq!(left, ["plain"]);
        tx.rollback().await.unwrap();
    }};
}

#[tokio::test]
#[ignore = "requires fixtures from tests/parity.py"]
async fn python_archives() {
    let dir = std::env::var("TA_DB_FIXTURES").unwrap();
    assert!(std::path::Path::new(&dir).join("fixture-marker").is_file());
    let names = std::fs::read_to_string(std::path::Path::new(&dir).join("fixture-marker")).unwrap();
    for name in names.lines() {
        let mut urls = vec![format!("sqlite+aiosqlite:///{dir}/{name}.db")];
        if std::path::Path::new(&dir).join("cluster").is_dir() {
            urls.push(format!(
                "postgresql+asyncpg:///{name}?host={dir}&user=fixture"
            ));
        }
        for url in urls {
            eprintln!("upgrading {name} on {}", url.split(':').next().unwrap());
            let db = Database::connect(&url).await.unwrap();
            let before = db.capabilities().await.unwrap();
            if name == "orm" {
                assert_eq!(before.legacy_revision, Some("018"));
            }
            if let Some(revision) = name.strip_prefix("unstamped") {
                assert_eq!(before.legacy_revision, Some(revision.min("018")));
            }
            if name == "legacy012"
                && let Database::Postgres(pool) = &db
            {
                // 013 expands a valid 500-character path by twelve characters.
                // Remove the extra probe row before comparing with the oracle.
                sqlx::query(
                    "INSERT INTO media(id,chat_id,message_id,file_path,downloaded)
                     VALUES ('boundary',-1000000000042,7,'files/42/' || repeat('x',491),1)",
                )
                .execute(pool)
                .await
                .unwrap();
                db.migrate().await.unwrap();
                let path: String = sqlx::query_scalar(
                    "DELETE FROM media WHERE account_id=1 AND id='boundary' RETURNING file_path",
                )
                .fetch_one(pool)
                .await
                .unwrap();
                assert_eq!(path, format!("files/-1000000000042/{}", "x".repeat(491)));
            }
            if name == "legacy018"
                && let Database::Postgres(pool) = &db
            {
                // Reject the very last write after the key rewrite, then
                // verify the original schema and data before retrying.
                sqlx::query("ALTER TABLE alembic_version ADD CONSTRAINT deny_head CHECK(version_num <> '044')")
                    .execute(pool).await.unwrap();
                assert!(db.migrate().await.is_err());
                let failed = db.capabilities().await.unwrap();
                assert_eq!(failed.revision.as_deref(), Some("018"));
                assert!(!failed.has_table("accounts"));
                assert_eq!(failed.primary_key("messages"), ["id", "chat_id"]);
                assert_eq!(
                    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM messages")
                        .fetch_one(pool)
                        .await
                        .unwrap(),
                    2
                );
                sqlx::query("ALTER TABLE alembic_version DROP CONSTRAINT deny_head")
                    .execute(pool)
                    .await
                    .unwrap();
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
            if name == "fresh"
                && let Database::Postgres(pool) = &db
            {
                postgres_purge_order(pool).await;
            }
            if name == "fresh" {
                match &db {
                    Database::Sqlite(pool) => push_ownership!(pool),
                    Database::Postgres(pool) => push_ownership!(pool),
                }
            }
            db.close().await;
        }
    }
}

// Two transactions purge overlapping names, each listing them in the other's
// order. The first already holds one name when the second starts, so if the
// second locked in its own order it would hold the other name and both would
// wait: PostgreSQL then aborts one with a deadlock. Sorted, both finish.
async fn postgres_purge_order(pool: &sqlx::PgPool) {
    let mut first = pool.begin().await.unwrap();
    ta_db::purge_channels(&mut *first, "order:a").await.unwrap();
    let second = tokio::spawn({
        let pool = pool.clone();
        async move {
            let mut tx = pool.begin().await?;
            ta_db::purge_channels_many(&mut *tx, ["order:b", "order:a"]).await?;
            tx.commit().await
        }
    });
    // Let the second transaction reach its first lock.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    ta_db::purge_channels_many(&mut *first, ["order:a", "order:b"])
        .await
        .unwrap();
    first.commit().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(30), second)
        .await
        .expect("the second purge finishes")
        .unwrap()
        .unwrap();
}

async fn postgres_search(pool: &sqlx::PgPool) {
    let mut tx = pool.begin().await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, String>("SHOW TimeZone")
            .fetch_one(&mut *tx)
            .await
            .unwrap(),
        "UTC"
    );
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
