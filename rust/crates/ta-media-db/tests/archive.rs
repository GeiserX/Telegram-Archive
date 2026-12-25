use sqlx::SqlitePool;
use std::{fs, io::Write, path::Path};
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
        Self::on(db).await
    }

    async fn on(db: Database) -> Self {
        db.migrate().await.unwrap();
        let f = Self {
            db,
            root: tempdir().unwrap(),
        };
        f.sql("INSERT INTO accounts(id) VALUES (2);
            INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
                (1,7,'a','group',0),(2,7,'b','group',0),(1,8,'c','group',0);
            INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES
                (1,7,1,CURRENT_TIMESTAMP,0,0),(2,7,1,CURRENT_TIMESTAMP,0,0),(1,8,1,CURRENT_TIMESTAMP,0,0);").await;
        fs::create_dir(f.root().join("7")).unwrap();
        fs::create_dir(f.root().join("_shared")).unwrap();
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
        match &self.db {
            Database::Sqlite(pool) => {
                sqlx::raw_sql(sql).execute(pool).await.unwrap();
            }
            Database::Postgres(pool) => {
                sqlx::raw_sql(sql).execute(pool).await.unwrap();
            }
        }
    }
    async fn path_of(&self, sql: &'static str) -> String {
        match &self.db {
            Database::Sqlite(pool) => sqlx::query_scalar(sql).fetch_one(pool).await.unwrap(),
            Database::Postgres(pool) => sqlx::query_scalar(sql).fetch_one(pool).await.unwrap(),
        }
    }
    async fn count(&self, sql: &'static str) -> i64 {
        match &self.db {
            Database::Sqlite(pool) => sqlx::query_scalar(sql).fetch_one(pool).await.unwrap(),
            Database::Postgres(pool) => sqlx::query_scalar(sql).fetch_one(pool).await.unwrap(),
        }
    }
    async fn check(&self, repair: bool) -> Report {
        check_media(
            &self.db,
            self.root(),
            CheckOptions {
                repair,
                chat_id: Some(7),
            },
        )
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn dry_run_and_repair_page_across_accounts_and_preserve_metadata() {
    paged_repair(&Fixture::new().await).await;
}

async fn paged_repair(f: &Fixture) {
    f.sql("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < 499)
        INSERT INTO media(account_id,id,chat_id,type,downloaded) SELECT 1,'a'||i,7,'geo',1 FROM n;
        INSERT INTO media(account_id,id,chat_id,type,downloaded,file_path,download_attempts,download_date) VALUES
          (1,'z',7,'video',1,'7/lost',5,CURRENT_TIMESTAMP),
          (2,'z',7,'document',0,'7/back',5,CURRENT_TIMESTAMP),
          (2,'zz',7,'document',1,'absent/unknown',1,NULL),
          (1,'skip',8,'photo',1,'7/out-of-scope',1,NULL),
          (1,'pending',7,'photo',0,NULL,1,NULL);").await;
    fs::write(f.root().join("7/back"), b"ok").unwrap();
    let report = f.check(false).await;
    assert_eq!(
        (
            report.checked,
            report.placeholders,
            report.recoverable,
            report.refetch,
            report.not_provable
        ),
        (501, 499, 1, 1, 1)
    );
    assert_eq!(report.exit_code(false), 1);
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media WHERE id='z' AND downloaded=1")
            .await,
        1
    );
    let report = f.check(true).await;
    assert_eq!(
        (report.refetch, report.recovered, report.exit_code(true)),
        (1, 1, 0)
    );
    assert_eq!(
        f.count(
            "SELECT COUNT(*) FROM media WHERE account_id=1 AND id='z' AND downloaded=0
        AND download_attempts=0 AND download_date IS NULL AND file_path='7/lost'"
        )
        .await,
        1
    );
    assert_eq!(
        f.count(
            "SELECT COUNT(*) FROM media WHERE account_id=2 AND id='z' AND downloaded=1
        AND download_attempts=5 AND download_date IS NOT NULL"
        )
        .await,
        1
    );
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media WHERE id IN ('zz','skip') AND downloaded=1")
            .await,
        2
    );
}

#[tokio::test]
async fn repair_counts_failures_and_only_fills_missing_dimensions() {
    let f = Fixture::new().await;
    fs::write(
        f.root().join("7/p.jpg"),
        b"\xff\xd8\xff\xc0\x00\x07\x08\x00\x03\x00\x04\xff\xda",
    )
    .unwrap();
    let mut cut = vec![0; 128 * 1024];
    cut[4..8].copy_from_slice(b"ftyp");
    fs::write(f.root().join("7/video.mp4"), &cut).unwrap();
    f.sql(
        "INSERT INTO media(id,chat_id,type,downloaded,file_path,width) VALUES
        ('a',7,'document',1,'7/missing',NULL),('b',7,'photo',1,'7/p.jpg',NULL),
        ('c',7,'photo',1,'7/p.jpg',8),('d',7,'video',1,'7/video.mp4',NULL);
        CREATE TRIGGER reject_update BEFORE UPDATE ON media WHEN old.id='a'
        BEGIN SELECT RAISE(ABORT,'synthetic'); END;",
    )
    .await;
    let report = f.check(true).await;
    assert_eq!(
        (
            report.refetch_failed,
            report.dimensions_filled,
            report.truncated,
            report.refetch
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(report.exit_code(true), 1);
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media WHERE width=4 AND height=3")
            .await,
        1
    );
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media WHERE width=8 AND height IS NULL")
            .await,
        1
    );
    assert_eq!(fs::read(f.root().join("7/video.mp4")).unwrap(), cut);
}

#[tokio::test]
async fn saved_hash_recovers_across_accounts_but_dedup_is_current_and_scoped() {
    let f = Fixture::new().await;
    let copy = f.root().join("7/saved");
    fs::write(&copy, b"same bytes").unwrap();
    let hash = compute_file_hash(&copy).unwrap();
    sqlx::query("INSERT INTO media_versions(account_id,chat_id,message_id,media_id,file_path,content_hash,downloaded,date,captured_at)
        VALUES (2,7,1,'old','7/saved',$1,1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP)").bind(&hash).execute(f.pool()).await.unwrap();
    sqlx::query(
        "INSERT INTO media(account_id,id,chat_id,file_path,file_name,content_hash,downloaded)
        VALUES (1,'a',7,'7/missing','missing',$1,1),(2,'a',7,'7/pending','other',$1,0)",
    )
    .bind(&hash)
    .execute(f.pool())
    .await
    .unwrap();
    assert_eq!(f.check(false).await.restorable, 1);
    assert!(!f.root().join("7/missing").exists());
    assert_eq!(f.check(true).await.restored, 1);
    assert_eq!(fs::read(f.root().join("7/missing")).unwrap(), b"same bytes");
    let blob = f.root().join("_shared/other");
    fs::copy(&copy, &blob).unwrap();
    assert!(
        find_media_by_content_hash(&f.db, 2, &hash)
            .await
            .unwrap()
            .is_none()
    );
    f.sql("UPDATE media SET downloaded=1 WHERE account_id=2")
        .await;
    assert_eq!(
        deduplicate_shared_file(&f.db, f.root(), 1, &hash)
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        deduplicate_shared_file(&f.db, f.root(), 2, &hash)
            .await
            .unwrap(),
        Some(blob.clone())
    );
    fs::write(blob, b"different").unwrap();
    assert_eq!(
        deduplicate_shared_file(&f.db, f.root(), 2, &hash)
            .await
            .unwrap(),
        None
    );
}

/// The repaired row's path. The repair joins with the platform separator,
/// as 9.14.2's os.path.join does, so Windows stores `7\sample.jpg`.
fn repaired_path() -> String {
    Path::new("7/sample.jpg.22.1234")
        .with_file_name("sample.jpg")
        .to_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn extension_repair_retries_failed_repoint_and_honors_marker() {
    let f = Fixture::new().await;
    fs::write(f.root().join("7/sample.jpg.22.1234"), b"photo").unwrap();
    f.sql("INSERT INTO media(account_id,id,chat_id,file_path,file_name,downloaded) VALUES
        (1,'x',7,'7/sample.jpg.22.1234','sample.jpg',1),(2,'x',7,'7/different','different',1);
        CREATE TRIGGER reject_update BEFORE UPDATE ON media BEGIN SELECT RAISE(ABORT,'synthetic'); END;").await;
    let report = repair_media_extensions(&f.db, f.root()).await.unwrap();
    assert_eq!(report.deferred, 1);
    assert!(!report.marker_written);
    assert_eq!(fs::read(f.root().join("7/sample.jpg")).unwrap(), b"photo");
    f.sql("DROP TRIGGER reject_update").await;
    let report = repair_media_extensions(&f.db, f.root()).await.unwrap();
    assert!(report.marker_written);
    assert_eq!(report.repaired, 1);
    assert_eq!(
        f.path_of("SELECT file_path FROM media WHERE account_id=1")
            .await,
        repaired_path()
    );
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media WHERE file_path='7/different' AND account_id=2")
            .await,
        1
    );
    assert!(
        repair_media_extensions(&f.db, f.root())
            .await
            .unwrap()
            .already_complete
    );
}

// A repoint that changes no row leaves the database on the old name after
// the file moved. The pass defers and writes no marker, so a later run
// repoints the row, as Python's deferred repoint does.
#[tokio::test]
async fn extension_repair_defers_a_repoint_that_changes_no_row() {
    let f = Fixture::new().await;
    fs::write(f.root().join("7/sample.jpg.22.1234"), b"photo").unwrap();
    f.sql(
        "INSERT INTO media(account_id,id,chat_id,file_path,file_name,downloaded) VALUES
        (1,'x',7,'7/sample.jpg.22.1234','sample.jpg',1);
        CREATE TRIGGER ignore_update BEFORE UPDATE ON media BEGIN SELECT RAISE(IGNORE); END;",
    )
    .await;
    let report = repair_media_extensions(&f.db, f.root()).await.unwrap();
    assert_eq!((report.deferred, report.repaired), (1, 0));
    assert!(!report.marker_written);
    assert_eq!(fs::read(f.root().join("7/sample.jpg")).unwrap(), b"photo");
    f.sql("DROP TRIGGER ignore_update").await;
    let report = repair_media_extensions(&f.db, f.root()).await.unwrap();
    assert!(report.marker_written);
    assert_eq!(
        f.path_of("SELECT file_path FROM media WHERE account_id=1")
            .await,
        repaired_path()
    );
}

#[tokio::test]
async fn invisible_root_skips_sql_and_read_failure_defers_marker() {
    let f = Fixture::new().await;
    f.sql("DROP TABLE media").await;
    let empty = tempdir().unwrap();
    let report = check_media(&f.db, empty.path(), CheckOptions::default())
        .await
        .unwrap();
    assert_eq!(report.media_root_not_visible, 1);
    assert_eq!(report.exit_code(false), 1);
    assert!(
        check_media(&f.db, f.root(), CheckOptions::default())
            .await
            .is_err()
    );
    let report = repair_media_extensions(&f.db, f.root()).await.unwrap();
    assert_eq!(report.deferred, 1);
    assert!(!report.marker_written);
}

#[tokio::test]
async fn verification_replaces_only_after_success_and_restores_on_sql_failure() {
    let f = Fixture::new().await;
    f.sql("INSERT INTO media(account_id,id,message_id,chat_id,file_path,file_size,downloaded,download_attempts) VALUES
        (1,'ok',1,7,'7/ok',4,1,2),(1,'reject',1,7,'7/reject',4,1,2),
        (1,'short',1,7,'7/short',4,1,2),(1,'missing',1,7,'7/lost',4,1,5),
        (2,'missing',1,7,'7/lost',4,1,5),(1,'gone',1,7,'7/gone',4,1,5),
        (1,'skipped',1,8,'7/skipped',4,1,5),(1,'tolerance',1,7,'7/within',100,1,5);
        CREATE TRIGGER deny_save BEFORE UPDATE ON media WHEN old.id='reject'
        BEGIN SELECT RAISE(ABORT,'synthetic'); END;").await;
    for name in ["7/ok", "7/reject", "7/short"] {
        fs::write(f.root().join(name), b"old").unwrap();
    }
    fs::write(f.root().join("7/within"), [0; 99]).unwrap();
    let report = verify_media(&f.db, f.root(), 1, [8].into(), |row, id, file| {
        assert_eq!((row.key.account_id, id), (1, 1));
        match row.key.id.as_str() {
            "ok" | "reject" => {
                file.write_all(b"good").unwrap();
                Fetch::Complete
            }
            "short" => {
                file.write_all(b"x").unwrap();
                Fetch::Complete
            }
            "gone" => Fetch::Unavailable,
            "missing" => Fetch::Failed,
            _ => panic!("unexpected fetch"),
        }
    })
    .await
    .unwrap();
    assert_eq!(
        (
            report.checked,
            report.redownloaded,
            report.failed,
            report.refetch
        ),
        (7, 1, 4, 1)
    );
    assert_eq!(fs::read(f.root().join("7/ok")).unwrap(), b"good");
    assert_eq!(fs::read(f.root().join("7/short")).unwrap(), b"old");
    // With file identity the failed save restores the original. Without
    // it (Windows) ownership cannot be proved: the replacement stays and
    // the original is kept as the backup.
    let backup = f.root().join("7/reject.verify-bak");
    if cfg!(unix) {
        assert_eq!(fs::read(f.root().join("7/reject")).unwrap(), b"old");
        assert!(!backup.exists());
    } else {
        assert_eq!(fs::read(f.root().join("7/reject")).unwrap(), b"good");
        assert_eq!(fs::read(&backup).unwrap(), b"old");
    }
    assert_eq!(f.count("SELECT COUNT(*) FROM media WHERE id='ok' AND content_hash IS NOT NULL AND download_date IS NOT NULL").await,1);
    assert_eq!(f.count("SELECT COUNT(*) FROM media WHERE id='missing' AND account_id=1 AND downloaded=0 AND file_path IS NULL AND download_attempts=0").await,1);
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media WHERE downloaded=0")
            .await,
        1
    );
}

#[cfg(unix)]
#[tokio::test]
async fn verification_repairs_locally_first_and_keeps_link_paths_on_failure() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new().await;
    f.sql(
        "INSERT INTO media(id,message_id,chat_id,file_path,file_name,file_size,downloaded) VALUES
        ('link',1,7,'7/link','link',4,1),('foreign',1,7,'7/external','external',4,1),
        ('local',1,7,'7/123456789012.jpg','123456789012.jpg',4,1),
        ('filled',1,7,'7/filled','filled',4,1);",
    )
    .await;
    symlink("../_shared/lost", f.root().join("7/link")).unwrap();
    symlink("../_shared/ab/reused", f.root().join("7/filled")).unwrap();
    symlink("../outside", f.root().join("7/external")).unwrap();
    fs::write(f.root().join("_shared/123456789012.jpg"), b"copy").unwrap();
    let report = verify_media(
        &f.db,
        f.root(),
        1,
        Default::default(),
        |row, _, file| match row.key.id.as_str() {
            "link" => Fetch::Failed,
            "filled" => {
                file.write_all(b"full").unwrap();
                Fetch::Complete
            }
            _ => panic!("unexpected fetch"),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        (
            report.restored,
            report.skipped_symlinks,
            report.broken_links,
            report.refetch,
            report.redownloaded
        ),
        (1, 1, 2, 1, 1)
    );
    assert_eq!(
        f.count(
            "SELECT COUNT(*) FROM media WHERE id='link' AND downloaded=0 AND file_path='7/link'"
        )
        .await,
        1
    );
    assert!(f.root().join("7/link").is_symlink());
    assert!(f.root().join("7/filled").is_symlink());
    assert_eq!(
        fs::read(f.root().join("_shared/ab/reused")).unwrap(),
        b"full"
    );
    assert_eq!(
        fs::read(f.root().join("7/123456789012.jpg")).unwrap(),
        b"copy"
    );
}

#[tokio::test]
async fn skip_cleanup_is_gated_transactional_and_keeps_another_accounts_absolute_path() {
    let f = Fixture::new().await;
    f.sql("INSERT INTO media(account_id,id,chat_id,file_path,downloaded) VALUES
        (1,'same',7,'7/common',1),(1,'unique',7,'7/unique',1),
        (1,'direct',7,'_shared/kept',1),(1,'escape',7,'../untouched',1);
        INSERT INTO media_versions(account_id,chat_id,message_id,media_id,file_path,downloaded,date,captured_at)
        VALUES (1,7,1,'older','7/old',1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
        INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at) VALUES
        (1,'older','queued',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),(1,'same','queued',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),
        (2,'same','queued',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
        CREATE TRIGGER deny_delete BEFORE DELETE ON media BEGIN SELECT RAISE(ABORT,'synthetic'); END;").await;
    for path in ["7/unique", "7/common", "7/old", "_shared/kept"] {
        fs::write(f.root().join(path), b"data").unwrap();
    }
    sqlx::query(
        "INSERT INTO media(account_id,id,chat_id,file_path,downloaded) VALUES (2,'same',7,$1,0)",
    )
    .bind(f.root().join("7/common").to_str().unwrap())
    .execute(f.pool())
    .await
    .unwrap();
    let mut policy = CleanupPolicy {
        skip_media_chat_ids: ta_config::Config::from_map([("SKIP_MEDIA_CHAT_IDS", "7")])
            .unwrap()
            .account(1)
            .unwrap()
            .exact_media_skips(&[7]),
        ..Default::default()
    };
    assert_eq!(
        cleanup_skipped_chat(&f.db, f.root(), 1, 7, &policy)
            .await
            .unwrap(),
        CleanupReport::default()
    );
    policy.skip_media_delete_existing = true;
    assert!(
        cleanup_skipped_chat(&f.db, f.root(), 1, 7, &policy)
            .await
            .is_err()
    );
    assert_eq!(f.count("SELECT COUNT(*) FROM media_transcripts").await, 3);
    assert_eq!(f.count("SELECT COUNT(*) FROM media_versions").await, 1);
    assert!(f.root().join("7/unique").exists());
    f.sql("DROP TRIGGER deny_delete").await;
    let report = cleanup_skipped_chat(&f.db, f.root(), 1, 7, &policy)
        .await
        .unwrap();
    assert_eq!(
        (
            report.deleted_records,
            report.deleted_versions,
            report.deleted_files,
            report.freed_bytes
        ),
        (4, 1, 2, 8)
    );
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media_transcripts WHERE account_id=2")
            .await,
        1
    );
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media_transcripts WHERE account_id=1")
            .await,
        0
    );
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media WHERE account_id=2")
            .await,
        1
    );
    assert!(f.root().join("7/common").exists());
    assert!(f.root().join("_shared/kept").exists());
    assert!(!f.root().join("7/old").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn youtube_cleanup_keeps_saved_hash_name_and_untracked_link_references() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new().await;
    f.sql(r#"UPDATE messages SET raw_data='{"webpage":{"display_url":"M.YouTube.com./watch"}}' WHERE account_id=1 AND chat_id=7;
        UPDATE messages SET raw_data='{"webpage":{"url":"https://notyoutube.com/"}}' WHERE chat_id=8;
        INSERT INTO media(account_id,id,chat_id,message_id,type,mime_type,downloaded) VALUES
        (1,'thumbnail',7,1,'webpage',NULL,1),(1,'other',8,1,'webpage','video/mp4',1),
        (2,'orphan',7,1,'webpage','video/mp4',1);
        INSERT INTO media_versions(account_id,chat_id,message_id,media_id,file_name,downloaded,date,captured_at)
        VALUES (2,7,1,'old','byname',1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);"#).await;
    for name in ["byname", "byhash", "orphan", "remove"] {
        let target = f.root().join("_shared").join(name);
        fs::write(&target, name).unwrap();
        let hash = compute_file_hash(&target).unwrap();
        symlink(format!("../_shared/{name}"), f.root().join("7").join(name)).unwrap();
        sqlx::query("INSERT INTO media(account_id,id,chat_id,message_id,type,mime_type,downloaded,file_name,file_path,content_hash)
            VALUES(1,$1,7,1,'webpage','video/mp4',1,$1,$2,$3)").bind(name).bind(format!("7/{name}")).bind(&hash).execute(f.pool()).await.unwrap();
        if name == "byhash" {
            sqlx::query("UPDATE media_versions SET content_hash=$1")
                .bind(hash)
                .execute(f.pool())
                .await
                .unwrap();
        }
    }
    symlink("../_shared/orphan", f.root().join("7/alias")).unwrap();
    let mut policy = CleanupPolicy {
        download_youtube_videos: true,
        youtube_videos_delete_existing: true,
        ..Default::default()
    };
    assert_eq!(
        cleanup_youtube_videos(&f.db, f.root(), 1, &policy)
            .await
            .unwrap(),
        CleanupReport::default()
    );
    policy.download_youtube_videos = false;
    let report = cleanup_youtube_videos(&f.db, f.root(), 1, &policy)
        .await
        .unwrap();
    assert_eq!(
        (
            report.deleted_records,
            report.deleted_symlinks,
            report.deleted_blobs,
            report.kept
        ),
        (4, 4, 1, 3)
    );
    assert!(f.root().join("_shared/byhash").is_file());
    assert!(f.root().join("_shared/byname").is_file());
    assert!(f.root().join("7/alias").is_file());
    assert!(!f.root().join("_shared/remove").exists());
    assert_eq!(f.count("SELECT COUNT(*) FROM media").await, 3);
}

#[tokio::test]
async fn reference_query_failure_preserves_files_after_committed_delete() {
    let f = Fixture::new().await;
    f.sql(
        r#"UPDATE messages SET raw_data='{"webpage":{"url":"https://youtu.be/abc"}}';
        INSERT INTO media(account_id,id,chat_id,message_id,type,mime_type,file_path,downloaded)
            VALUES (1,'video',7,1,'webpage','video/mp4','7/keep',1);
        DROP TABLE media_versions;"#,
    )
    .await;
    fs::write(f.root().join("7/keep"), b"keep").unwrap();
    let policy = CleanupPolicy {
        youtube_videos_delete_existing: true,
        ..Default::default()
    };
    let report = cleanup_youtube_videos(&f.db, f.root(), 1, &policy)
        .await
        .unwrap();
    assert_eq!(
        (report.deleted_records, report.failed, report.kept),
        (1, 1, 1)
    );
    assert_eq!(fs::read(f.root().join("7/keep")).unwrap(), b"keep");
}

#[tokio::test]
async fn concurrent_repoint_survives_scan_and_single_row_repair_is_scoped() {
    let f = Fixture::new().await;
    f.sql(
        "INSERT INTO media(account_id,id,chat_id,file_path,downloaded) VALUES
        (1,'first',7,'7/missing',1),(1,'second',7,'7/gone',1),(2,'second',7,'7/other',1);
        CREATE TRIGGER repoint AFTER UPDATE ON media WHEN old.id='first'
        BEGIN UPDATE media SET file_path='7/current' WHERE account_id=1 AND id='second'; END;",
    )
    .await;
    fs::write(f.root().join("7/current"), b"new").unwrap();
    let report = f.check(true).await;
    assert_eq!(report.refetch, 2);
    let key = MediaKey {
        account_id: 1,
        id: "second".into(),
    };
    assert_eq!(
        repair_media_row(&f.db, f.root(), &key, true).await.unwrap(),
        Some(RepairOutcome::Present)
    );
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media WHERE downloaded=1 AND file_path='7/current'")
            .await,
        1
    );
    fs::remove_file(f.root().join("7/current")).unwrap();
    assert_eq!(
        repair_media_row(&f.db, f.root(), &key, false)
            .await
            .unwrap(),
        Some(RepairOutcome::Missing)
    );
    assert_eq!(
        repair_media_row(&f.db, f.root(), &key, true).await.unwrap(),
        Some(RepairOutcome::Refetch)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn shared_migration_preserves_alias_links_and_honors_completion() {
    let f = Fixture::new().await;
    let flat = f.root().join("_shared/item");
    fs::write(&flat, b"payload").unwrap();
    let link = f.root().join("7/alias");
    std::os::unix::fs::symlink("../_shared/item", &link).unwrap();
    let report = migrate_shared_media(f.root()).await.unwrap();
    assert_eq!(report.migrated, 1);
    assert!(report.marker_written);
    assert!(!flat.exists());
    assert!(fs::read_link(&link).unwrap().is_relative());
    assert_eq!(fs::read(&link).unwrap(), b"payload");
    assert!(
        migrate_shared_media(f.root())
            .await
            .unwrap()
            .already_complete
    );
}

#[tokio::test]
#[ignore = "requires the private PostgreSQL cluster from rust/ci/integration.sh"]
async fn postgres_paged_repair_and_scoped_cleanup() {
    let socket = std::env::var("TA_MEDIA_TEST_SOCKET").unwrap();
    assert!(Path::new(&socket).join("media-fixture").is_file());
    let db = Database::connect(&format!(
        "postgresql+asyncpg:///media_test?host={socket}&user=fixture"
    ))
    .await
    .unwrap();
    let Database::Postgres(pool) = &db else {
        unreachable!()
    };
    assert!(
        sqlx::query_scalar::<_, bool>(
            "SELECT NOT EXISTS(SELECT 1 FROM pg_tables WHERE schemaname='public')"
        )
        .fetch_one(pool)
        .await
        .unwrap()
    );
    let f = Fixture::on(db).await;
    paged_repair(&f).await;
    f.sql("INSERT INTO media(account_id,id,chat_id,message_id,type,file_path,downloaded) VALUES
        (1,'shared',7,1,'document','7/back',1),(1,'only',7,1,'document','7/remove',1);
        INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at) VALUES
        (1,'z','queued',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),(2,'z','queued',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
        CREATE FUNCTION hold_media() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN RAISE EXCEPTION 'synthetic failure'; END $$;
        CREATE TRIGGER hold BEFORE DELETE ON media FOR EACH ROW EXECUTE FUNCTION hold_media();").await;
    fs::write(f.root().join("7/remove"), b"gone").unwrap();
    let policy = CleanupPolicy {
        skip_media_chat_ids: ta_config::Config::from_map([("SKIP_MEDIA_CHAT_IDS", "7")])
            .unwrap()
            .account(1)
            .unwrap()
            .exact_media_skips(&[7]),
        skip_media_delete_existing: true,
        ..Default::default()
    };
    assert!(
        cleanup_skipped_chat(&f.db, f.root(), 1, 7, &policy)
            .await
            .is_err()
    );
    assert_eq!(f.count("SELECT COUNT(*) FROM media_transcripts").await, 2);
    assert_eq!(fs::read(f.root().join("7/remove")).unwrap(), b"gone");
    f.sql("DROP TRIGGER hold ON media").await;
    let report = cleanup_skipped_chat(&f.db, f.root(), 1, 7, &policy)
        .await
        .unwrap();
    assert_eq!(report.deleted_records, 503);
    assert_eq!(report.deleted_files, 1);
    assert!(!f.root().join("7/remove").exists());
    assert_eq!(fs::read(f.root().join("7/back")).unwrap(), b"ok");
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media_transcripts WHERE account_id=1")
            .await,
        0
    );
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media_transcripts WHERE account_id=2")
            .await,
        1
    );
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media WHERE account_id=2 AND id='z' AND downloaded=1")
            .await,
        1
    );
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media WHERE account_id=1 AND chat_id=8")
            .await,
        1
    );
    f.db.close().await;
}
