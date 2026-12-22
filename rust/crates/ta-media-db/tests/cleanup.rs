//! Cleanup under a hidden root or an unrelated filesystem failure.
use sqlx::SqlitePool;
use std::{fs, path::Path};
use ta_db::Database;
#[cfg(unix)]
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
            r#"INSERT INTO accounts(id) VALUES (2);
            INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
                (1,7,'a','group',0),(2,7,'b','group',0);
            INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned,raw_data) VALUES
                (1,7,1,CURRENT_TIMESTAMP,0,0,'{"webpage":{"url":"https://youtu.be/abc"}}'),
                (2,7,1,CURRENT_TIMESTAMP,0,0,NULL);"#,
        )
        .await;
        for dir in ["7", "8", "_shared"] {
            fs::create_dir(f.root().join(dir)).unwrap();
        }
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
    async fn count(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(self.pool())
            .await
            .unwrap()
    }
}

fn skip_policy() -> CleanupPolicy {
    CleanupPolicy {
        skip_media_chat_ids: ta_config::Config::from_map([("SKIP_MEDIA_CHAT_IDS", "7")])
            .unwrap()
            .account(1)
            .unwrap()
            .exact_media_skips(&[7]),
        skip_media_delete_existing: true,
        ..Default::default()
    }
}

fn youtube_policy() -> CleanupPolicy {
    CleanupPolicy {
        youtube_videos_delete_existing: true,
        ..Default::default()
    }
}

// A row of another account whose directory fails with ENOTDIR (works as
// root too, unlike a 000-mode directory) keeps only same-named candidates.
// Windows reports a path through a file as not found, so the fixture has no
// unresolvable reference there.
#[cfg(unix)]
#[tokio::test]
async fn unresolvable_reference_keeps_only_same_named_candidates() {
    let f = Fixture::new().await;
    f.sql(
        "INSERT INTO media(account_id,id,chat_id,file_path,downloaded) VALUES
        (1,'a',7,'7/a.jpg',1),(1,'b',7,'7/b.jpg',1),(1,'c',7,'7/c.jpg',1),
        (2,'odd',7,'blocker/x/a.jpg',0),(2,'c',7,'7/c.jpg',1);",
    )
    .await;
    fs::write(f.root().join("blocker"), b"file, not a directory").unwrap();
    for name in ["a.jpg", "b.jpg", "c.jpg"] {
        fs::write(f.root().join("7").join(name), b"data").unwrap();
    }
    let report = cleanup_skipped_chat(&f.db, f.root(), 1, 7, &skip_policy())
        .await
        .unwrap();
    assert_eq!(
        (
            report.deleted_records,
            report.deleted_files,
            report.freed_bytes,
            report.kept,
            report.failed
        ),
        (3, 1, 4, 2, 0)
    );
    assert!(f.root().join("7/a.jpg").is_file());
    assert!(!f.root().join("7/b.jpg").exists());
    assert!(f.root().join("7/c.jpg").is_file());
    assert_eq!(
        f.count("SELECT COUNT(*) FROM media WHERE account_id=2")
            .await,
        2
    );
}

#[cfg(unix)]
async fn youtube_row(f: &Fixture, name: &str) {
    let blob = f.root().join("_shared").join(name);
    fs::write(&blob, name).unwrap();
    std::os::unix::fs::symlink(format!("../_shared/{name}"), f.root().join("7").join(name))
        .unwrap();
    sqlx::query(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,mime_type,downloaded,file_name,file_path,content_hash)
         VALUES(1,$1,7,1,'webpage','video/mp4',1,$1,$2,$3)",
    )
    .bind(name)
    .bind(format!("7/{name}"))
    .bind(compute_file_hash(&blob).unwrap())
    .execute(f.pool())
    .await
    .unwrap();
}

