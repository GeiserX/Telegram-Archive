// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::tests::{archive, unexpected, write};
use std::fs;
use ta_telegram::{
    PeerId,
    tl::{Deserializable, Serializable},
};

#[cfg(unix)]
mod refused;

fn document(id: i64, mime: &str, size: i64) -> e::Document {
    t::Document {
        id,
        access_hash: 0,
        file_reference: vec![1],
        date: 0,
        mime_type: mime.into(),
        size,
        thumbs: None,
        video_thumbs: None,
        dc_id: 2,
        attributes: vec![
            t::DocumentAttributeCustomEmoji {
                free: true,
                text_color: true,
                alt: "🙂".repeat(70),
                stickerset: e::InputStickerSet::Empty,
            }
            .into(),
            t::DocumentAttributeImageSize { w: 100, h: 90 }.into(),
            t::DocumentAttributeImageSize { w: -1, h: 90 }.into(),
        ],
    }
    .into()
}

async fn fixture(
    ids: impl IntoIterator<Item = i64>,
) -> (Database, sqlx::SqlitePool, tempfile::TempDir) {
    let (db, pool) = archive().await;
    let mut tx = pool.begin().await.unwrap();
    note(&mut tx, ids).await.unwrap();
    tx.commit().await.unwrap();
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("_emoji")).unwrap();
    (db, pool, root)
}

