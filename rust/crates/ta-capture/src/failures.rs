// SPDX-License-Identifier: GPL-3.0-or-later
//! Only a message's local conversion can spend a retry. A history page can
//! contain several failures, but only the first unresolved one owns the cursor.
use crate::{Held, Store};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use ta_backup::{Error, Result};
use ta_db::{Database, begin_write};

const RECORD_LIMIT: usize = 500;

#[derive(Default)]
struct Record {
    frozen_id: i64,
    runs: u64,
    given_up_total: u64,
    given_up_ids: BTreeSet<i64>,
}

impl Record {
    fn load(raw: Option<&str>) -> Self {
        let Some(Value::Object(data)) = raw.and_then(|s| serde_json::from_str(s).ok()) else {
            return Self::default();
        };
        let mut record = Self::default();
        if let Some(id) = data
            .get("frozen_id")
            .and_then(Value::as_i64)
            .filter(|&id| id > 0)
            && let Some(runs) = data.get("runs").and_then(Value::as_u64).filter(|&n| n > 0)
        {
            record.frozen_id = id;
            record.runs = runs;
        }
        if let Some(Value::Array(ids)) = data.get("given_up_ids") {
            record
                .given_up_ids
                .extend(ids.iter().filter_map(Value::as_i64).filter(|&id| id > 0));
        }
        record.given_up_total = data
            .get("given_up_total")
            .and_then(Value::as_u64)
            .unwrap_or_default()
            .max(record.given_up_ids.len() as u64);
        record
    }

    fn clear(&mut self) {
        self.frozen_id = 0;
        self.runs = 0;
    }

    fn encode(&mut self) -> String {
        while self.given_up_ids.len() > RECORD_LIMIT {
            self.given_up_ids.pop_first();
        }
        json!({
            "frozen_id": self.frozen_id, "runs": self.runs,
            "given_up_total": self.given_up_total, "given_up_ids": self.given_up_ids,
        })
        .to_string()
    }

    fn failed(&mut self, id: i64) -> Result<bool> {
        // Two separate runs for the same ID. An earlier give-up may have
        // committed just before the process died without checkpointing.
        if self.given_up_ids.contains(&id) || (self.frozen_id == id && self.runs > 0) {
            if self.given_up_ids.insert(id) {
                self.given_up_total = self.given_up_total.checked_add(1).ok_or(Error::Invalid)?;
            }
            if self.frozen_id == id {
                self.clear();
            }
            return Ok(true);
        }
        self.frozen_id = id;
        self.runs = 1;
        Ok(false)
    }
}

impl Store {
    pub(crate) fn failure_key(&self, chat: i64) -> String {
        let key = format!("message_failures_{chat}");
        if self.account == 1 {
            key
        } else {
            format!("{key}_account_{}", self.account)
        }
    }

    pub(crate) async fn record_failure(&self, chat: i64, id: i64) -> Result<bool> {
        let key = self.failure_key(chat);
        with_pool!(self.db, pool, {
            // Serialize the read/modify/write. No lock spans a Telegram call.
            let mut tx = begin_write(pool).await?;
            let raw: Option<String> = sqlx::query_scalar(
                "INSERT INTO metadata(key,value) VALUES($1,'{}')
                 ON CONFLICT(key) DO UPDATE SET value=metadata.value RETURNING value",
            )
            .bind(&key)
            .fetch_one(&mut *tx)
            .await?;
            let mut record = Record::load(raw.as_deref());
            let pass = record.failed(id)?;
            let value = record.encode();
            // A rewind into a full log of newer IDs must not prune the very
            // evidence we need to pass this message.
            if pass && !record.given_up_ids.contains(&id) {
                return Err(Error::Invalid);
            }
            let written = sqlx::query("UPDATE metadata SET value=$1 WHERE key=$2")
                .bind(&value)
                .bind(&key)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            if written != 1 {
                return Err(Error::Database);
            }
            let saved: Option<String> =
                sqlx::query_scalar("SELECT value FROM metadata WHERE key=$1")
                    .bind(&key)
                    .fetch_one(&mut *tx)
                    .await?;
            if saved.as_ref() != Some(&value) {
                return Err(Error::Database);
            }
            tx.commit().await?;
            Ok(pass)
        })
    }

    async fn clear_recovered(&self, chat: i64, through: i64) -> Result<()> {
        let key = self.failure_key(chat);
        with_pool!(self.db, pool, {
            let raw =
                sqlx::query_scalar::<_, Option<String>>("SELECT value FROM metadata WHERE key=$1")
                    .bind(&key)
                    .fetch_optional(pool)
                    .await?
                    .flatten();
            let mut record = Record::load(raw.as_deref());
            if record.frozen_id > 0 && record.frozen_id <= through {
                record.clear();
                // Don't replace a newer freeze or give-up recorded since the read.
                let mut tx = begin_write(pool).await?;
                sqlx::query("UPDATE metadata SET value=$1 WHERE key=$2 AND value=$3")
                    .bind(record.encode())
                    .bind(&key)
                    .bind(raw)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
            }
        });
        Ok(())
    }
}

