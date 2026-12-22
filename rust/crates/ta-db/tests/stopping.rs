// SPDX-License-Identifier: GPL-3.0-or-later
//! Alone in its process, because the stop flag is global.
use std::{
    sync::atomic::Ordering::Relaxed,
    time::{Duration, Instant},
};
use ta_db::{Database, STOPPING, begin_write};

#[tokio::test]
async fn a_stop_ends_the_wait_for_a_lock() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:///{}/archive.db", dir.path().display());
    let Database::Sqlite(other) = Database::connect(&url).await.unwrap() else {
        unreachable!()
    };
    let options = other.connect_options().as_ref().clone();
    let pool = sqlx::SqlitePool::connect_with(options.busy_timeout(Duration::from_millis(100)))
        .await
        .unwrap();
    let _held = other.begin_with("BEGIN IMMEDIATE").await.unwrap();
    let start = Instant::now();
    let (write, ()) = tokio::join!(begin_write(&pool), async {
        tokio::time::sleep(Duration::from_millis(250)).await;
        STOPPING.store(true, Relaxed);
    });
    assert!(write.is_err());
    // Six waits take 3.7 s. The stop allows the one in progress.
    assert!(start.elapsed() < Duration::from_millis(1500));
}
