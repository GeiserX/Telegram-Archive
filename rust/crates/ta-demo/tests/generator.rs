use std::{fs, path::Path, process::Command};

use anyhow::Result;
use flate2::read::GzDecoder;
use ring::digest::{SHA256, digest};
use serde_json::Value;
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
use tempfile::tempdir;

fn generator(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_generate-dummy-db"));
    cmd.current_dir(dir);
    cmd
}

#[test]
fn parsing_precedes_changes() -> Result<()> {
    let temp = tempdir()?;
    for flag in ["-h", "--help"] {
        let output = generator(temp.path()).arg(flag).output()?;
        assert!(output.status.success());
        assert!(String::from_utf8(output.stdout)?.contains("--data-dir"));
    }
    for arg in ["--data-dir", "--unsupported", "unexpected"] {
        let output = generator(temp.path()).arg(arg).output()?;
        assert_eq!(output.status.code(), Some(2));
        assert!(!output.stderr.is_empty());
    }
    assert_eq!(temp.path().read_dir()?.count(), 0);
    Ok(())
}

async fn open(dir: &Path) -> Result<SqliteConnection> {
    let opts = SqliteConnectOptions::new()
        .filename(dir.join("telegram_backup.db"))
        .read_only(true);
    Ok(SqliteConnection::connect_with(&opts).await?)
}

async fn count(db: &mut SqliteConnection, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db).await.unwrap()
}

