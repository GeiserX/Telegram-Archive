use sqlx::SqlitePool;
use std::{
    fs,
    io::Write,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use ta_db::Database;
use ta_media::atomic::compute_file_hash;
use ta_media_db::*;
use tempfile::{TempDir, tempdir};

struct Fixture {
    db: Database,
    root: TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let f = Self {
            db,
            root: tempdir().unwrap(),
        };
        f.sql(
            "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
                (1,7,'a','group',0),(1,8,'c','group',0);
            INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES
                (1,7,1,CURRENT_TIMESTAMP,0,0),(1,8,1,CURRENT_TIMESTAMP,0,0);",
        )
        .await;
        fs::create_dir(f.root().join("_shared")).unwrap();
        fs::create_dir(f.root().join("8")).unwrap();
        f
    }

    fn pool(&self) -> &SqlitePool {
        let Database::Sqlite(pool) = &self.db else {
            unreachable!()
        };
        pool
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    async fn sql(&self, sql: &'static str) {
        sqlx::raw_sql(sql).execute(self.pool()).await.unwrap();
    }

    async fn set_hash(&self, id: &str, hash: &str) {
        sqlx::query("UPDATE media SET content_hash = $1 WHERE account_id = 1 AND id = $2")
            .bind(hash)
            .bind(id)
            .execute(self.pool())
            .await
            .unwrap();
    }

    async fn hash_of(&self, id: &str) -> Option<String> {
        sqlx::query_scalar("SELECT content_hash FROM media WHERE account_id = 1 AND id = $1")
            .bind(id)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }

    async fn count(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }
}

fn digest(bytes: &[u8]) -> String {
    let dir = tempdir().unwrap();
    let path = dir.path().join("bytes");
    fs::write(&path, bytes).unwrap();
    compute_file_hash(&path).unwrap()
}

// A digest recorded from damaged bytes cannot block their replacement,
// but the size rule still guards the new bytes, and an intact digest
// keeps the strict gate.
#[tokio::test]
async fn verification_replaces_a_file_whose_digest_records_the_damage() {
    let f = Fixture::new().await;
    f.sql(
        "INSERT INTO media(account_id,id,message_id,chat_id,file_path,file_size,downloaded) VALUES
        (1,'empty',1,7,'7/e',NULL,1),(1,'cut',1,7,'7/c',4,1),
        (1,'tolerance',1,7,'7/t',100,1),(1,'strict',1,7,'7/s',4,1);",
    )
    .await;
    fs::create_dir(f.root().join("7")).unwrap();
    fs::write(f.root().join("7/e"), b"").unwrap();
    fs::write(f.root().join("7/c"), b"x").unwrap();
    fs::write(f.root().join("7/t"), b"old").unwrap();
    fs::write(f.root().join("7/s"), b"x").unwrap();
    f.set_hash("empty", &digest(b"")).await;
    f.set_hash("cut", &digest(b"x")).await;
    f.set_hash("tolerance", &digest(b"old")).await;
    f.set_hash("strict", &digest(b"good")).await;
    let report = verify_media(&f.db, f.root(), 1, Default::default(), |row, _, file| {
        let bytes: &[u8] = match row.key.id.as_str() {
            "empty" | "cut" | "tolerance" => b"good",
            "strict" => b"evil",
            other => panic!("unexpected fetch {other}"),
        };
        file.write_all(bytes).unwrap();
        Fetch::Complete
    })
    .await
    .unwrap();
    assert_eq!(
        (
            report.corrupted,
            report.redownloaded,
            report.failed,
            report.refetch
        ),
        (4, 2, 2, 0)
    );
    for (id, name) in [("empty", "7/e"), ("cut", "7/c")] {
        assert_eq!(fs::read(f.root().join(name)).unwrap(), b"good");
        assert_eq!(f.hash_of(id).await, Some(digest(b"good")));
        #[cfg(unix)]
        ta_files::testing::assert_plain_mode(&f.root().join(name));
    }
    assert_eq!(fs::read(f.root().join("7/t")).unwrap(), b"old");
    assert_eq!(f.hash_of("tolerance").await, Some(digest(b"old")));
    assert_eq!(fs::read(f.root().join("7/s")).unwrap(), b"x");
    assert_eq!(f.hash_of("strict").await, Some(digest(b"good")));
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media WHERE downloaded = 1")
            .await,
        4
    );
    assert!(!f.root().join("7/e.verify-bak").exists());
}

