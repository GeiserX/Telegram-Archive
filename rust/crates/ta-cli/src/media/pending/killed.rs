// SPDX-License-Identifier: GPL-3.0-or-later
//! The listener's process is killed during a live download. The next backup's
//! retry pass then fetches the file.
use super::super::super::{Replies, tests::document};
use super::super::*;
use crate::runtime::live::LiveOnly;
use std::path::PathBuf;
use ta_backup::Document;
use ta_listener::{Files, Listener};

const ROOT: &str = "TA_TEST_KILLED_ROOT";
const PLACED: &str = "TA_TEST_KILLED_PLACED";

async fn open(root: &Path) -> Database {
    let url = format!("sqlite://{}?mode=rwc", root.join("archive.db").display());
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    db
}

fn settings(root: &Path) -> Config {
    Config::from_map([("BACKUP_PATH", root.to_str().unwrap())]).unwrap()
}

/// Serves the file, or half of it. With `placed`, another writer then holds the
/// database: the file takes its place, and its row stays pending.
struct Server {
    db: Database,
    root: PathBuf,
    placed: bool,
}
impl Files for Server {
    async fn file(&self, _: (i64, i64), _: &Download, _: Option<&Document>, to: &Path) -> bool {
        if !self.placed {
            std::fs::write(to, b"ab").unwrap();
            std::fs::write(self.root.join("half"), b"").unwrap();
            return std::future::pending().await;
        }
        let Database::Sqlite(pool) = &self.db else {
            unreachable!()
        };
        std::mem::forget(pool.begin_with("BEGIN IMMEDIATE").await.unwrap());
        std::fs::write(to, b"abc").unwrap();
        true
    }
    async fn still(&self, _: (i64, i64), _: &Download, _: Option<&Document>) -> Option<Vec<u8>> {
        None
    }
}

/// Not a test of its own: the process that the test below kills.
#[tokio::test]
async fn killed_listener() {
    let Some(root) = std::env::var_os(ROOT).map(PathBuf::from) else {
        return;
    };
    let (db, cfg) = (open(&root).await, settings(&root));
    let mut listener = Listener::open(db.clone(), cfg.for_account(1).unwrap(), 22)
        .await
        .unwrap();
    let downloads = listener.file_downloads().unwrap();
    let update = t::UpdateNewMessage {
        message: document(41, 3).into(),
        pts: 3,
        pts_count: 1,
    };
    let state = grammers_session::updates::State {
        date: 10,
        seq: 1,
        message_box: None,
    };
    let envelope = (vec![(update.into(), state)], vec![], vec![]);
    listener.apply(&mut LiveOnly, &envelope).await.unwrap();
    let placed = std::env::var_os(PLACED).is_some();
    downloads.run(&Server { db, root, placed }).await;
}

struct Telegram(std::sync::atomic::AtomicUsize);
impl Source for Telegram {
    async fn lookup(&self, _: i64, _: &[i32]) -> ta_telegram::Result<Replies> {
        Ok([(1, Some(document(41, 3)))].into())
    }
}
impl Transfer for Telegram {
    async fn save(
        &self,
        _: &Download,
        path: &Path,
        _: &DownloadOptions<'_>,
    ) -> ta_telegram::Result<FileOutcome> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        std::fs::write(path, b"abc").unwrap();
        Ok(FileOutcome::Saved { bytes: 3 })
    }
}

#[tokio::test]
async fn a_live_file_cut_by_a_kill_is_completed_by_the_next_backup() {
    for placed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Migrate here, so the child only listens.
        drop(open(root).await);
        let name = "media::pending::tests::killed::killed_listener";
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child.args([name, "--exact"]).env(ROOT, root);
        if placed {
            child.env(PLACED, "1");
        }
        let mut child = child.spawn().unwrap();
        let chat = settings(root).media_path.join("7");
        let files = || std::fs::read_dir(&chat).map_or(0, Iterator::count);
        let reached = || {
            if placed {
                files() > 0
            } else {
                root.join("half").exists()
            }
        };
        for _ in 0..1000 {
            if reached() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let (there, running) = (reached(), child.try_wait().unwrap().is_none());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(there && running, "placed: {placed}");
        let (db, cfg) = (open(root).await, settings(root));
        let row = "SELECT (SELECT count(*) FROM messages),downloaded,telegram_file_id,file_path FROM media";
        let left: (i64, i32, String, Option<String>) = rows!(&db, fetch_one, row).unwrap();
        assert_eq!(left, (1, 0, "41".into(), None), "placed: {placed}");
        let telegram = Telegram(Default::default());
        let report = super::pass(&db, &cfg).drain(&telegram, 1).await.unwrap();
        assert_eq!(report.downloaded, 1, "placed: {placed}");
        // The file that was in place is taken as it is.
        assert_eq!(telegram.0.into_inner(), usize::from(!placed));
        let done: (i64, i32, String, Option<String>) = rows!(&db, fetch_one, row).unwrap();
        assert_eq!((done.0, done.1, files()), (1, 1, 1), "placed: {placed}");
        assert_eq!(std::fs::read(done.3.unwrap()).unwrap(), b"abc");
    }
}