#[tokio::test]
async fn note_in_parent_transaction_preserves_terminal_state_and_deduplicates() {
    let mut raw = vec![0; 8];
    raw.extend(1_i32.to_bytes());
    raw.extend(e::Peer::from(PeerId::user(7).unwrap()).to_bytes());
    raw.extend(1_i32.to_bytes());
    raw.extend("a🙂".to_string().to_bytes());
    let mut m = t::Message::from_bytes(&raw).unwrap();
    m.entities = Some(vec![
        t::MessageEntityCustomEmoji {
            offset: 1,
            length: 2,
            document_id: i64::MAX,
        }
        .into(),
    ]);
    let entities = json!(spans(&m.into()));
    assert_eq!(
        entities,
        json!([{"offset":1,"length":2,"type":"custom_emoji","document_id":i64::MAX}])
    );
    let (db, pool, _) = fixture([-1, 0, 9, 9]).await;
    sqlx::query("UPDATE custom_emoji SET attempts=3,skip_reason='failed',first_seen='2000-01-01'")
        .execute(&pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    note(&mut tx, [12]).await.unwrap();
    tx.rollback().await.unwrap();
    let ids = ta_messages::custom_emoji_ids_from_entities(&entities)
        .into_iter()
        .chain(ta_messages::custom_emoji_reaction_id("custom_9"));
    match &db {
        Database::Sqlite(p) => {
            let mut tx = p.begin().await.unwrap();
            note(&mut tx, ids).await.unwrap();
            tx.commit().await.unwrap();
        }
        Database::Postgres(p) => {
            let mut tx = p.begin().await.unwrap();
            note(&mut tx, ids).await.unwrap();
            tx.commit().await.unwrap();
        }
    }
    let ids: Vec<i64> =
        sqlx::query_scalar("SELECT document_id FROM custom_emoji ORDER BY document_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(ids, [9, i64::MAX]);
    assert_eq!(sqlx::query_scalar::<_,i64>("SELECT count(*) FROM custom_emoji WHERE attempts=3 AND skip_reason='failed' AND first_seen='2000-01-01'")
        .fetch_one(&pool).await.unwrap(),1);
}

#[tokio::test]
async fn stores_supported_files_preserves_present_and_classifies_skips() {
    let (db, pool, root) = fixture(1..=6).await;
    let dir = root.path().join("_emoji");
    fs::write(dir.join("2.tgs"), b"original").unwrap();
    let report = fetch(&db,root.path(),Pass::Backup,async |ids| {
        assert_eq!(ids,[1,2,3,4,5,6]);
        Ok(vec![
            document(3,"video/webm",4),document(2,"application/x-tgsticker",3),
            document(1,"IMAGE/WEBP",3),document(4,"image/png",5),
            document(5,"image/webp",524289),document(99,"image/webp",4),
            t::DocumentEmpty { id:6 }.into(),
        ])
    },async |req,path| {
        assert_eq!(req.max_bytes,524288);
        assert_eq!(req.dc,Some(2));
        assert!(matches!(&req.location,e::InputFileLocation::InputDocumentFileLocation(d) if matches!(d.id,1|3)));
        write(req,path).await
    }).await.unwrap();
    assert_eq!(
        report,
        Counts {
            asked: 6,
            saved: 2,
            present: 1,
            unsupported: 1,
            oversize: 1,
            ..Default::default()
        }
    );
    assert_eq!(fs::read(dir.join("2.tgs")).unwrap(), b"original");
    assert_eq!(fs::read(dir.join("3.webm")).unwrap(), b"test");
    let rows: Vec<(i64, Option<String>, Option<String>, i32)> = sqlx::query_as(
        "SELECT document_id,file_name,skip_reason,attempts FROM custom_emoji ORDER BY document_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        [
            (1, Some("1.webp".into()), None, 0),
            (2, Some("2.tgs".into()), None, 0),
            (3, Some("3.webm".into()), None, 0),
            (4, None, Some("unsupported".into()), 0),
            (5, None, Some("oversize".into()), 0),
            (6, None, None, 1),
        ]
    );
    let alt: String = sqlx::query_scalar("SELECT alt FROM custom_emoji WHERE document_id=1
        AND width=100 AND height=90 AND mime_type='image/webp' AND text_color=1 AND downloaded=1 AND download_date IS NOT NULL")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(alt, "🙂".repeat(64));
}

#[tokio::test]
async fn listener_skips_invisible_root_backup_and_retries_then_limits_to_oldest_hundred() {
    let (db, pool, root) = fixture(1..=104).await;
    let empty = tempfile::tempdir().unwrap();
    fetch(
        &db,
        empty.path(),
        Pass::Backup,
        async |_| panic!(),
        unexpected,
    )
    .await
    .unwrap();
    assert_eq!(fs::read_dir(empty.path()).unwrap().count(), 0);
    sqlx::raw_sql(
        "INSERT OR REPLACE INTO metadata(key,value) VALUES('backup_in_progress','1');
        UPDATE custom_emoji SET attempts=1 WHERE document_id=1;
        UPDATE custom_emoji SET downloaded=1 WHERE document_id=2;
        UPDATE custom_emoji SET first_seen='2000-01-01' WHERE document_id=104;",
    )
    .execute(&pool)
    .await
    .unwrap();
    fetch(
        &db,
        root.path(),
        Pass::Listener,
        async |_| panic!(),
        unexpected,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE metadata SET value='0' WHERE key='backup_in_progress'")
        .execute(&pool)
        .await
        .unwrap();
    let report = fetch(
        &db,
        root.path(),
        Pass::Listener,
        async |ids| {
            assert_eq!(ids.len(), 100);
            assert_eq!(ids[0], 104);
            assert_eq!(ids[1], 3);
            Ok(vec![])
        },
        unexpected,
    )
    .await
    .unwrap();
    assert_eq!(
        report,
        Counts {
            asked: 100,
            deferred: 2,
            ..Default::default()
        }
    );
    assert_eq!(
        sqlx::query_scalar::<_, i32>("SELECT attempts FROM custom_emoji WHERE document_id=1")
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn attempts_cap_and_replays_never_touch_terminal_rows() {
    let (db, pool, root) = fixture([1, 2, 3]).await;
    for attempt in 1..=3 {
        let r = fetch(&db,root.path(),Pass::Backup,async |_| Ok(vec![
            document(1,"image/webp",5),document(2,"video/webm",2)
        ]),async |req,path| {
            if matches!(&req.location,e::InputFileLocation::InputDocumentFileLocation(d) if d.id==2) {
                fs::write(path,[])?;
                Ok(FileOutcome::Saved { bytes:0 })
            } else { write(req,path).await }
        }).await.unwrap();
        assert_eq!(
            (r.failed, r.unavailable),
            if attempt == 3 { (2, 1) } else { (0, 0) }
        );
    }
    assert_eq!(fs::read_dir(root.path().join("_emoji")).unwrap().count(), 0);
    fetch(
        &db,
        root.path(),
        Pass::Backup,
        async |_| panic!(),
        unexpected,
    )
    .await
    .unwrap();
    let rows: Vec<(i32, String)> =
        sqlx::query_as("SELECT attempts,skip_reason FROM custom_emoji ORDER BY document_id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        rows,
        [
            (3, "failed".into()),
            (3, "failed".into()),
            (3, "unavailable".into())
        ]
    );
}

#[tokio::test]
async fn request_flood_excludes_batch_and_file_flood_defers_current_and_rest() {
    let (db, pool, root) = fixture(1..=501).await;
    let start = tokio::time::Instant::now();
    let report = fetch(
        &db,
        root.path(),
        Pass::Backup,
        async |ids| {
            if ids[0] == 1 {
                Err(Error::Disconnected)
            } else {
                Err(Error::Flood {
                    seconds: 0,
                    premium: true,
                })
            }
        },
        unexpected,
    )
    .await
    .unwrap();
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert_eq!(
        report,
        Counts {
            asked: 100,
            deferred: 401,
            flood: Some(1),
            ..Default::default()
        }
    );
    let r = fetch(
        &db,
        root.path(),
        Pass::Backup,
        async |_| Ok(vec![document(2, "image/webp", 3)]),
        async |_, path| {
            fs::write(path, b"partial")?;
            Err(Error::Flood {
                seconds: 120,
                premium: false,
            })
        },
    )
    .await
    .unwrap();
    assert_eq!(
        r,
        Counts {
            asked: 100,
            deferred: 500,
            flood: Some(120),
            ..Default::default()
        }
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT sum(attempts) FROM custom_emoji")
            .fetch_one(&pool)
            .await
            .unwrap(),
        101
    );
    assert_eq!(fs::read_dir(root.path().join("_emoji")).unwrap().count(), 0);
}

#[tokio::test]
async fn concurrent_winner_and_incomplete_existing_file_are_never_overwritten() {
    let (db, pool, root) = fixture([1, 2]).await;
    let dir = root.path().join("_emoji");
    fs::write(dir.join("2.webp"), b"x").unwrap();
    let r = fetch(
        &db,
        root.path(),
        Pass::Backup,
        async |_| {
            Ok(vec![
                document(1, "image/webp", 4),
                document(2, "image/webp", 4),
            ])
        },
        async |req, path| {
            fs::write(dir.join("1.webp"), b"winner")?;
            write(req, path).await
        },
    )
    .await
    .unwrap();
    assert_eq!(r.present, 1);
    assert_eq!(fs::read(dir.join("1.webp")).unwrap(), b"winner");
    assert_eq!(fs::read(dir.join("2.webp")).unwrap(), b"x");
    assert_eq!(
        sqlx::query_scalar::<_, i32>(
            "SELECT attempts FROM custom_emoji WHERE document_id=2 AND downloaded=0"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
}

#[tokio::test]
async fn backup_stops_after_five_full_batches() {
    let (db, pool, root) = fixture(1..=501).await;
    let r = fetch(
        &db,
        root.path(),
        Pass::Backup,
        async |ids| {
            assert_eq!(ids.len(), 100);
            Ok(vec![])
        },
        unexpected,
    )
    .await
    .unwrap();
    assert_eq!(
        r,
        Counts {
            asked: 500,
            deferred: 1,
            ..Default::default()
        }
    );
    let untouched: Vec<i64> =
        sqlx::query_scalar("SELECT document_id FROM custom_emoji WHERE attempts=0")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(untouched, [501]);
}

#[tokio::test]
async fn timeout_drops_staged_bytes_and_charges_once() {
    let (db, pool, root) = fixture([1]).await;
    let dir = root.path().join("_emoji");
    // Pause only while the file future is pending. SQLx needs the runtime
    // clock running while it waits on its SQLite worker.
    struct Resume;
    impl Drop for Resume {
        fn drop(&mut self) {
            tokio::time::resume();
        }
    }
    let counts = fetch(
        &db,
        root.path(),
        Pass::Backup,
        async |_| Ok(vec![document(1, "image/webp", 4)]),
        async |_, path| {
            fs::write(path, b"test")?;
            tokio::time::pause();
            let _resume = Resume;
            std::future::pending().await
        },
    )
    .await
    .unwrap();
    assert_eq!(counts.failed, 0);
    assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
    assert_eq!(
        sqlx::query_scalar::<_, i32>("SELECT attempts FROM custom_emoji WHERE downloaded=0")
            .fetch_one(&pool)
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn download_date_keeps_six_fractional_digits() {
    let (db, pool, root) = fixture([1]).await;
    let at = chrono::DateTime::from_timestamp(1_735_689_600, 123_456_789)
        .unwrap()
        .naive_utc();
    let _clock = ta_clock::fix(at.and_utc());
    let report = fetch(
        &db,
        root.path(),
        Pass::Backup,
        async |_| Ok(vec![document(1, "image/webp", 3)]),
        async |req, path| write(req, path).await,
    )
    .await;
    assert_eq!(report.unwrap().saved, 1);
    // 9.x writes exactly six digits, and SQLite compares the text.
    let stored: String = sqlx::query_scalar("SELECT download_date FROM custom_emoji")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, "2025-01-01 00:00:00.123456");
}

/// custom_emoji.py: what stops a pass, a request or a file.
#[tokio::test]
async fn a_failed_custom_emoji_is_in_the_log() {
    const START: &str = "WARNING - telegram_archive.custom_emoji - ";
    let (db, _pool, root) = fixture([1]).await;
    let log = ta_say::capture();
    let refused = async |_: Vec<i64>| Err(ta_telegram::Error::Disconnected);
    fetch(&db, root.path(), Pass::Backup, refused, unexpected)
        .await
        .unwrap();
    let lines = log.take();
    let start = format!("{START}Could not ask for custom emoji (");
    assert!(
        lines.len() == 1 && lines[0].starts_with(&start),
        "{lines:?}"
    );

    let one = async |_: Vec<i64>| Ok(vec![document(1, "image/webp", 5)]);
    async fn failed(_: Download, _: PathBuf) -> Rpc<FileOutcome> {
        Err(ta_telegram::Error::Disconnected)
    }
    fetch(&db, root.path(), Pass::Backup, one, failed)
        .await
        .unwrap();
    let lines = log.take();
    let start = format!("{START}Could not download a custom emoji (");
    assert!(
        lines.len() == 1 && lines[0].starts_with(&start),
        "{lines:?}"
    );

    log_stop("database error");
    let stopped = "Custom emoji fetch stopped (database error); the rest wait for the next run";
    assert_eq!(log.take(), [format!("{START}{stopped}")]);
}
