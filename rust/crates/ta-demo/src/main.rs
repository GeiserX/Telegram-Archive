mod archive;
mod art;
mod encode;
mod media;
mod script;

use anyhow::{Context, Result, ensure};
use chrono::{Timelike, Utc};
use clap::Parser;
use sqlx::{Connection, SqliteConnection, sqlite::SqliteConnectOptions};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const DB: &str = "telegram_backup.db";
const MARKER: &str = ".telegram-archive-demo";
const DB_IDENTITY: &str = ".telegram-archive-database.json";
// Shared with scripts/generate_dummy_db.py and earlier Rust demos.
const SIGNATURE: &[u8] = b"demo archive written by scripts/generate_dummy_db.py\n";

/// Build a synthetic demo archive for the web viewer.
#[derive(Parser)]
#[command(disable_help_subcommand = true)]
struct Args {
    /// Base data directory
    #[arg(long, default_value = "demo-data", value_name = "PATH")]
    data_dir: PathBuf,
    /// Replace an existing archive only if it has the demo generator signature
    #[arg(long)]
    force: bool,
}

fn entry(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn validate(backup: &Path, force: bool) -> Result<bool> {
    ensure!(
        entry(backup)?.is_none_or(|m| m.is_dir()),
        "backups must be a real directory"
    );
    let path = backup.join(DB);
    let db = entry(&path)?;
    if let Some(db) = &db {
        ensure!(
            force,
            "{} already exists; pass --force to replace it",
            path.display()
        );
        ensure!(db.is_file(), "refusing a non-regular database");
    }
    let marker = backup.join(MARKER);
    let signature = entry(&marker)?;
    if db.is_some() || signature.is_some() {
        ensure!(
            signature.is_some_and(|m| m.is_file() && m.len() == SIGNATURE.len() as u64)
                && fs::read(marker)? == SIGNATURE,
            "{} holds an archive this script did not create; refusing to delete it",
            backup.display()
        );
    }
    if db.is_none() {
        ensure!(
            entry(&backup.join("media"))?.is_none_or(|m| m.is_dir()),
            "media must be a real directory"
        );
        for suffix in ["-wal", "-shm", "-journal"] {
            ensure!(
                entry(&backup.join(format!("{DB}{suffix}")))?.is_none(),
                "existing database sidecar"
            );
        }
    }
    Ok(db.is_some())
}

#[derive(Debug)]
struct Stage {
    dir: tempfile::TempDir,
    backup: PathBuf,
    replace: bool,
}

fn prepare(args: Args) -> Result<Stage> {
    fs::create_dir_all(&args.data_dir)?;
    let base = args.data_dir.canonicalize()?;
    let backup = base.join("backups");
    let replace = validate(&backup, args.force)?;
    let dir = tempfile::Builder::new().prefix(".demo-").tempdir_in(base)?;
    fs::write(dir.path().join(MARKER), SIGNATURE)?;
    Ok(Stage {
        dir,
        backup,
        replace,
    })
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn publish_dir(src: &Path, dest: &Path, replace: bool) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    let flags = if replace {
        RenameFlags::EXCHANGE
    } else {
        RenameFlags::NOREPLACE
    };
    renameat_with(CWD, src, CWD, dest, flags)?;
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn publish_dir(src: &Path, dest: &Path, replace: bool) -> Result<()> {
    if !replace {
        ensure!(entry(dest)?.is_none(), "destination already exists");
        return Ok(fs::rename(src, dest)?);
    }
    let saved = tempfile::tempdir_in(dest.parent().unwrap())?;
    let old = saved.path().join("previous");
    fs::rename(dest, &old)?;
    if let Err(error) = fs::rename(src, dest) {
        if fs::rename(&old, dest).is_err() {
            anyhow::bail!("restore the previous demo from {}", saved.keep().display());
        }
        return Err(error.into());
    }
    Ok(())
}

fn is_same_sqlite_identity(marker_path: &Path, expected_db: &Path) -> bool {
    let Ok(bytes) = fs::read(marker_path) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    if value["kind"].as_str() != Some("sqlite") {
        return false;
    }
    let Some(saved_file) = value["file"].as_str() else {
        return false;
    };
    let expected = expected_db
        .parent()
        .and_then(|d| fs::canonicalize(d).ok())
        .and_then(|d| expected_db.file_name().map(|n| d.join(n)))
        .unwrap_or_else(|| expected_db.to_path_buf());
    expected.to_str() == Some(saved_file)
}

impl Stage {
    fn publish(self) -> Result<()> {
        let src = self.dir.path();
        let dest = &self.backup;
        ensure!(
            validate(dest, self.replace)? == self.replace,
            "archive changed during generation"
        );
        if self.replace || entry(dest)?.is_none() {
            // After an exchange TempDir owns only the previous, validated demo.
            return publish_dir(src, dest, self.replace);
        }

        // Preserve unrelated data in a database-less backups directory. Never
        // merge a generated chat with existing files, even for missing media.
        let media = dest.join("media");
        let mut dirs = Vec::new();
        if media.try_exists()? {
            for item in fs::read_dir(src.join("media"))? {
                let item = item?;
                let target = media.join(item.file_name());
                ensure!(
                    entry(&target)?.is_none(),
                    "demo media directory already exists"
                );
                dirs.push((item.path(), target));
            }
        } else {
            dirs.push((src.join("media"), media));
        }

        let has_demo_sig = entry(&dest.join(MARKER))?
            .is_some_and(|m| m.is_file() && m.len() == SIGNATURE.len() as u64)
            && fs::read(dest.join(MARKER)).is_ok_and(|b| b == SIGNATURE);
        let mut moved = Vec::new();
        let mut marked = false;
        let mut identified = false;
        let mut saved_identity: Option<Vec<u8>> = None;
        let result = (|| -> Result<()> {
            for (from, to) in &dirs {
                publish_dir(from, to, false)?;
                moved.push((from, to));
            }
            if entry(&dest.join(MARKER))?.is_none() {
                fs::hard_link(src.join(MARKER), dest.join(MARKER))?;
                marked = true;
            }
            if entry(&src.join(DB_IDENTITY))?.is_some() {
                let dest_id = dest.join(DB_IDENTITY);
                if entry(&dest_id)?.is_none() {
                    fs::hard_link(src.join(DB_IDENTITY), &dest_id)?;
                    identified = true;
                } else if has_demo_sig && is_same_sqlite_identity(&dest_id, &dest.join(DB)) {
                    saved_identity = Some(fs::read(&dest_id)?);
                    fs::remove_file(&dest_id)?;
                    fs::hard_link(src.join(DB_IDENTITY), &dest_id)?;
                    identified = true;
                }
            }
            // Make the closed database visible last, without replacing a winner.
            fs::hard_link(src.join(DB), dest.join(DB))?;
            Ok(())
        })();
        if result.is_err() {
            if let Some(old_bytes) = saved_identity {
                let _ = fs::write(dest.join(DB_IDENTITY), old_bytes);
            } else if identified {
                let _ = fs::remove_file(dest.join(DB_IDENTITY));
            }
            if marked {
                fs::remove_file(dest.join(MARKER))?;
            }
            for (from, to) in moved.into_iter().rev() {
                fs::rename(to, from)?;
            }
        }
        result
    }
}

// Integration boundary for the shared database crate. Use an explicit
// SQLite filename so ambient connection settings cannot select a real DB.
async fn create_empty(path: &Path) -> Result<SqliteConnection> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .foreign_keys(true);
    let mut db = SqliteConnection::connect_with(&options).await?;
    sqlx::raw_sql(include_str!("../fixtures/schema.sql"))
        .execute(&mut db)
        .await?;
    Ok(db)
}

async fn generate(stage: Stage) -> Result<(i64, i64, i64)> {
    let backup = stage.dir.path();
    let mut db = create_empty(&backup.join(DB))
        .await
        .context("creating demo schema")?;
    let now = Utc::now()
        .naive_utc()
        .with_second(0)
        .unwrap()
        .with_nanosecond(0)
        .unwrap();
    let result = archive::seed(&mut db, backup, now).await;
    db.close().await?;
    let counts = result?;
    ta_db::record_staged_sqlite(
        &backup.join(DB),
        &stage.backup.join(DB),
        ta_db::HEAD,
        backup,
    )
    .context("recording demo database identity")?;
    stage.publish()?;
    Ok(counts)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let (chats, messages, media) = generate(prepare(Args::parse())?).await?;
    println!(
        "Demo archive ready: {chats} account-chat pairs, {messages} messages, {media} media rows"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_requires_db_force_and_marker() -> Result<()> {
        for db in [false, true] {
            for marked in [false, true] {
                for force in [false, true] {
                    let temp = tempfile::tempdir()?;
                    let base = temp.path().join("backups");
                    let backup = base.join("backups");
                    fs::create_dir_all(&backup)?;
                    fs::write(base.join("sibling"), "untouched")?;
                    fs::write(backup.join("unrelated"), "keep")?;
                    if db {
                        fs::write(backup.join(DB), "old")?;
                    }
                    if marked {
                        fs::write(backup.join(MARKER), SIGNATURE)?;
                    }
                    let result = prepare(Args {
                        data_dir: base.clone(),
                        force,
                    });
                    if db && !(marked && force) {
                        let error = result.unwrap_err().to_string();
                        assert!(error.contains(if force {
                            "refusing to delete it"
                        } else {
                            "already exists; pass --force"
                        }));
                        assert_eq!(fs::read_to_string(backup.join(DB))?, "old");
                        assert_eq!(backup.join(MARKER).exists(), marked);
                    } else {
                        let stage = result?;
                        assert_eq!(stage.backup, backup.canonicalize()?);
                        assert_eq!(backup.join(DB).exists(), db);
                        fs::write(stage.dir.path().join(DB), "new")?;
                        fs::create_dir(stage.dir.path().join("media"))?;
                        stage.publish()?;
                        assert_eq!(fs::read_to_string(backup.join(DB))?, "new");
                        assert_eq!(
                            fs::read_to_string(backup.join(MARKER))?,
                            "demo archive written by scripts/generate_dummy_db.py\n"
                        );
                    }
                    assert_eq!(backup.join("unrelated").exists(), !(db && marked && force));
                    assert_eq!(fs::read_to_string(base.join("sibling"))?, "untouched");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn invalid_markers_never_authorize_replacement() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let backup = temp.path().join("backups");
        let marker = backup.join(MARKER);
        fs::create_dir_all(backup.join("media"))?;
        fs::write(backup.join(DB), "old")?;
        fs::write(backup.join("media/keep"), "keep")?;
        for contents in [b"arbitrary".as_slice(), SIGNATURE.trim_ascii_end()] {
            fs::write(&marker, contents)?;
            assert!(validate(&backup, true).is_err());
        }
        fs::remove_file(&marker)?;
        fs::create_dir(&marker)?;
        assert!(validate(&backup, true).is_err());
        #[cfg(unix)]
        {
            fs::remove_dir(&marker)?;
            fs::write(temp.path().join("signature"), SIGNATURE)?;
            std::os::unix::fs::symlink("../signature", &marker)?;
            assert!(validate(&backup, true).is_err());
        }
        assert_eq!(fs::read(backup.join(DB))?, b"old");
        assert_eq!(fs::read(backup.join("media/keep"))?, b"keep");
        Ok(())
    }

    #[tokio::test]
    async fn failed_staging_preserves_old_demo_and_cleans_private_work() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let backup = temp.path().join("backups");
        fs::create_dir_all(backup.join("media"))?;
        fs::write(backup.join(DB), "old")?;
        fs::write(backup.join(MARKER), SIGNATURE)?;
        fs::write(backup.join("media/keep"), "keep")?;
        let stage = prepare(Args {
            data_dir: temp.path().to_owned(),
            force: true,
        })?;
        fs::create_dir(stage.dir.path().join("media"))?;
        fs::write(stage.dir.path().join("media/avatars"), "blocked")?;
        assert!(generate(stage).await.is_err());
        assert_eq!(temp.path().read_dir()?.count(), 1);
        assert_eq!(fs::read(backup.join(DB))?, b"old");
        assert_eq!(fs::read(backup.join("media/keep"))?, b"keep");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_backups_are_rejected_before_staging() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let external = temp.path().join("external");
        fs::create_dir(&external)?;
        std::os::unix::fs::symlink(&external, temp.path().join("backups"))?;
        for force in [false, true] {
            assert!(
                prepare(Args {
                    data_dir: temp.path().to_owned(),
                    force
                })
                .is_err()
            );
        }
        assert_eq!(external.read_dir()?.count(), 0);
        assert_eq!(temp.path().read_dir()?.count(), 2);
        Ok(())
    }

    #[test]
    fn failed_database_publication_rolls_back_only_new_entries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let backup = temp.path().join("backups");
        fs::create_dir_all(backup.join("media/_demo"))?;
        fs::write(backup.join("media/_demo/keep"), "old")?;
        let stage = prepare(Args {
            data_dir: temp.path().to_owned(),
            force: false,
        })?;
        fs::create_dir_all(stage.dir.path().join("media/7"))?;
        // No staged database, so the final publication must fail.
        assert!(stage.publish().is_err());
        assert_eq!(fs::read(backup.join("media/_demo/keep"))?, b"old");
        assert!(!backup.join("media/7").exists());
        assert!(!backup.join(MARKER).exists());
        Ok(())
    }

    #[test]
    fn missing_fixture_cannot_adopt_an_existing_clip() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let backup = temp.path().join("backups");
        let chat = "media/7100002";
        let clip = backup.join(chat).join("3285424937_video.mp4");
        fs::create_dir_all(backup.join(chat))?;
        fs::write(&clip, "unrelated")?;
        let stage = prepare(Args {
            data_dir: temp.path().to_owned(),
            force: false,
        })?;
        fs::create_dir_all(stage.dir.path().join(chat))?;
        fs::write(stage.dir.path().join(DB), "new")?;
        assert!(stage.publish().is_err());
        assert_eq!(fs::read(clip)?, b"unrelated");
        assert!(!backup.join(DB).exists());
        assert!(!backup.join(MARKER).exists());
        Ok(())
    }

    #[test]
    fn failed_publication_rolls_back_staged_identity_before_db() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let backup = temp.path().join("backups");
        fs::create_dir_all(backup.join("media/_demo"))?;
        let stage = prepare(Args {
            data_dir: temp.path().to_owned(),
            force: false,
        })?;
        fs::create_dir_all(stage.dir.path().join("media/7"))?;
        fs::write(stage.dir.path().join(DB_IDENTITY), "{}")?;
        // No staged database, so publish must fail and roll back the identity marker.
        assert!(stage.publish().is_err());
        assert!(!backup.join(DB_IDENTITY).exists());
        assert!(!backup.join(MARKER).exists());
        Ok(())
    }

    #[test]
    fn failed_publication_restores_previous_demo_identity_marker() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let backup = temp.path().join("backups");
        fs::create_dir_all(&backup)?;
        fs::write(backup.join(MARKER), SIGNATURE)?;
        let expected_db = backup.canonicalize()?.join(DB);
        let old_marker = serde_json::json!({
            "kind": "sqlite",
            "file": expected_db.to_str().unwrap(),
            "revision": ta_db::HEAD,
            "identity": {"device": 1, "inode": 1}
        })
        .to_string();
        fs::write(backup.join(DB_IDENTITY), &old_marker)?;
        let stage = prepare(Args {
            data_dir: temp.path().to_owned(),
            force: false,
        })?;
        fs::create_dir_all(stage.dir.path().join("media/7"))?;
        fs::write(
            stage.dir.path().join(DB_IDENTITY),
            r#"{"kind":"sqlite","new":true}"#,
        )?;
        assert!(stage.publish().is_err());
        assert_eq!(fs::read_to_string(backup.join(DB_IDENTITY))?, old_marker);
        Ok(())
    }

    #[test]
    fn publish_keeps_unrelated_identity_marker() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let backup = temp.path().join("backups");
        fs::create_dir_all(&backup)?;
        fs::write(backup.join(MARKER), SIGNATURE)?;
        let unrelated = serde_json::json!({
            "kind": "postgres",
            "host": "db.example",
            "port": 5432,
            "database": "demo",
            "schema": "public",
            "revision": ta_db::HEAD
        })
        .to_string();
        fs::write(backup.join(DB_IDENTITY), &unrelated)?;
        let stage = prepare(Args {
            data_dir: temp.path().to_owned(),
            force: false,
        })?;
        fs::write(stage.dir.path().join(DB), "demo-db")?;
        fs::write(stage.dir.path().join(MARKER), SIGNATURE)?;
        fs::write(
            stage.dir.path().join(DB_IDENTITY),
            r#"{"kind":"sqlite","file":"other.db"}"#,
        )?;
        fs::create_dir(stage.dir.path().join("media"))?;
        stage.publish()?;
        assert_eq!(fs::read_to_string(backup.join(DB_IDENTITY))?, unrelated);
        Ok(())
    }
}