#[cfg(unix)]
#[test]
fn new_files_follow_the_umask() {
    ta_files::testing::under_umasks(&[
        "verification_replaces_a_file_whose_digest_records_the_damage",
    ]);
}

// A chat folder removed by hand is created again for the fetch. A failed
// fetch leaves no folder behind, so the absence is still not proof of loss.
#[tokio::test]
async fn verification_recreates_a_missing_chat_folder_only_for_the_fetch() {
    let f = Fixture::new().await;
    f.sql(
        "INSERT INTO media(account_id,id,message_id,chat_id,file_path,file_size,downloaded) VALUES
        (1,'a',1,7,'7/a',4,1);",
    )
    .await;
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = calls.clone();
    let report = verify_media(&f.db, f.root(), 1, Default::default(), move |_, _, file| {
        seen.fetch_add(1, Ordering::SeqCst);
        file.write_all(b"good").unwrap();
        Fetch::Complete
    })
    .await
    .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!((report.missing, report.redownloaded), (1, 1));
    assert_eq!(fs::read(f.root().join("7/a")).unwrap(), b"good");
    assert_eq!(f.hash_of("a").await, Some(digest(b"good")));

    let f = Fixture::new().await;
    f.sql(
        "INSERT INTO media(account_id,id,message_id,chat_id,file_path,file_size,downloaded) VALUES
        (1,'b',1,7,'7/b',4,1),(1,'elsewhere',1,7,'9/x',4,1),(1,'deep',1,7,'7/sub/y',4,1);",
    )
    .await;
    let report = verify_media(
        &f.db,
        f.root(),
        1,
        Default::default(),
        |row, _, _| match row.key.id.as_str() {
            "b" => Fetch::Failed,
            other => panic!("unexpected fetch {other}"),
        },
    )
    .await
    .unwrap();
    assert_eq!((report.failed, report.refetch), (3, 0));
    for name in ["7", "9"] {
        assert!(!f.root().join(name).exists());
    }
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media WHERE downloaded = 1")
            .await,
        3
    );
}

// The save CAS misses because another writer replaced the row and its
// file after this pass persisted. The winner's file must survive.
#[cfg(unix)]
#[tokio::test]
async fn verification_never_rolls_back_over_a_concurrent_writer() {
    use std::os::unix::fs::MetadataExt;
    use std::time::{Duration, Instant};
    let f = Fixture::new().await;
    f.sql(
        "INSERT INTO media(account_id,id,message_id,chat_id,file_path,file_size,downloaded) VALUES
        (1,'r',1,7,'7/r',100,1);",
    )
    .await;
    fs::create_dir(f.root().join("7")).unwrap();
    let dest = f.root().join("7/r");
    let winner = f.root().join("7/winner");
    fs::write(&dest, b"old").unwrap();
    fs::write(&winner, b"winner").unwrap();
    let original = fs::metadata(&dest).unwrap().ino();
    let pool = f.pool().clone();
    let (race_dest, race_winner) = (dest.clone(), winner.clone());
    let report = verify_media(&f.db, f.root(), 1, Default::default(), move |_, _, file| {
        file.write_all(&[b'g'; 100]).unwrap();
        // Hold the only connection so the save waits until the race is done.
        let handle = tokio::runtime::Handle::current();
        let mut conn = handle.block_on(pool.acquire()).unwrap();
        let (dest, winner) = (race_dest.clone(), race_winner.clone());
        handle.clone().spawn_blocking(move || {
            let start = Instant::now();
            while fs::symlink_metadata(&dest).is_ok_and(|m| m.ino() == original) {
                assert!(start.elapsed() < Duration::from_secs(10));
                std::thread::sleep(Duration::from_millis(1));
            }
            fs::rename(&winner, &dest).unwrap();
            handle
                .block_on(
                    sqlx::query(
                        "UPDATE media SET content_hash = 'winner', file_size = 6 WHERE id = 'r'",
                    )
                    .execute(&mut *conn),
                )
                .unwrap();
        });
        Fetch::Complete
    })
    .await
    .unwrap();
    assert_eq!((report.redownloaded, report.failed), (0, 1));
    assert_eq!(fs::read(&dest).unwrap(), b"winner");
    assert!(!winner.exists());
    // The backup is the only copy of the original left; it stays.
    assert_eq!(fs::read(f.root().join("7/r.verify-bak")).unwrap(), b"old");
    assert_eq!(f.hash_of("r").await.as_deref(), Some("winner"));
}