// A self-loop link anywhere no longer stops blob reclamation, and a link
// that resolves still keeps the blob it names.
#[cfg(unix)]
#[tokio::test]
async fn self_loop_link_does_not_keep_unrelated_blobs() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new().await;
    youtube_row(&f, "remove").await;
    youtube_row(&f, "held").await;
    symlink("loop", f.root().join("8/loop")).unwrap();
    symlink("../_shared/held", f.root().join("8/alias")).unwrap();
    assert!(f.root().join("8/loop").canonicalize().is_err());
    let report = cleanup_youtube_videos(&f.db, f.root(), 1, &youtube_policy())
        .await
        .unwrap();
    assert_eq!(
        (
            report.deleted_records,
            report.deleted_symlinks,
            report.deleted_blobs,
            report.kept,
            report.failed
        ),
        (2, 2, 1, 1, 0)
    );
    assert!(!f.root().join("_shared/remove").exists());
    assert_eq!(fs::read(f.root().join("_shared/held")).unwrap(), b"held");
    assert!(f.root().join("8/loop").symlink_metadata().is_ok());
}

// A hidden root rolls the deletion back, so a later run with the volume
// back still finds and removes the files.
#[tokio::test]
async fn hidden_root_keeps_rows_until_the_volume_returns() {
    let f = Fixture::new().await;
    f.sql(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,mime_type,file_path,downloaded) VALUES
        (1,'gone',7,1,'document',NULL,'7/gone',1),(1,'video',7,1,'webpage','video/mp4','7/video',1);
        INSERT INTO media_versions(account_id,chat_id,message_id,media_id,file_path,downloaded,date,captured_at)
        VALUES (1,7,1,'older','7/old',1,CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);
        INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at) VALUES
        (1,'gone','queued',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP),(1,'video','queued',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP);",
    )
    .await;
    for name in ["gone", "video", "old"] {
        fs::write(f.root().join("7").join(name), b"data").unwrap();
    }
    let missing = f.root().join("unmounted");
    let empty = tempdir().unwrap();
    for root in [missing.as_path(), empty.path()] {
        let hidden = CleanupReport {
            failed: 1,
            ..Default::default()
        };
        assert_eq!(
            cleanup_youtube_videos(&f.db, root, 1, &youtube_policy())
                .await
                .unwrap(),
            hidden
        );
        assert_eq!(
            cleanup_skipped_chat(&f.db, root, 1, 7, &skip_policy())
                .await
                .unwrap(),
            hidden
        );
        assert_eq!(f.count("SELECT COUNT(*) FROM media").await, 2);
        assert_eq!(f.count("SELECT COUNT(*) FROM media_versions").await, 1);
        assert_eq!(f.count("SELECT COUNT(*) FROM media_transcripts").await, 2);
    }
    let report = cleanup_skipped_chat(&f.db, f.root(), 1, 7, &skip_policy())
        .await
        .unwrap();
    assert_eq!(
        (
            report.deleted_records,
            report.deleted_versions,
            report.deleted_files,
            report.failed
        ),
        (2, 1, 3, 0)
    );
    // The emptied chat folder is removed as well.
    assert!(!f.root().join("7").exists());
}

// Rows that name no file do not depend on the root and still go.
#[tokio::test]
async fn hidden_root_still_deletes_rows_without_files() {
    let f = Fixture::new().await;
    f.sql("INSERT INTO media(account_id,id,chat_id,downloaded) VALUES (1,'pending',7,0);")
        .await;
    let empty = tempdir().unwrap();
    let report = cleanup_skipped_chat(&f.db, empty.path(), 1, 7, &skip_policy())
        .await
        .unwrap();
    assert_eq!((report.deleted_records, report.failed), (1, 0));
    assert_eq!(f.count("SELECT COUNT(*) FROM media").await, 0);
}

