// SPDX-License-Identifier: GPL-3.0-or-later
//! Hard deletion on PostgreSQL, on an isolated socket-only cluster.
//! Never read a connection URL or reuse a server.
use super::*;
use std::process::Command;

struct Cluster(tempfile::TempDir);

impl Drop for Cluster {
    fn drop(&mut self) {
        let _ = Command::new("pg_ctl")
            .arg("-D")
            .arg(self.0.path().join("data"))
            .args(["-m", "immediate", "-w", "stop"])
            .status();
    }
}

async fn cluster() -> (Cluster, Database) {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let init = Command::new("initdb")
        .arg("-D")
        .arg(&data)
        .args([
            "--no-locale",
            "-E",
            "UTF8",
            "-U",
            "synthetic",
            "-A",
            "trust",
        ])
        .output()
        .unwrap();
    assert!(init.status.success());
    let socket = dir.path().canonicalize().unwrap();
    assert!(
        Command::new("pg_ctl")
            .arg("-D")
            .arg(&data)
            .arg("-l")
            .arg(dir.path().join("server.log"))
            .arg("-o")
            .arg(format!("-c listen_addresses='' -k '{}'", socket.display()))
            .args(["-w", "start"])
            .status()
            .unwrap()
            .success()
    );
    let cluster = Cluster(dir);
    let db = Database::connect(&format!(
        "postgresql://synthetic@localhost/postgres?host={}&sslmode=disable",
        socket.display()
    ))
    .await
    .unwrap();
    db.migrate().await.unwrap();
    (cluster, db)
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn only_a_readable_missing_message_is_deleted_on_postgres() {
    let (_cluster, db) = cluster().await;
    access::every_case(&db).await;
    db.close().await;
}

/// A chat purge locks the chat row before it deletes children. A confirmed
/// hard delete must queue behind that lock before it touches any child row
/// or the message's observation key.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn hard_delete_waits_for_the_chat_lock_on_postgres() {
    let (_cluster, db) = cluster().await;
    let Database::Postgres(pool) = db.clone() else {
        unreachable!()
    };
    sqlx::raw_sql(
        "UPDATE accounts SET telegram_user_id=10 WHERE id=1;
        INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES (1,42,'first','private',0);
        INSERT INTO messages(account_id,id,chat_id,date,text,is_outgoing,is_pinned)
          VALUES (1,1,42,CURRENT_TIMESTAMP,'gone',0,0),(1,2,42,CURRENT_TIMESTAMP,'kept',0,0);
        INSERT INTO metadata(key,value) VALUES ('reaction_observed_us:1:42:1','4'),('reaction_observed_us:1:42:2','5');",
    )
    .execute(&pool)
    .await
    .unwrap();
    let store = Store::new(&db, 1, 10).await.unwrap();

    let mut purge = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM chats WHERE account_id=1 AND id=42 FOR UPDATE")
        .fetch_one(&mut *purge)
        .await
        .unwrap();
    let mut report = Changes::default();
    let batch = wire::Batch {
        present: vec![],
        expanded: Default::default(),
        deleted: vec![1],
        unknown: 0,
    };
    {
        let removal = store.apply(
            42,
            batch,
            ta_config::DeletionMode::Hard,
            crate::now(),
            &mut report,
        );
        tokio::pin!(removal);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            tokio::select! {
                result = &mut removal => panic!("hard delete bypassed the chat lock: {result:?}"),
                waiting = sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
                     AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                ).fetch_one(&mut *purge) => {
                    if waiting.unwrap() {
                        break;
                    }
                    assert!(std::time::Instant::now() < deadline, "hard delete never reached the chat lock");
                }
            }
        }
        // NOWAIT fails if the delete locked a child before waiting on the chat.
        sqlx::query("SELECT id FROM messages WHERE account_id=1 AND chat_id=42 FOR UPDATE NOWAIT")
            .fetch_all(&mut *purge)
            .await
            .unwrap();
        sqlx::query(
            "SELECT key FROM metadata WHERE key LIKE 'reaction_observed_us:%' FOR UPDATE NOWAIT",
        )
        .fetch_all(&mut *purge)
        .await
        .unwrap();
        purge.commit().await.unwrap();
        removal.await.unwrap();
    }
    assert_eq!(report.deleted, 1);
    let left: Vec<String> = sqlx::query_scalar(
        "SELECT key FROM metadata WHERE key LIKE 'reaction_observed_us:%' ORDER BY key",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(left, ["reaction_observed_us:1:42:2"]);
    let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM messages ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(ids, [2]);
    db.close().await;
}

