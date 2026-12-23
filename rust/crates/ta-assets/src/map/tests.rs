// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::{collections::VecDeque, sync::Mutex};

type Chunk = Rpc<(i32, Vec<u8>)>;
struct Fake(Mutex<VecDeque<(i32, Chunk)>>);

impl Source for Fake {
    async fn dc(&self) -> Rpc<i32> {
        Err(Error::Disconnected)
    }
    async fn chunk(&self, dc: i32, loc: &t::InputWebFileGeoPointLocation, offset: i32) -> Chunk {
        let (expected, answer) = self
            .0
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected request");
        assert_eq!((dc, offset, loc.access_hash), (4, expected, 11));
        assert!(matches!(&loc.geo_point,e::InputGeoPoint::Point(g) if g.accuracy_radius.is_none()));
        answer
    }
}

fn location() -> Location {
    Location {
        chat: 7,
        id: 1,
        kind: "geo",
        point: Some(t::GeoPoint {
            lat: 1e-5,
            long: 2.5,
            access_hash: 11,
            accuracy_radius: Some(5),
        }),
    }
}

#[tokio::test(start_paused = true)]
async fn listener_retries_short_wait_once_defers_long_wait_then_reuses_image() {
    let flood = |seconds| {
        Err(Error::Flood {
            seconds,
            premium: false,
        })
    };
    let mut full = vec![0; 512 * 1024];
    full[..3].copy_from_slice(b"\xff\xd8\xff");
    let size = full.len() as i32 + 1;
    let fake = Fake(Mutex::new(VecDeque::from([
        (0, flood(61)),
        (0, flood(2)),
        (0, Ok((size, full))),
        (size - 1, Ok((size, vec![1]))),
    ])));
    let root = tempfile::tempdir().unwrap();
    let mut maps = Previews::listener();
    let loc = location();
    assert!(matches!(
        maps.picture(Some(&fake), root.path(), &loc, 60).await,
        Outcome::Deferred
    ));
    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(matches!(
        maps.picture(Some(&fake), root.path(), &loc, 60).await,
        Outcome::Deferred
    ));
    tokio::time::advance(Duration::from_secs(1)).await;
    let start = Instant::now();
    for _ in 0..2 {
        let Outcome::Saved(image) = maps.picture(Some(&fake), root.path(), &loc, 60).await else {
            panic!()
        };
        assert_eq!(image.name, "map_206a66029fdcb66a.jpg");
        assert_eq!(image.size, i64::from(size));
    }
    assert!(start.elapsed() >= Duration::from_secs(2));
    assert!(fake.0.lock().unwrap().is_empty());
}

/// The saved picture, named below `root` as `picture` reports it.
async fn recorded(root: &Path, files: &Path) -> PathBuf {
    let name = "map_206a66029fdcb66a.jpg";
    fs::create_dir_all(files.join("7")).unwrap();
    fs::write(files.join("7").join(name), b"\xff\xd8\xff\x00").unwrap();
    let source: Option<&Fake> = None;
    let Outcome::Saved(image) = Previews::history()
        .picture(source, root, &location(), 60)
        .await
    else {
        panic!()
    };
    assert_eq!(image.name, name);
    image.path
}