// Two digests can share a bucket and a basename. The download publisher
// then keeps the second blob under a disambiguated name. Cleanup selects
// the blob by content, so it reclaims that one and keeps the other.
#[cfg(unix)]
#[tokio::test]
async fn youtube_cleanup_reclaims_a_disambiguated_shared_blob() {
    use ta_media::layout::kept_beside_name;
    let f = Fixture::new().await;
    let digest = |bytes: &[u8]| {
        let path = f.root().join("probe");
        fs::write(&path, bytes).unwrap();
        compute_file_hash(&path).unwrap()
    };
    let first = digest(b"first");
    let (second, bytes) = (0..)
        .map(|i| format!("second {i}").into_bytes())
        .map(|b| (digest(&b), b))
        .find(|(hash, _)| hash[..2] == first[..2])
        .unwrap();
    fs::remove_file(f.root().join("probe")).unwrap();
    let bucket = f.root().join("_shared").join(&first[..2]);
    fs::create_dir(&bucket).unwrap();
    fs::write(bucket.join("clip.mp4"), b"first").unwrap();
    let alternate = kept_beside_name("clip.mp4", &second).unwrap();
    fs::write(bucket.join(&alternate), &bytes).unwrap();
    std::os::unix::fs::symlink(
        format!("../_shared/{}/{alternate}", &first[..2]),
        f.root().join("7/clip.mp4"),
    )
    .unwrap();
    sqlx::query(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,mime_type,downloaded,file_name,file_path,content_hash)
         VALUES(1,'clip',7,1,'webpage','video/mp4',1,'clip.mp4','7/clip.mp4',$1)",
    )
    .bind(&second)
    .execute(f.pool())
    .await
    .unwrap();
    let report = cleanup_youtube_videos(&f.db, f.root(), 1, &youtube_policy())
        .await
        .unwrap();
    assert_eq!(
        (report.deleted_records, report.deleted_blobs, report.failed),
        (1, 1, 0)
    );
    assert!(!bucket.join(&alternate).exists());
    assert_eq!(fs::read(bucket.join("clip.mp4")).unwrap(), b"first");
}

// A deleted row can keep its name and hash with no path (verify marks a
// missing file that way). Another account's hashless row that names the
// same file still refers to the blob by its logical name, even when the
// blob sits under a disambiguated name. Cleanup keeps it.
#[cfg(unix)]
#[tokio::test]
async fn youtube_cleanup_keeps_a_disambiguated_blob_named_by_another_row() {
    use ta_media::layout::kept_beside_name;
    let f = Fixture::new().await;
    let digest = |bytes: &[u8]| {
        let path = f.root().join("probe");
        fs::write(&path, bytes).unwrap();
        compute_file_hash(&path).unwrap()
    };
    let first = digest(b"first");
    let (second, bytes) = (0..)
        .map(|i| format!("second {i}").into_bytes())
        .map(|b| (digest(&b), b))
        .find(|(hash, _)| hash[..2] == first[..2])
        .unwrap();
    fs::remove_file(f.root().join("probe")).unwrap();
    let bucket = f.root().join("_shared").join(&first[..2]);
    fs::create_dir(&bucket).unwrap();
    fs::write(bucket.join("clip.mp4"), b"first").unwrap();
    let alternate = kept_beside_name("clip.mp4", &second).unwrap();
    fs::write(bucket.join(&alternate), &bytes).unwrap();
    sqlx::query(
        "INSERT INTO media(account_id,id,chat_id,message_id,type,mime_type,downloaded,file_name,file_path,content_hash)
         VALUES(1,'clip',7,1,'webpage','video/mp4',0,'clip.mp4',NULL,$1),
               (2,'other',7,1,'video','video/mp4',0,'clip.mp4',NULL,NULL)",
    )
    .bind(&second)
    .execute(f.pool())
    .await
    .unwrap();
    let report = cleanup_youtube_videos(&f.db, f.root(), 1, &youtube_policy())
        .await
        .unwrap();
    assert_eq!(
        (
            report.deleted_records,
            report.deleted_blobs,
            report.kept,
            report.failed
        ),
        (1, 0, 1, 0)
    );
    assert_eq!(fs::read(bucket.join(&alternate)).unwrap(), bytes);
    assert_eq!(fs::read(bucket.join("clip.mp4")).unwrap(), b"first");
}

