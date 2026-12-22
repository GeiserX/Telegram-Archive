// SPDX-License-Identifier: GPL-3.0-or-later
//! Hard deletion on PostgreSQL, on an isolated socket-only cluster.
//! Never read a connection URL or reuse a server.
#![cfg(unix)]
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

/// A chat purge locks the chat row before it deletes children. A hard
/// delete of one message must queue behind that lock before it touches any
/// child row or the message's observation key.
#[cfg(unix)]
#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn hard_delete_waits_for_the_chat_lock_on_postgres() {
    let (_cluster, db) = cluster().await;
    let Database::Postgres(pool) = db.clone() else {
        unreachable!()
    };
    let hard = config(&[("LISTEN_DELETIONS", "true"), ("DELETION_MODE", "hard")]);
    let mut l = Listener::open(db.clone(), hard.for_account(1).unwrap(), 100)
        .await
        .unwrap();
    l.apply(&mut Offline, &batch(vec![new(msg(7, 2, "body"))]))
        .await
        .unwrap();
    sqlx::query("INSERT INTO metadata(key,value) VALUES ('reaction_observed_us:1:7:2','3')")
        .execute(&pool)
        .await
        .unwrap();

    let mut purge = pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM chats WHERE account_id=1 AND id=7 FOR UPDATE")
        .fetch_one(&mut *purge)
        .await
        .unwrap();
    let mut offline = Offline;
    let deletion = batch(vec![delete(&[2])]);
    let removal = l.apply(&mut offline, &deletion);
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
    sqlx::query("SELECT id FROM messages WHERE account_id=1 AND chat_id=7 FOR UPDATE NOWAIT")
        .fetch_all(&mut *purge)
        .await
        .unwrap();
    sqlx::query(
        "SELECT key FROM metadata WHERE key='reaction_observed_us:1:7:2' FOR UPDATE NOWAIT",
    )
    .fetch_all(&mut *purge)
    .await
    .unwrap();
    purge.commit().await.unwrap();
    removal.await.unwrap();
    let left: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM messages),
                (SELECT COUNT(*) FROM metadata WHERE key LIKE 'reaction_observed_us:%')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, (0, 0));
    db.close().await;
}

#[tokio::test]
#[ignore = "needs initdb, pg_ctl and pg_trgm"]
async fn stored_exclusions_postgres() {
    let (_cluster, db) = cluster().await;
    super::excludes::stored_exclusions(db).await;
}