// Python's mark_media_for_redownload(keep_path=True) has no state
// predicate, so a pending row at the retry cap is queued again.
#[tokio::test]
async fn single_row_repair_requeues_a_pending_row_at_the_retry_cap() {
    let f = Fixture::new().await;
    f.sql(
        "INSERT INTO media(account_id,id,message_id,chat_id,file_path,file_size,downloaded,
            download_attempts) VALUES (1,'p',1,7,'7/gone',4,0,5);",
    )
    .await;
    fs::create_dir(f.root().join("7")).unwrap();
    let key = MediaKey {
        account_id: 1,
        id: "p".into(),
    };
    assert_eq!(
        repair_media_row(&f.db, f.root(), &key, false)
            .await
            .unwrap(),
        Some(RepairOutcome::Missing)
    );
    assert_eq!(
        f.count("SELECT download_attempts FROM media WHERE id = 'p'")
            .await,
        5
    );
    assert_eq!(
        repair_media_row(&f.db, f.root(), &key, true).await.unwrap(),
        Some(RepairOutcome::Refetch)
    );
    assert_eq!(
        f.count(
            "SELECT COUNT(*) FROM media WHERE id = 'p' AND downloaded = 0
             AND download_attempts = 0 AND file_path = '7/gone'"
        )
        .await,
        1
    );
}

// As 9.x does, an empty file is suspect even for a document declared
// empty, and so is fetched again. A zero-byte fetch completes such a row,
// whether its empty file was still there or gone.
#[tokio::test]
async fn verification_accepts_a_zero_byte_fetch_of_a_document_declared_empty() {
    let f = Fixture::new().await;
    let pass = || {
        verify_media(&f.db, f.root(), 1, Default::default(), |_, _, _| {
            Fetch::Complete
        })
    };
    // Gone, with no other copy to restore it from.
    f.sql(
        "INSERT INTO media(account_id,id,message_id,chat_id,file_path,file_size,downloaded) VALUES
        (1,'gone',1,8,'8/g',0,1);",
    )
    .await;
    f.set_hash("gone", &digest(b"")).await;
    let report = pass().await.unwrap();
    assert_eq!(
        (report.missing, report.redownloaded, report.failed),
        (1, 1, 0),
        "{report:?}"
    );
    // Still there, and empty.
    f.sql("UPDATE media SET id='kept', file_path='8/k' WHERE id='gone';")
        .await;
    fs::rename(f.root().join("8/g"), f.root().join("8/k")).unwrap();
    let report = pass().await.unwrap();
    assert_eq!(
        (report.corrupted, report.redownloaded, report.failed),
        (1, 1, 0),
        "{report:?}"
    );
    assert_eq!(fs::read(f.root().join("8/k")).unwrap(), b"");
    assert!(!f.root().join("8/k.verify-bak").exists());
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media WHERE downloaded = 1 AND file_size = 0 AND content_hash IS NOT NULL")
            .await,
        1
    );
}

// A stored empty-file digest records damage, not the attachment. With the
// file gone the size rule decides, as it does while the empty file exists.
#[tokio::test]
async fn verification_refetches_a_missing_file_whose_digest_is_the_empty_file() {
    let f = Fixture::new().await;
    f.sql(
        "INSERT INTO media(account_id,id,message_id,chat_id,file_path,file_size,downloaded) VALUES
        (1,'e',1,8,'8/e',4,1);",
    )
    .await;
    f.set_hash("e", &digest(b"")).await;
    let report = verify_media(&f.db, f.root(), 1, Default::default(), |_, _, file| {
        file.write_all(b"good").unwrap();
        Fetch::Complete
    })
    .await
    .unwrap();
    assert_eq!((report.missing, report.redownloaded), (1, 1));
    assert_eq!(fs::read(f.root().join("8/e")).unwrap(), b"good");
    assert_eq!(f.hash_of("e").await, Some(digest(b"good")));
}