#[tokio::test]
async fn standalone_archive_without_ffmpeg() -> Result<()> {
    let temp = tempdir()?;
    let backup = temp.path().join("demo-data/backups");
    fs::create_dir_all(backup.join("media/_demo"))?;
    fs::write(backup.join("media/_demo/keep"), "old")?;
    fs::write(backup.join("keep"), "old")?;
    let output = generator(temp.path())
        .arg("--force")
        .env("PATH", "")
        .env("DATABASE_URL", "invalid")
        .output()?;
    assert!(output.status.success(), "{:?}", output);
    assert_eq!(
        String::from_utf8(output.stdout)?.trim(),
        "Demo archive ready: 16 account-chat pairs, 409 messages, 49 media rows"
    );
    assert!(backup.join("keep").exists());
    assert_eq!(fs::read(backup.join("media/_demo/keep"))?, b"old");
    let mut db = open(&backup).await?;
    let db = &mut db;
    assert_eq!(
        sqlx::query_scalar::<_, String>("PRAGMA integrity_check")
            .fetch_one(&mut *db)
            .await?,
        "ok"
    );
    for name in ta_db::OPTIONAL_INDEXES {
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='index' AND name=$1)",
        )
        .bind(name)
        .fetch_one(&mut *db)
        .await?;
        assert!(present, "missing demo index {name}");
    }
    let checks = [
        ("SELECT count(*) FROM pragma_foreign_key_check", 0),
        ("SELECT count(*) FROM alembic_version WHERE version_num='044'", 1),
        ("SELECT EXISTS(SELECT 1 FROM messages_fts WHERE messages_fts MATCH 'trail')", 1),
        ("SELECT count(DISTINCT ref) FROM chats WHERE length(ref)=22", 16),
        ("SELECT count(DISTINCT ref) FROM chat_folders WHERE length(ref)=22", 2),
        ("SELECT count(*) FROM sync_status", 16),
        ("SELECT count(*) FROM sync_status WHERE message_count=45 AND last_message_id=337", 1),
        ("SELECT count(*) FROM messages WHERE is_deleted=1 AND deleted_at IS NOT NULL", 3),
        ("SELECT count(*) FROM messages WHERE is_pinned=1", 3),
        ("SELECT count(*) FROM messages WHERE json_extract(raw_data,'$.grouped_id') IS NOT NULL", 4),
        ("SELECT count(*) FROM messages WHERE json_extract(raw_data,'$.poll.results.total_voters') IN (2,3,11)", 3),
        ("SELECT count(*) FROM message_snapshots", 3),
        ("SELECT count(*) FROM message_snapshots WHERE json_extract(payload,'$.closed')=1
          AND json_extract(payload,'$.results.total_voters')=14 AND source='sync'
          AND datetime(observed_at)=datetime((SELECT value FROM metadata WHERE key='last_backup_time'),'+105 minutes')", 1),
        ("SELECT count(*) FROM messages WHERE json_extract(raw_data,'$.geo_live.period')=900
          AND datetime(json_extract(raw_data,'$.geo_live.at'))=datetime(date,'+14 minutes')
          AND datetime(json_extract(raw_data,'$.geo_live.earlier[0].at'))=datetime(date,'+2 minutes')", 1),
        ("SELECT count(*) FROM messages WHERE json_extract(raw_data,'$.venue.provider')='foursquare'", 1),
        ("SELECT count(*) FROM message_versions", 8),
        ("SELECT count(*) FROM media_versions", 1),
        ("SELECT count(*) FROM reactions WHERE removed_at IS NOT NULL", 5),
        ("SELECT count(*) FROM reaction_history", 81),
        ("SELECT count(*) FROM forum_topics", 5),
        ("SELECT count(*) FROM chat_folder_members", 10),
        ("SELECT count(*) FROM avatar_history", 14),
        ("SELECT count(*) FROM custom_emoji WHERE downloaded=1", 2),
        ("SELECT count(*) FROM custom_emoji WHERE file_name LIKE '%.tgs' AND width=512 AND height=512", 1),
        ("SELECT count(*) FROM custom_emoji WHERE file_name LIKE '%.webp' AND width=100 AND height=100", 1),
        ("SELECT count(*) FROM custom_emoji WHERE downloaded=0 AND width IS NULL AND height IS NULL", 1),
        ("SELECT count(*) FROM viewer_accounts WHERE is_active=1 AND json_array_length(allowed_chat_refs)=3", 1),
        ("SELECT count(*) FROM viewer_tokens WHERE is_revoked=1 AND use_count=5", 1),
        ("SELECT count(*) FROM viewer_audit_log", 7),
        ("SELECT count(*) FROM media WHERE downloaded=1", 36),
        ("SELECT count(*) FROM media WHERE skip_reason IN ('oversize','filtered')", 2),
        ("SELECT count(*) FROM media_transcripts", 0),
        ("SELECT json_extract(value,'$.media_files') FROM metadata WHERE key='cached_stats'", 36),
    ];
    for (sql, expected) in checks {
        assert_eq!(count(db, sql).await, expected, "{sql}");
    }
    check_files(db, &backup, 35).await?;
    Ok(())
}

// #1009: the demo runs no backup and no listener, so it must not say Live.
// A listener heartbeat stamped a year ahead made the viewer show
// "Live" for a year. The demo keeps a past backup time instead.
#[tokio::test]
async fn demo_claims_no_running_listener() -> Result<()> {
    let temp = tempdir()?;
    let started = chrono::Utc::now();
    let output = generator(temp.path())
        .env("PATH", "")
        .env("DATABASE_URL", "invalid")
        .output()?;
    assert!(output.status.success(), "{:?}", output);
    let finished = chrono::Utc::now();
    let mut db = open(&temp.path().join("demo-data/backups")).await?;
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM metadata ORDER BY key")
            .fetch_all(&mut db)
            .await?;
    let at = |value: &str| {
        chrono::DateTime::parse_from_rfc3339(value)
            .map(|d| d.to_utc())
            .or_else(|_| value.parse::<chrono::NaiveDateTime>().map(|d| d.and_utc()))
            .unwrap_or_else(|_| panic!("not a time: {value}"))
    };
    for (key, value) in &rows {
        if key.starts_with("listener_heartbeat") {
            assert!(
                at(value) <= finished,
                "{key} is ahead of the generation: {value}"
            );
        }
    }
    let listener: Vec<_> = rows
        .iter()
        .filter(|(k, _)| k.starts_with("listener_"))
        .collect();
    assert!(
        listener.is_empty(),
        "the demo has no listener: {listener:?}"
    );
    let backup = rows
        .iter()
        .find(|(k, _)| k == "last_backup_time")
        .map(|(_, v)| at(v))
        .expect("the demo keeps a past backup time");
    assert!(backup < started, "{backup}");
    Ok(())
}

async fn check_files(db: &mut SqliteConnection, backup: &Path, expected: usize) -> Result<()> {
    let root = backup.join("media");
    let mut files = 0;
    let rows = sqlx::query_as::<_, (String, i64, Option<String>, String)>(
        "SELECT file_path,file_size,content_hash,type FROM media WHERE downloaded=1",
    )
    .fetch_all(&mut *db)
    .await?;
    for (path, size, hash, kind) in rows {
        let path = root.join(path);
        if !path.exists() {
            assert_eq!((kind.as_str(), size, hash), ("video", 3407872, None));
            continue;
        }
        files += 1;
        let bytes = fs::read(&path)?;
        assert_eq!(bytes.len(), size as usize);
        if let Some(hash) = hash {
            assert_eq!(hash, hex::encode(digest(&SHA256, &bytes)))
        } else {
            assert_eq!(image::image_dimensions(&path)?, (640, 480))
        }
        if path.extension().unwrap() == "tgs" {
            let sun: Value = serde_json::from_reader(GzDecoder::new(bytes.as_slice()))?;
            assert_eq!(
                (&sun["w"], &sun["h"], &sun["fr"], &sun["op"]),
                (
                    &Value::from(512),
                    &Value::from(512),
                    &Value::from(60),
                    &Value::from(180)
                )
            );
        }
        if path.extension().unwrap() == "webp" {
            let img = image::open(&path)?.to_rgba8();
            assert_eq!(img.dimensions(), (512, 512));
            assert_eq!(img[(0, 0)][3], 0);
            assert_eq!(img[(256, 256)][3], 255);
        }
    }
    assert_eq!(files, expected);
    let avatars = sqlx::query_as::<_,(String,i64,i64)>(
        "SELECT CASE WHEN chat_id>0 THEN 'users' ELSE 'chats' END,chat_id,photo_id FROM avatar_history"
    ).fetch_all(&mut *db).await?;
    for (folder, id, photo) in avatars {
        assert_eq!(
            image::image_dimensions(root.join(format!("avatars/{folder}/{id}_{photo}.jpg")))?,
            (320, 320)
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires FFmpeg with libopus, libx264, AAC and libvpx-vp9 plus ffprobe"]
async fn playable_media() -> Result<()> {
    let temp = tempdir()?;
    let backup = temp.path().join("backups/backups");
    fs::create_dir_all(&backup)?;
    fs::write(
        backup.join(".telegram-archive-demo"),
        "demo archive written by scripts/generate_dummy_db.py\n",
    )?;
    for name in ["telegram_backup.db", "old"] {
        fs::write(backup.join(name), "old")?;
    }
    let output = generator(temp.path())
        .args(["--data-dir", "backups", "--force"])
        .output()?;
    assert!(output.status.success(), "{:?}", output);
    assert!(!backup.join("old").exists());
    let mut db = open(&backup).await?;
    check_files(&mut db, &backup, 44).await?;
    assert_eq!(
        count(
            &mut db,
            "SELECT count(*) FROM media_transcripts WHERE status='done'"
        )
        .await,
        6
    );
    assert_eq!(
        count(
            &mut db,
            "SELECT count(*) FROM media_transcripts WHERE error='too_large'"
        )
        .await,
        1
    );
    assert_eq!(
        count(&mut db, "SELECT count(*) FROM media_transcripts
            WHERE requested_at=created_at AND datetime(requested_at, '+1 minute')=datetime(completed_at)").await,
        7
    );
    let clips=sqlx::query_as::<_,(String,String,i64)>("SELECT type,file_path,duration FROM media WHERE duration IS NOT NULL AND content_hash IS NOT NULL").fetch_all(&mut db).await?;
    assert_eq!(clips.len(), 9);
    for (kind, path, seconds) in clips {
        let output = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_streams",
                "-show_format",
                "-of",
                "json",
            ])
            .arg(backup.join("media").join(&path))
            .output()?;
        assert!(output.status.success());
        let decoded = Command::new("ffmpeg")
            .args(["-v", "error", "-xerror", "-i"])
            .arg(backup.join("media").join(&path))
            .args(["-map", "0", "-f", "null", "-"])
            .output()?;
        assert!(decoded.status.success(), "{path}: {decoded:?}");
        let probe: Value = serde_json::from_slice(&output.stdout)?;
        let duration = probe["format"]["duration"]
            .as_str()
            .unwrap()
            .parse::<f64>()?;
        assert!((duration - seconds as f64).abs() < 0.1);
        let streams = probe["streams"].as_array().unwrap();
        let video = &streams[0];
        let (w, h) = match kind.as_str() {
            "voice" => {
                assert_eq!(video["codec_name"], "opus");
                assert_eq!(video["sample_rate"], "48000");
                continue;
            }
            "sticker" => {
                assert_eq!(video["codec_name"], "vp9");
                assert_eq!(video["r_frame_rate"], "30/1");
                let tags = video["tags"].as_object().unwrap();
                assert!(
                    tags.iter()
                        .any(|(k, v)| k.eq_ignore_ascii_case("alpha_mode") && v == "1")
                );
                assert_eq!(streams.len(), 1);
                (512, 512)
            }
            "video_note" => (384, 384),
            "video" => (640, 360),
            "animation" => (480, 270),
            _ => panic!("unexpected kind {kind}"),
        };
        assert_eq!(video["width"], w);
        assert_eq!(video["height"], h);
        if kind != "sticker" {
            assert_eq!(video["codec_name"], "h264");
            if kind == "animation" {
                assert_eq!(streams.len(), 1)
            } else {
                assert_eq!(streams[1]["codec_name"], "aac")
            }
        }
    }
    Ok(())
}

// The viewer lists only folders with a reference, and it never migrates.
#[tokio::test]
async fn a_migration_has_no_folder_reference_to_add() -> Result<()> {
    let temp = tempdir()?;
    let output = generator(temp.path()).env("PATH", "").output()?;
    assert!(output.status.success(), "{output:?}");
    let backup = temp.path().join("demo-data/backups");
    let folders = async || -> Result<Vec<(i64, i64, String)>> {
        let mut db = open(&backup).await?;
        let sql = "SELECT account_id,id,ref FROM chat_folders ORDER BY id";
        Ok(sqlx::query_as(sql).fetch_all(&mut db).await?)
    };
    let before = folders().await?;
    assert_eq!(before.len(), 2);
    let url = ta_db::sqlite_url(&backup.join("telegram_backup.db"))?;
    let db = ta_db::Database::connect(&url).await?;
    db.migrate().await?;
    db.close().await;
    assert_eq!(folders().await?, before);
    Ok(())
}

#[tokio::test]
async fn demo_archive_records_backup_database_identity() -> Result<()> {
    let temp = tempdir()?;
    let data = temp.path().join("demo");
    let output = generator(temp.path())
        .args(["--data-dir", data.to_str().unwrap()])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let backup = data.join("backups");
    let url = ta_db::sqlite_url(&backup.join("telegram_backup.db"))?;
    let db = ta_db::Database::connect(&url).await?;
    let matches = db.backup_database_matches(&backup).await?;
    db.close().await;
    assert_eq!(
        matches,
        Some(true),
        "demo archive must record backup database identity so viewer verifies it without warning"
    );
    Ok(())
}

#[tokio::test]
async fn regenerating_after_deleting_db_and_media_refreshes_identity_marker() -> Result<()> {
    let temp = tempdir()?;
    let data = temp.path().join("demo");
    let first = generator(temp.path())
        .args(["--data-dir", data.to_str().unwrap()])
        .output()?;
    assert!(first.status.success(), "{first:?}");

    let backups = data.join("backups");
    fs::remove_file(backups.join("telegram_backup.db"))?;
    fs::remove_dir_all(backups.join("media"))?;

    let second = generator(temp.path())
        .args(["--data-dir", data.to_str().unwrap()])
        .output()?;
    assert!(second.status.success(), "{second:?}");

    let url = ta_db::sqlite_url(&backups.join("telegram_backup.db"))?;
    let db = ta_db::Database::connect(&url).await?;
    let matched = db.backup_database_matches(&backups).await?;
    db.close().await;
    assert_eq!(
        matched,
        Some(true),
        "regenerated demo must refresh .telegram-archive-database.json for the new file id"
    );
    Ok(())
}
