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
    fs,
    path::{Path, PathBuf},
};

const DB: &str = "telegram_backup.db";
const MARKER: &str = ".telegram-archive-demo";

/// Build a synthetic demo archive for the web viewer.
#[derive(Parser)]
#[command(disable_help_subcommand = true)]
struct Args {
    /// Base data directory
    #[arg(long, default_value = "demo-data", value_name = "PATH")]
    data_dir: PathBuf,
    /// Delete an existing archive first, only if this generator created it
    #[arg(long)]
    force: bool,
}

fn prepare(args: Args) -> Result<PathBuf> {
    fs::create_dir_all(&args.data_dir)?;
    let backup = args.data_dir.canonicalize()?.join("backups");
    let path = backup.join(DB);
    let marker = backup.join(MARKER);
    if path.try_exists()? {
        ensure!(
            args.force,
            "{} already exists; pass --force to replace it",
            path.display()
        );
        ensure!(
            marker.try_exists()? && !backup.is_symlink(),
            "{} holds an archive this script did not create; refusing to delete it",
            backup.display()
        );
        fs::remove_dir_all(&backup)?;
    }
    fs::create_dir_all(&backup)?;
    ensure!(
        !path.is_symlink() && !marker.is_symlink(),
        "refusing a symlink at the database or demo marker"
    );
    fs::write(
        marker,
        "demo archive written by scripts/generate_dummy_db.py\n",
    )?;
    Ok(backup)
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

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let backup = prepare(Args::parse())?;
    let mut db = create_empty(&backup.join(DB))
        .await
        .context("creating demo schema")?;
    let now = Utc::now()
        .naive_utc()
        .with_second(0)
        .unwrap()
        .with_nanosecond(0)
        .unwrap();
    let result = archive::seed(&mut db, &backup, now).await;
    db.close().await?;
    let (chats, messages, media) = result?;
    println!("Demo archive ready: {chats} chats, {messages} messages, {media} media");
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
                        fs::write(backup.join(MARKER), "arbitrary")?;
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
                        assert_eq!(result?, backup.canonicalize()?);
                        assert!(!backup.join(DB).exists());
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
}
