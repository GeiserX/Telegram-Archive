// SPDX-License-Identifier: GPL-3.0-or-later
//! Another program holds the SQLite write lock longer than one wait.
use chrono::NaiveDateTime;
use std::time::Duration;
use ta_backup::{Archive, Client, Document, Error, Folder, Message, Result, User};
use ta_db::Database;

/// Two chats with three messages each.
struct Telegram {
    other: sqlx::SqlitePool,
    /// The lock starts at the second message of the first chat, or at the
    /// folders, after the last message is stored.
    at_folders: bool,
    /// None holds the lock until the test ends.
    hold: Option<Duration>,
    locked: bool,
    kept: Option<sqlx::Transaction<'static, sqlx::Sqlite>>,
    next: i64,
}

fn time() -> NaiveDateTime {
    "2024-02-03T04:05:06".parse().unwrap()
}

fn user(id: i64) -> User {
    User {
        id,
        first_name: format!("Synthetic {id}"),
    }
}

impl Telegram {
    async fn lock(&mut self) {
        if std::mem::replace(&mut self.locked, true) {
            return;
        }
        let held = self.other.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let Some(hold) = self.hold else {
            self.kept = Some(held);
            return;
        };
        tokio::spawn(async move {
            tokio::time::sleep(hold).await;
            held.rollback().await.unwrap();
        });
    }
}

impl Client for Telegram {
    async fn dialogs(&mut self, archived: bool) -> Result<Vec<User>> {
        Ok(if archived {
            vec![]
        } else {
            vec![user(44), user(45)]
        })
    }
    async fn history(&mut self, _: i64, after: i64) -> Result<()> {
        self.next = after + 1;
        Ok(())
    }
    async fn next_message(&mut self) -> Result<Option<Message>> {
        let id = self.next;
        self.next += 1;
        if id == 2 && !self.at_folders {
            self.lock().await;
        }
        Ok((id <= 3).then(|| Message {
            id,
            date: time(),
            sender: user(44),
            text: format!("item {id}"),
            reply_to: None,
            edit_date: None,
            document: None,
            reactions: None,
        }))
    }
    fn history_observed_at(&self) -> NaiveDateTime {
        time()
    }
    async fn download(&mut self, _: i64, _: i64, _: &Document) -> Result<Vec<u8>> {
        Err(Error::Client)
    }
    async fn pinned(&mut self, _: i64, _: usize) -> Result<Vec<i64>> {
        Ok(vec![])
    }
    async fn folders(&mut self) -> Result<Vec<Folder>> {
        if self.at_folders {
            self.lock().await;
        }
        Ok(vec![])
    }
}

/// One backup with the given wait. Returns its result, the messages of each
/// chat, and whether it wrote the counts.
async fn backup(
    at_folders: bool,
    wait: Duration,
    hold: Option<Duration>,
) -> (Result<()>, Vec<(i64, i64)>, bool) {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite:///{}/archive.sqlite", dir.path().display());
    let db = Database::connect(&url).await.unwrap();
    db.migrate().await.unwrap();
    let Database::Sqlite(other) = db else {
        unreachable!()
    };
    let options = other.connect_options().as_ref().clone();
    let pool = sqlx::SqlitePool::connect_with(options.busy_timeout(wait))
        .await
        .unwrap();
    let media = dir.path().join("media");
    let archive = Archive::open(Database::Sqlite(pool), media, 33, 1, "Synthetic")
        .await
        .unwrap();
    let mut telegram = Telegram {
        other: other.clone(),
        at_folders,
        hold,
        locked: false,
        kept: None,
        next: 0,
    };
    let two = 2.try_into().unwrap();
    let result = archive.sweep(&mut telegram, time(), two).await;
    assert!(telegram.locked);
    let stored =
        sqlx::query_as("SELECT chat_id,COUNT(*) FROM messages GROUP BY chat_id ORDER BY chat_id")
            .fetch_all(&other)
            .await
            .unwrap();
    let counted =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM metadata WHERE key='cached_stats')")
            .fetch_one(&other)
            .await
            .unwrap();
    (result, stored, counted)
}

const SECOND: Duration = Duration::from_secs(1);
const LONGER: Option<Duration> = Some(Duration::from_millis(3500));

#[tokio::test]
async fn a_long_lock_inside_a_chat_costs_no_chat() {
    let (result, stored, counted) = backup(false, SECOND, LONGER).await;
    assert_eq!((stored, counted), (vec![(44, 3), (45, 3)], true));
    result.unwrap();
}

#[tokio::test]
async fn a_long_lock_at_the_end_costs_no_counts() {
    let (result, stored, counted) = backup(true, SECOND, LONGER).await;
    assert_eq!((stored, counted), (vec![(44, 3), (45, 3)], true));
    result.unwrap();
}

/// As in 9.x: the messages are stored, and the backup ends with an error.
#[tokio::test]
async fn a_lock_that_stays_still_ends_the_backup_with_an_error() {
    let (result, stored, counted) = backup(true, Duration::from_millis(50), None).await;
    assert_eq!((stored, counted), (vec![(44, 3), (45, 3)], false));
    assert!(result.is_err());
}
