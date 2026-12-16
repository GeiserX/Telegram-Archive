// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::{fs, path::PathBuf, sync::Arc};
use tokio::sync::Notify;

#[derive(Default)]
pub(super) struct Probe {
    short: usize,
    /// A short attempt fails as the transport reports it, not as a short file.
    reports: bool,
    pause: Option<Arc<Notify>>,
    attempts: Mutex<Vec<(PathBuf, fs::Metadata)>>,
}

impl Probe {
    pub(super) async fn save(&self, path: &Path, bytes: u64, attempt: usize) -> Rpc<FileOutcome> {
        // A sparse payload needs no attachment-sized allocation. Even a short
        // file reports the requested length, exercising the on-disk check.
        fs::File::create_new(path)?.set_len(bytes - u64::from(attempt <= self.short))?;
        self.attempts
            .lock()
            .unwrap()
            .push((path.to_owned(), path.metadata()?));
        if self.reports && attempt <= self.short {
            // The transport unlinks its staging file before it reports.
            fs::remove_file(path)?;
            return Err(RpcError::Short);
        }
        if let Some(started) = &self.pause {
            started.notify_one();
            return std::future::pending().await;
        }
        Ok(FileOutcome::Saved { bytes })
    }
}

async fn setup(root: &Path) -> (Database, Archive, Config) {
    let db = Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let archive = Archive::open(db.clone(), root.to_owned(), OWNER, 1, "A")
        .await
        .unwrap();
    let config = Config::from_map([("DOWNLOAD_MEDIA_TYPES", "document")]).unwrap();
    (db, archive, config)
}

fn source(probe: Probe) -> Fake {
    let mut row = raw(4);
    let mut attachment = media(12);
    let e::MessageMedia::Document(m) = &mut attachment else {
        unreachable!()
    };
    let Some(e::Document::Document(doc)) = &mut m.document else {
        unreachable!()
    };
    doc.size = 1 << 20;
    row.media = Some(attachment);
    Fake {
        probe: Some(probe),
        ..scripted(vec![row.into()])
    }
}

#[tokio::test]
async fn history_publishes_the_transport_file_after_a_short_attempt() {
    let root = tempfile::tempdir().unwrap();
    let (db, archive, config) = setup(root.path()).await;
    let fake = source(Probe {
        short: 1,
        ..Default::default()
    });
    let mut c = client(fake, &db, archive.account_id(), &config);
    assert_eq!(c.run(&archive).await.unwrap().downloads, 1);
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let (path, hash): (String, String) = sqlx::query_as(
        "SELECT file_path,content_hash FROM media WHERE downloaded=1 AND telegram_file_id='12'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(
        hash,
        "30e14955ebf1352266dc2ff8067e68104607e750abb9d3b36582b8af909fcb58"
    );
    let shared = root.path().join("_shared").canonicalize().unwrap();
    let attempts = c.source.probe.unwrap().attempts.into_inner().unwrap();
    assert_eq!(attempts.len(), 2);
    for (stage, _) in &attempts {
        let dir = stage.parent().unwrap();
        assert_eq!(dir.parent(), Some(shared.as_path()));
        assert!(!dir.exists());
    }
    let published = fs::metadata(&path).unwrap();
    assert_eq!(published.len(), 1 << 20);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Routing through Client::download and rewriting the bytes would
        // give the shared file a different inode.
        let saved = &attempts[1].1;
        assert_eq!(
            (published.dev(), published.ino()),
            (saved.dev(), saved.ino())
        );
        assert!(fs::read_link(path).unwrap().starts_with("../_shared/30"));
    }
}

#[tokio::test]
async fn a_short_transport_read_keeps_the_retry_budget() {
    let root = tempfile::tempdir().unwrap();
    let (db, archive, config) = setup(root.path()).await;
    let fake = source(Probe {
        short: 1,
        reports: true,
        ..Default::default()
    });
    let mut c = client(fake, &db, archive.account_id(), &config);
    assert_eq!(c.run(&archive).await.unwrap().downloads, 1);
    assert_eq!(*c.source.saves.lock().unwrap(), 2);
    assert!(c.failure.is_none());
}