// 9.14.2 names a picture os.path.join(MEDIA_PATH, chat, stem), with
// MEDIA_PATH as configured (listener.py:1216-1220, map_preview.py:229).
// On Windows the resolved form is `\\?\C:\...` with long names.
#[tokio::test]
async fn a_picture_is_named_below_the_media_folder_as_configured() {
    let root = tempfile::tempdir().unwrap();
    let path = recorded(root.path(), root.path()).await;
    assert_eq!(path, root.path().join("7").join("map_206a66029fdcb66a.jpg"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_linked_media_folder_keeps_its_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    fs::create_dir(&real).unwrap();
    let media = dir.path().join("media");
    std::os::unix::fs::symlink(&real, &media).unwrap();
    let path = recorded(&media, &real).await;
    assert_eq!(path, media.join("7").join("map_206a66029fdcb66a.jpg"));
}

#[tokio::test]
async fn rejects_non_images_and_inconsistent_lengths() {
    let fake = Fake(Mutex::new(VecDeque::from([
        (0, Ok((4, b"html".to_vec()))),
        (0, Ok((4, b"\xff\xd8\xff".to_vec()))),
        (3, Ok((5, vec![0, 1]))),
        (0, Ok((MAX as i32, vec![0]))),
    ])));
    let root = tempfile::tempdir().unwrap();
    let mut maps = Previews::history();
    for _ in 0..3 {
        assert!(matches!(
            maps.picture(Some(&fake), root.path(), &location(), 60)
                .await,
            Outcome::Deferred
        ));
    }
    assert!(fake.0.lock().unwrap().is_empty());
    assert_eq!(fs::read_dir(root.path().join("7")).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn rejects_redirected_chat_directory() {
    let fake = Fake(Mutex::default());
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("7")).unwrap();
    let mut maps = Previews::listener();
    assert!(matches!(
        maps.picture(Some(&fake), root.path(), &location(), 60)
            .await,
        Outcome::Deferred
    ));
    assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
}

#[test]
fn coordinates_are_spelled_as_python_repr_spells_them() {
    // Python 3: repr(float), checked against CPython.
    for (bits, python) in [
        (0x3eb2000000000000_u64, "1.0728836059570312e-06"),
        (0x3f80050000000000, "0.007822036743164062"),
        (0x3f800b0000000000, "0.007833480834960938"),
        (0x3ee4f8b588e368f1, "1e-05"),
        (0x4004000000000000, "2.5"),
        (0x4066800000000000, "180.0"),
        (0xc040ef34d6a161e5, "-33.8688"),
        (0x3f1a36e2eb1c432d, "0.0001"),
        (0x3fb999999999999a, "0.1"),
        (0x8000000000000000, "-0.0"),
        (0x0000000000000001, "5e-324"),
        (0x419d6f3454800000, "123456789.125"),
    ] {
        assert_eq!(coordinate(f64::from_bits(bits)), python, "{bits:#x}");
    }
    // The cache key Python wrote for a point on such a tie.
    let point = t::GeoPoint {
        lat: f64::from_bits(0x3eb2000000000000),
        long: 2.5,
        access_hash: 11,
        accuracy_radius: None,
    };
    assert_eq!(stem(&point), "map_a91cd5d3bc227335");
}

// Opens an edit of the message while its preview downloads, and keeps it
// open until the test commits it.
#[cfg(unix)]
struct Editing {
    pool: sqlx::PgPool,
    edit: Mutex<Option<sqlx::Transaction<'static, sqlx::Postgres>>>,
}

#[cfg(unix)]
impl Source for Editing {
    async fn dc(&self) -> Rpc<i32> {
        Err(Error::Disconnected)
    }
    async fn chunk(&self, _: i32, _: &t::InputWebFileGeoPointLocation, _: i32) -> Chunk {
        let mut tx = self.pool.begin().await.unwrap();
        sqlx::query("UPDATE messages SET raw_data='{}' WHERE account_id=1 AND chat_id=7 AND id=1")
            .execute(&mut *tx)
            .await
            .unwrap();
        *self.edit.lock().unwrap() = Some(tx);
        Ok((3, b"\xff\xd8\xff".to_vec()))
    }
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires local initdb and pg_ctl"]
async fn postgres_does_not_publish_a_preview_over_a_concurrent_edit() {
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
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let data = root.join("data");
    let initdb = Command::new("initdb")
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
    assert!(initdb.status.success());
    assert!(
        Command::new("pg_ctl")
            .arg("-D")
            .arg(&data)
            .arg("-l")
            .arg(root.join("server.log"))
            .arg("-o")
            .arg(format!("-c listen_addresses='' -k '{}'", root.display()))
            .args(["-w", "start"])
            .status()
            .unwrap()
            .success()
    );
    let _cluster = Cluster(dir);
    let db = Database::connect(&format!(
        "postgresql://synthetic@localhost/postgres?host={}&sslmode=disable",
        root.display()
    ))
    .await
    .unwrap();
    let Database::Postgres(pool) = &db else {
        unreachable!()
    };
    for sql in [
        include_str!("../../../ta-db/sql/postgresql_core.sql"),
        include_str!("../../../ta-db/sql/postgresql_history.sql"),
        include_str!("../../../ta-db/sql/indexes.sql"),
        r#"INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
            VALUES (1,7,'c','private',1);
        INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned,raw_data)
            VALUES (1,7,1,CURRENT_TIMESTAMP,0,0,'{"geo":{"lat":1e-05,"long":2.5}}');"#,
    ] {
        sqlx::raw_sql(sql).execute(pool).await.unwrap();
    }
    let mut cfg = ta_config::Config::from_map([("DOWNLOAD_MEDIA", "true")]).unwrap();
    cfg.media_path = root.join("media");
    fs::create_dir(&cfg.media_path).unwrap();
    let scope = cfg.for_account(1).unwrap();
    let source = Editing {
        pool: pool.clone(),
        edit: Mutex::default(),
    };
    let mut maps = Previews::listener();
    let capture = maps.capture(&db, 1, &scope, Some(&source), location());
    tokio::pin!(capture);
    // Commit the edit only once the publish itself waits on the message's
    // row lock. Finishing first means the race under test never happened.
    let locked = async {
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pg_stat_activity
                 WHERE wait_event_type='Lock' AND query LIKE '%FOR UPDATE OF m%')",
            )
            .fetch_one(pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
        }
    };
    tokio::select! {
        biased;
        _ = &mut capture => panic!("the capture finished before its publish met the row lock"),
        found = tokio::time::timeout(std::time::Duration::from_secs(60), locked) => {
            found.expect("the publish never waited on the row lock")
        }
    }
    let edit = source.edit.lock().unwrap().take().unwrap();
    edit.commit().await.unwrap();
    let published = capture.await.unwrap();
    assert_eq!(published, None);
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media")
        .fetch_one(pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
}

/// map_preview.py:204-256, telegram_backup.py and listener.py: why a map
/// picture is not there. A pause is one line, not one for each picture.
#[tokio::test(start_paused = true)]
async fn a_missing_map_picture_is_in_the_log() {
    let flood = || {
        Err(Error::Flood {
            seconds: 61,
            premium: false,
        })
    };
    let root = tempfile::tempdir().unwrap();
    let fake = Fake(Mutex::new(VecDeque::from([
        (0, Err(Error::Invalid("reply"))),
        (0, Ok((4, b"html".to_vec()))),
        (0, flood()),
        (0, flood()),
    ])));
    let log = ta_say::capture();
    let mut history = Previews::history();
    let mut listener = Previews::listener();
    for maps in [&mut history, &mut listener] {
        // The history run meets the first two answers and its pause.
        let turns = if matches!(maps.mode, Mode::History { .. }) {
            5
        } else {
            3
        };
        for _ in 0..turns {
            let _ = maps
                .picture(Some(&fake), root.path(), &location(), 60)
                .await;
        }
    }
    let mut lines = log.take();
    let fetch = lines.remove(0);
    let start = "WARNING - telegram_archive.map_preview - Could not fetch a map picture (";
    assert!(fetch.starts_with(start), "{fetch}");
    assert_eq!(
        lines,
        [
            "WARNING - telegram_archive.map_preview - Telegram answered a map picture request with no JPEG or PNG",
            "WARNING - telegram_archive.telegram_backup - Map pictures paused for this run after a FloodWait of 61s; a later run or backfill-details fetches the rest",
            "WARNING - telegram_archive.listener - Map pictures paused for 61s after a FloodWait; backfill-details fetches the rest",
        ]
    );
    assert!(fake.0.lock().unwrap().is_empty());
    // The chat's folder is a file.
    fs::remove_dir_all(root.path().join("7")).unwrap();
    fs::write(root.path().join("7"), b"").unwrap();
    let _ = Previews::history()
        .picture(Some(&fake), root.path(), &location(), 60)
        .await;
    let lines = log.take();
    let start = "WARNING - telegram_archive.map_preview - Could not store a map picture (";
    assert!(lines.len() == 1 && lines[0].starts_with(start), "{lines:?}");
    let name = root.path().file_name().unwrap().to_str().unwrap();
    assert!(!lines[0].contains(name), "{lines:?}");
}