// A stop between the backup link and the publication leaves a second name
// for the same damaged bytes. The next pass recovers it instead of failing
// on the taken name forever; a backup with other bytes is never discarded.
#[cfg(unix)]
#[tokio::test]
async fn verification_recovers_a_backup_left_by_an_interrupted_replacement() {
    let f = Fixture::new().await;
    f.sql(
        "INSERT INTO media(account_id,id,message_id,chat_id,file_path,file_size,downloaded) VALUES
        (1,'r',1,8,'8/r',4,1),(1,'k',1,8,'8/k',4,1);",
    )
    .await;
    let root = f.root();
    fs::write(root.join("8/r"), b"x").unwrap();
    fs::hard_link(root.join("8/r"), root.join("8/r.verify-bak")).unwrap();
    fs::write(root.join("8/k"), b"x").unwrap();
    fs::write(root.join("8/k.verify-bak"), b"only").unwrap();
    let report = verify_media(&f.db, root, 1, Default::default(), |_, _, file| {
        file.write_all(b"good").unwrap();
        Fetch::Complete
    })
    .await
    .unwrap();
    assert_eq!((report.redownloaded, report.failed), (1, 1));
    assert_eq!(fs::read(root.join("8/r")).unwrap(), b"good");
    assert!(!root.join("8/r.verify-bak").exists());
    assert_eq!(fs::read(root.join("8/k")).unwrap(), b"x");
    assert_eq!(fs::read(root.join("8/k.verify-bak")).unwrap(), b"only");
}

// An empty shared blob carries the empty-file digest, which a damaged row
// can also store. It never stands in for a missing non-empty attachment.
#[tokio::test]
async fn verification_never_recovers_a_missing_file_from_an_empty_blob() {
    let f = Fixture::new().await;
    f.sql(
        "INSERT INTO media(account_id,id,message_id,chat_id,file_path,file_size,downloaded) VALUES
        (1,'e',1,8,'8/e',4,1);",
    )
    .await;
    let empty = digest(b"");
    f.set_hash("e", &empty).await;
    let bucket = f.root().join("_shared").join(&empty[..2]);
    fs::create_dir(&bucket).unwrap();
    fs::write(bucket.join("e"), b"").unwrap();
    let report = verify_media(&f.db, f.root(), 1, Default::default(), |_, _, file| {
        file.write_all(b"good").unwrap();
        Fetch::Complete
    })
    .await
    .unwrap();
    assert_eq!((report.restored, report.redownloaded), (0, 1));
    assert_eq!(fs::read(f.root().join("8/e")).unwrap(), b"good");
}

// A shared bucket created by a run whose sync of `_shared` failed already
// exists on the retry. The retry must sync that entry again before it
// publishes into the bucket.
#[cfg(unix)]
#[tokio::test]
async fn verification_resyncs_a_shared_bucket_an_earlier_run_created() {
    use ta_media::atomic::fail_next_sync;
    let f = Fixture::new().await;
    let root = f.root().canonicalize().unwrap();
    f.sql(
        "INSERT INTO media(account_id,id,message_id,chat_id,file_path,file_name,file_size,downloaded)
        VALUES (1,'s',1,8,'8/s','s',4,1);",
    )
    .await;
    std::os::unix::fs::symlink("../_shared/ab/s", root.join("8/s")).unwrap();
    let run = || {
        verify_media(&f.db, &root, 1, Default::default(), |_, _, file| {
            file.write_all(b"good").unwrap();
            Fetch::Complete
        })
    };
    for _ in 0..2 {
        fail_next_sync(&root.join("_shared"));
        let report = run().await.unwrap();
        assert_eq!((report.redownloaded, report.failed), (0, 1));
        assert!(root.join("_shared/ab").is_dir());
        assert!(!root.join("_shared/ab/s").exists());
    }
    assert_eq!(run().await.unwrap().redownloaded, 1);
    assert_eq!(fs::read(root.join("_shared/ab/s")).unwrap(), b"good");
}