// Two deleted rows can name one disambiguated blob: one by its logical
// name, one by its suffixed name. Both names stay candidates whatever the
// order of the rows, so a hashless row of another account that names
// `clip.mp4` keeps the blob.
#[cfg(unix)]
#[tokio::test]
async fn youtube_cleanup_keeps_every_name_two_deleted_rows_give_one_blob() {
    use ta_media::layout::kept_beside_name;
    for alternate_last in [false, true] {
        let f = Fixture::new().await;
        let digest = |bytes: &[u8]| {
            let path = f.root().join("probe");
            fs::write(&path, bytes).unwrap();
            compute_file_hash(&path).unwrap()
        };
        let first = digest(b"first");
        let (second, bytes) = (0..)
            .map(|i| format!("second {i}").into_bytes())
            .map(|b| (digest(&b), b))
            .find(|(hash, _)| hash[..2] == first[..2])
            .unwrap();
        fs::remove_file(f.root().join("probe")).unwrap();
        let bucket = f.root().join("_shared").join(&first[..2]);
        fs::create_dir(&bucket).unwrap();
        fs::write(bucket.join("clip.mp4"), b"first").unwrap();
        let alternate = kept_beside_name("clip.mp4", &second).unwrap();
        fs::write(bucket.join(&alternate), &bytes).unwrap();
        let mut names = ["clip.mp4".to_owned(), alternate.clone()];
        if !alternate_last {
            names.reverse();
        }
        for (id, name) in ["a", "b"].into_iter().zip(&names) {
            sqlx::query(
                "INSERT INTO media(account_id,id,chat_id,message_id,type,mime_type,downloaded,file_name,file_path,content_hash)
                 VALUES(1,$1,7,1,'webpage','video/mp4',0,$2,NULL,$3)",
            )
            .bind(id)
            .bind(name)
            .bind(&second)
            .execute(f.pool())
            .await
            .unwrap();
        }
        f.sql(
            "INSERT INTO media(account_id,id,chat_id,message_id,type,mime_type,downloaded,file_name,file_path,content_hash)
             VALUES(2,'other',7,1,'video','video/mp4',0,'clip.mp4',NULL,NULL)",
        )
        .await;
        let report = cleanup_youtube_videos(&f.db, f.root(), 1, &youtube_policy())
            .await
            .unwrap();
        assert_eq!(
            (
                report.deleted_records,
                report.deleted_blobs,
                report.kept,
                report.failed
            ),
            (2, 0, 1, 0),
            "alternate_last={alternate_last}"
        );
        assert_eq!(fs::read(bucket.join(&alternate)).unwrap(), bytes);
        assert_eq!(fs::read(bucket.join("clip.mp4")).unwrap(), b"first");
    }
}

// A chat folder linked to another disk, as the backup and the listener write
// it: delete-existing removes its file as it removes one in the media folder,
// unless a row of another account still names it. The link itself stays.
#[cfg(unix)]
#[tokio::test]
async fn delete_existing_prunes_a_file_in_a_linked_chat_folder() {
    for named_by_other_account in [false, true] {
        let f = Fixture::new().await;
        let disk = tempdir().unwrap();
        fs::remove_dir(f.root().join("7")).unwrap();
        std::os::unix::fs::symlink(disk.path(), f.root().join("7")).unwrap();
        fs::write(disk.path().join("1_x.bin"), b"data").unwrap();
        f.sql(
            "INSERT INTO media(account_id,id,chat_id,message_id,type,file_path,downloaded)
             VALUES (1,'m',7,1,'document','7/1_x.bin',1);",
        )
        .await;
        if named_by_other_account {
            f.sql(
                "INSERT INTO media(account_id,id,chat_id,message_id,type,file_path,downloaded)
                 VALUES (2,'m',7,1,'document','7/1_x.bin',1);",
            )
            .await;
        }
        let report = cleanup_skipped_chat(&f.db, f.root(), 1, 7, &skip_policy())
            .await
            .unwrap();
        let case = format!("named by another account: {named_by_other_account}");
        assert_eq!(
            f.count("SELECT COUNT(*) FROM media WHERE account_id=1")
                .await,
            0,
            "{case}"
        );
        assert_eq!(
            disk.path().join("1_x.bin").exists(),
            named_by_other_account,
            "{case}"
        );
        assert_eq!(
            (report.deleted_files, report.kept, report.failed),
            (
                usize::from(!named_by_other_account),
                usize::from(named_by_other_account),
                0
            ),
            "{case}"
        );
        assert!(
            f.root().join("7").symlink_metadata().unwrap().is_symlink(),
            "{case}"
        );
    }
}
