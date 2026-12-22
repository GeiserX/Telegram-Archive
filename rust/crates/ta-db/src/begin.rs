// SPDX-License-Identifier: GPL-3.0-or-later
//! The start of a backup write.
use sqlx::{Database, Pool, Transaction};
use std::time::Duration;

/// Start a write as 9.x does (db/adapter.py:1085, `retry_on_locked`). Another
/// program can hold the SQLite write lock longer than DATABASE_TIMEOUT: wait
/// for it up to six times. Nothing is written yet, so a repeat is safe. With
/// `live` it waits once: the update loop of the listener must not stop so long.
pub async fn begin_write<D: Database>(
    pool: &Pool<D>,
    live: bool,
) -> sqlx::Result<Transaction<'static, D>> {
    let mut pauses = [100, 200, 400, 800, 1600].into_iter().enumerate();
    loop {
        let started = if D::NAME == "SQLite" {
            pool.begin_with("BEGIN IMMEDIATE").await
        } else {
            pool.begin().await
        };
        let locked = matches!(&started, Err(e) if crate::sqlite_code(e).is_some_and(|c| matches!(c & 0xff, 5 | 6)));
        let Some((attempt, pause)) = pauses.next().filter(|_| locked && !live) else {
            return started;
        };
        let pause = Duration::from_millis(pause);
        ta_say::say!(
            Warn,
            "db.adapter",
            "Database error on a write, attempt {}/6. Retrying in {:.2}s... The archive database is locked.",
            attempt + 1,
            pause.as_secs_f64()
        );
        tokio::time::sleep(pause).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{Sqlite, SqlitePool};
    use std::time::Instant;

    /// Another program holds the lock. One wait of this pool is 100 ms.
    async fn locked() -> (tempfile::TempDir, Transaction<'static, Sqlite>, SqlitePool) {
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite:///{}/archive.db", dir.path().display());
        let crate::Database::Sqlite(other) = crate::Database::connect(&url).await.unwrap() else {
            unreachable!()
        };
        let options = other.connect_options().as_ref().clone();
        let pool = SqlitePool::connect_with(options.busy_timeout(Duration::from_millis(100)))
            .await
            .unwrap();
        (
            dir,
            other.begin_with("BEGIN IMMEDIATE").await.unwrap(),
            pool,
        )
    }

    #[tokio::test]
    async fn a_write_waits_for_a_lock_longer_than_one_wait() {
        let (_dir, held, pool) = locked().await;
        let (started, ()) = tokio::join!(begin_write(&pool, false), async {
            tokio::time::sleep(Duration::from_millis(600)).await;
            held.rollback().await.unwrap();
        });
        started.unwrap().commit().await.unwrap();
    }

    #[tokio::test]
    async fn a_lock_that_stays_fails_after_six_waits_and_a_stop_ends_them_at_once() {
        let (_dir, _held, pool) = locked().await;
        let start = Instant::now();
        let stopped =
            tokio::time::timeout(Duration::from_millis(250), begin_write(&pool, false)).await;
        assert!(stopped.is_err() && start.elapsed() < Duration::from_secs(1));
        let start = Instant::now();
        let error = begin_write(&pool, false).await.unwrap_err();
        assert_eq!(crate::sqlite_code(&error), Some(5));
        // Six waits of 100 ms and pauses of 3.1 s.
        assert!(start.elapsed() >= Duration::from_millis(3600));
    }

    #[tokio::test]
    async fn another_error_is_not_repeated() {
        let (_dir, held, pool) = locked().await;
        drop(held);
        pool.close().await;
        let start = Instant::now();
        let error = begin_write(&pool, false).await.unwrap_err();
        assert!(matches!(error, sqlx::Error::PoolClosed), "{error}");
        assert!(start.elapsed() < Duration::from_millis(90));
    }
}