/// PostgreSQL hands out a used row id when its sequence is behind. The next
/// migration moves it, and then the same batch is stored.
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_used_reaction_id_names_the_counter_on_postgres() {
    let (_cluster, db) = cluster().await;
    let Database::Postgres(pool) = db.clone() else {
        unreachable!()
    };
    sqlx::raw_sql(
        "UPDATE accounts SET telegram_user_id=10 WHERE id=1;
        INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES (1,42,'first','private',0);
        INSERT INTO messages(account_id,id,chat_id,date,text,is_outgoing,is_pinned)
          VALUES (1,1,42,CURRENT_TIMESTAMP,'one',0,0),(1,2,42,CURRENT_TIMESTAMP,'two',0,0);
        INSERT INTO reactions(id,account_id,chat_id,message_id,emoji,count,created_at)
          SELECT id,1,42,1,'old '||id,1,CURRENT_TIMESTAMP FROM generate_series(1,9) id;",
    )
    .execute(&pool)
    .await
    .unwrap();
    let store = Store::new(&db, 1, 10).await.unwrap();
    let refresh = || {
        let update = [(2, vec![("paid".to_owned(), 1)])].into();
        store.refresh(42, update, crate::now())
    };
    let log = ta_say::capture();
    // A second try alone does not help: the next id is used too.
    for _ in 0..2 {
        assert!(refresh().await.is_err());
        assert_eq!(
            log.take(),
            [
                "WARNING - telegram_archive.db.adapter - Reactions sequence out of sync during reconcile; this batch is not stored. Run archive-tg migrate to check the id counters"
            ]
        );
    }
    db.migrate().await.unwrap();
    refresh().await.unwrap();
    let new: Vec<(i32, String)> =
        sqlx::query_as("SELECT id,emoji FROM reactions WHERE message_id=2")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(new, [(10, "paid".to_owned())]);
    assert!(log.take().is_empty());
    db.close().await;
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn a_damaged_row_does_not_undo_its_batch_on_postgres() {
    let (_cluster, db) = cluster().await;
    let refuse = "UPDATE accounts SET telegram_user_id=10 WHERE id=1;
        INSERT INTO messages(account_id,id,chat_id,date,text,is_outgoing,is_pinned)
          VALUES (1,1,42,CURRENT_TIMESTAMP,'before',0,0),(1,2,42,CURRENT_TIMESTAMP,'second',0,0);
        CREATE FUNCTION no_version() RETURNS trigger LANGUAGE plpgsql
        AS 'BEGIN RAISE EXCEPTION ''synthetic''; END';
        CREATE TRIGGER no_version BEFORE INSERT ON message_versions FOR EACH ROW
        WHEN (NEW.message_id=6) EXECUTE FUNCTION no_version()";
    let Database::Postgres(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES (1,42,'first','private',0)",
    )
    .execute(pool)
    .await
    .unwrap();
    damaged_rows_cost_only_themselves(&db, refuse).await;
    db.close().await;
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn postgres_edit_recheck_adds_no_name() {
    let (_cluster, db) = cluster().await;
    let Database::Postgres(pool) = &db else {
        unreachable!()
    };
    sqlx::raw_sql(
        "UPDATE accounts SET telegram_user_id=10 WHERE id=1;
        INSERT INTO accounts(id,telegram_user_id) VALUES(2,20);
        INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
          (1,42,'first','private',0),(2,42,'second','private',0);
        INSERT INTO messages(account_id,id,chat_id,date,text,is_outgoing,is_pinned)
          VALUES (1,1,42,'2020-01-01','before',0,0),(2,1,42,'2020-01-01','before',0,0);",
    )
    .execute(pool)
    .await
    .unwrap();
    edits::an_edit_recheck_adds_no_name(db).await;
}