// With DEDUPLICATE_MEDIA a repaired file ends as a link to the account's
// shared copy of the same bytes, under whatever name that copy has.
#[cfg(unix)]
#[tokio::test]
async fn a_repaired_file_gets_its_shared_copy() {
    let f = Fixture::new().await;
    f.sql(
        "INSERT INTO media(account_id,id,message_id,chat_id,type,file_name,file_path,file_size,downloaded)
        VALUES (1,'old',1,8,'document','first','8/first',4,1),
        (1,'new',1,7,'document','second','7/second',4,1);",
    )
    .await;
    let hash = digest(b"good");
    let blob = f.root().join("_shared").join(&hash[..2]).join("first");
    fs::create_dir_all(blob.parent().unwrap()).unwrap();
    fs::create_dir(f.root().join("7")).unwrap();
    fs::write(&blob, b"good").unwrap();
    let path = f.root().join("7/second");
    fs::write(&path, b"good").unwrap();
    f.set_hash("old", &hash).await;
    f.set_hash("new", &hash).await;
    let row = MediaRow {
        key: MediaKey {
            account_id: 1,
            id: "new".into(),
        },
        chat_id: 7,
        kind: "document".into(),
        file_name: Some("second".into()),
        file_path: Some("7/second".into()),
        file_size: Some(4),
        content_hash: None,
        downloaded: true,
        skip_reason: None,
        width: None,
        height: None,
    };
    share_repaired(&f.db, f.root(), &row).await.unwrap();
    assert!(path.symlink_metadata().unwrap().is_symlink());
    assert_eq!(path.canonicalize().unwrap(), blob.canonicalize().unwrap());
    assert_eq!(f.hash_of("new").await, Some(hash));
}

// The callback logs its own failures. A complete download that the archive
// refuses, or can not store, has its line here (9.16.2 telegram_backup.py:
// 2878-2883).
#[tokio::test]
async fn a_download_that_is_not_kept_has_one_line() {
    use std::mem::ManuallyDrop;
    thread_local! {
        // The callback and the lines share the blocking thread.
        static LOG: ManuallyDrop<ta_say::Captured> = ManuallyDrop::new(ta_say::capture());
    }
    let f = Fixture::new().await;
    f.sql(
        "INSERT INTO media(account_id,id,message_id,chat_id,file_path,file_size,downloaded) VALUES
            (1,'a',1,8,'8/a',4,1),(1,'b',1,8,'8/b',4,1),(1,'c',1,8,'8/c',4,1),
            (1,'d',1,8,'8/d',4,1),(1,'e',1,8,'8/e',4,1),(1,'f',1,8,'8/f',4,1),
            (1,'taken',1,8,'8/taken',4,1);
        CREATE TRIGGER deny_save BEFORE UPDATE ON media WHEN old.id='c'
        BEGIN SELECT RAISE(ABORT,'synthetic'); END;",
    )
    .await;
    for name in ["a", "b", "c", "d", "e", "f"] {
        fs::write(f.root().join("8").join(name), b"old").unwrap();
    }
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let lines = seen.clone();
    let taken = f.root().join("8/taken");
    let report = verify_media(
        &f.db,
        f.root(),
        1,
        Default::default(),
        move |row, _, file| {
            let id = row.key.id.clone();
            if id == "taken" {
                // The disk refuses the save: the name is no longer free.
                fs::write(&taken, b"new").unwrap();
            }
            let new = LOG.with(|log| log.take());
            lines.lock().unwrap().push((id.clone(), new));
            let (bytes, state): (&[u8], _) = match id.as_str() {
                "a" | "taken" => (b"good", Fetch::Complete),
                "b" => (b"x", Fetch::Complete),
                "c" => (b"good", Fetch::Complete),
                "d" => (b"", Fetch::Failed),
                _ => (b"", Fetch::Unavailable),
            };
            file.write_all(bytes).unwrap();
            state
        },
    )
    .await
    .unwrap();
    assert_eq!((report.redownloaded, report.failed), (1, 6));
    let line = |level: &str, text: &str| {
        vec![format!(
            "{level} - telegram_archive.telegram_backup - {text}"
        )]
    };
    // Each entry holds the lines of the row before it.
    let expected = [
        ("taken", vec![]),
        (
            "a",
            line(
                "ERROR",
                "Error re-downloading media for message: I/O error (AlreadyExists)",
            ),
        ),
        ("b", vec![]),
        (
            "c",
            line("WARNING", "Failed to re-download media for message"),
        ),
        (
            "d",
            line(
                "ERROR",
                "Error re-downloading media for message: media database operation failed",
            ),
        ),
        ("e", vec![]),
        ("f", vec![]),
    ];
    let expected = expected.map(|(id, lines)| (id.to_owned(), lines));
    assert_eq!(*seen.lock().unwrap(), expected);
}