// The transport retries a short read within MEDIA_REFRESH_MAX_ATTEMPTS, as
// 9.x does in one loop (telegram_backup.py:4964-4992). The history writer
// must not start that budget again: one run makes three attempts, not nine.
#[tokio::test]
async fn a_short_transport_read_uses_one_attempt_budget() {
    let root = tempfile::tempdir().unwrap();
    let (db, archive, config) = setup(root.path()).await;
    let fake = source(Probe {
        short: usize::MAX,
        reports: true,
        ..Default::default()
    });
    let mut c = client(fake, &db, archive.account_id(), &config);
    assert_eq!(c.run(&archive).await.unwrap().downloads, 0);
    assert_eq!(*c.source.saves.lock().unwrap(), 3);
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let pending: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM media WHERE downloaded=0 AND file_path IS NULL")
            .fetch_one(pool)
            .await
            .unwrap();
    assert_eq!(pending, 1);
}

#[tokio::test]
async fn short_history_files_exhaust_only_the_initial_budget() {
    let root = tempfile::tempdir().unwrap();
    let (db, archive, config) = setup(root.path()).await;
    let fake = source(Probe {
        short: 4,
        ..Default::default()
    });
    let mut c = client(fake, &db, archive.account_id(), &config);
    assert_eq!(c.run(&archive).await.unwrap().downloads, 0);
    assert_eq!(*c.source.saves.lock().unwrap(), 3);
    let Database::Sqlite(pool) = &db else {
        unreachable!()
    };
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM media WHERE downloaded=0 AND download_attempts=0
         AND file_path IS NULL AND content_hash IS NULL",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
    assert_eq!(
        fs::read_dir(root.path().join("_shared")).unwrap().count(),
        0
    );
    assert_eq!(
        fs::read_dir(root.path().join(CHAT.to_string()))
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn dropping_history_during_save_removes_the_partial_file() {
    let root = tempfile::tempdir().unwrap();
    let (db, archive, config) = setup(root.path()).await;
    let started = Arc::new(Notify::new());
    let fake = source(Probe {
        short: 1,
        pause: Some(started.clone()),
        ..Default::default()
    });
    let mut c = client(fake, &db, archive.account_id(), &config);
    tokio::select! {
        result = c.run(&archive) => panic!("unexpected completion: {result:?}"),
        () = started.notified() => {}
    }
    let attempts = c.source.probe.unwrap().attempts.into_inner().unwrap();
    assert_eq!(attempts.len(), 1);
    assert!(!attempts[0].0.parent().unwrap().exists());
    assert_eq!(
        fs::read_dir(root.path().join("_shared")).unwrap().count(),
        0
    );
}

// An auth failure during a reference refresh stops the sweep at once and
// reports it. 9.14.2 fails the file and stops at the next call; v10 stops
// here, so no later file is requested and no row is charged an attempt.
#[tokio::test]
async fn an_auth_failure_in_a_refresh_stops_the_sweep() {
    let auth: [fn() -> RpcError; 2] = [|| RpcError::Unauthorized, || RpcError::CodeExpired];
    for error in auth {
        let shown = error().to_string();
        let root = tempfile::tempdir().unwrap();
        let (db, archive, config) = setup(root.path()).await;
        let mut first = raw(4);
        first.media = Some(media(12));
        let mut second = raw(5);
        second.media = Some(media(13));
        let fake = Fake {
            expired: 1,
            refresh_error: Some(error),
            ..scripted(vec![first.into(), second.into()])
        };
        let mut c = client(fake, &db, archive.account_id(), &config);
        let result = c.run(&archive).await;
        assert!(
            matches!(result, Err(CaptureError::Unauthorized)),
            "{shown}: {result:?}"
        );
        assert_eq!(*c.source.saves.lock().unwrap(), 1, "{shown}");
        assert_eq!(*c.source.refreshes.lock().unwrap(), 1, "{shown}");
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let charged: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media WHERE downloaded=1 OR download_attempts>0",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_eq!(charged, 0, "{shown}");
    }
}