pub(crate) struct Progress {
    start: i64,
    through: i64,
    retry: usize,
    passed: usize,
}

impl Progress {
    pub fn new(start: i64) -> Self {
        Self {
            start,
            through: start,
            retry: 0,
            passed: 0,
        }
    }

    pub fn accept(&mut self, id: i64) {
        if self.retry == 0 {
            self.through = id;
        }
    }

    /// Only a failure in a later run lets the cursor pass a message. A second
    /// try in the same run (`held`) is no new evidence.
    pub async fn failed(&mut self, store: &Store, chat: i64, id: i64, held: &mut Held) {
        if self.retry == 0 && !held.contains(&(chat, id)) {
            match store.record_failure(chat, id).await {
                Ok(true) => {
                    self.passed += 1;
                    self.accept(id);
                    return;
                }
                Ok(false) => {}
                Err(_) => {
                    ta_say::say!(
                        Debug,
                        "telegram_backup",
                        "Could not confirm the message failure record. Holding the cursor."
                    )
                }
            }
        }
        held.insert((chat, id));
        self.retry += 1;
    }

    pub fn limit(&self) -> Option<i64> {
        (self.retry > 0).then_some(self.through)
    }

    pub fn suffix(&self) -> Option<i64> {
        (self.through > self.start).then_some(self.through)
    }

    // The writer asks for pins only after all rows and the suffix are durable.
    pub async fn finish(self, store: &Store, chat: i64) {
        if self.retry > 0 {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "{} message(s) could not be processed and will be retried next run.",
                self.retry
            );
        } else if self.start > 0
            && self.through > self.start
            && store.clear_recovered(chat, self.through).await.is_err()
        {
            ta_say::say!(
                Debug,
                "telegram_backup",
                "Could not clear the previous message failure."
            );
        }
        if self.passed > 0 {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "{} message(s) passed over after repeated failures. IDs recorded in backup metadata.",
                self.passed
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_counts_cannot_authorize_a_skip() {
        for raw in [
            "not JSON",
            "[]",
            r#"{"frozen_id":7,"runs":true}"#,
            r#"{"frozen_id":7,"runs":-1,"given_up_ids":["7"]}"#,
            r#"{"frozen_id":6,"runs":1}"#,
        ] {
            let mut record = Record::load(Some(raw));
            assert!(!record.failed(7).unwrap());
            assert_eq!((record.frozen_id, record.runs), (7, 1));
        }
    }

    #[test]
    fn bounded_log_retains_the_total_and_the_newest_unique_ids() {
        let mut record = Record::default();
        for id in 1..=600 {
            assert!(!record.failed(id).unwrap());
            assert!(record.failed(id).unwrap());
        }
        let mut loaded = Record::load(Some(&record.encode()));
        assert_eq!(loaded.given_up_ids, (101..=600).collect());
        assert!(loaded.failed(600).unwrap());
        assert_eq!(loaded.given_up_total, 600);
    }

    /// Another program holds the write lock longer than one wait.
    #[tokio::test]
    async fn a_long_lock_does_not_keep_an_old_failure_mark() {
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite:///{}/archive.db", dir.path().display());
        let db = Database::connect(&url).await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(other) = db else {
            unreachable!()
        };
        let options = other.connect_options().as_ref().clone();
        let pool = sqlx::SqlitePool::connect_with(options.busy_timeout(Duration::from_millis(100)))
            .await
            .unwrap();
        let store = Store {
            db: Database::Sqlite(pool),
            account: 1,
        };
        assert!(!store.record_failure(7, 5).await.unwrap());
        let held = other.begin_with("BEGIN IMMEDIATE").await.unwrap();
        // Nothing to clear: no lock and no wait.
        let start = Instant::now();
        store.clear_recovered(7, 4).await.unwrap();
        assert!(start.elapsed() < Duration::from_millis(90));
        let (cleared, ()) = tokio::join!(store.clear_recovered(7, 5), async {
            tokio::time::sleep(Duration::from_millis(600)).await;
            held.rollback().await.unwrap();
        });
        cleared.unwrap();
        let raw: String =
            sqlx::query_scalar("SELECT value FROM metadata WHERE key LIKE 'message_failures_%'")
                .fetch_one(&other)
                .await
                .unwrap();
        assert_eq!(Record::load(Some(&raw)).frozen_id, 0);
    }
}
