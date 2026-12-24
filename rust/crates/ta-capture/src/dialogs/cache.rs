// SPDX-License-Identifier: GPL-3.0-or-later
//! Account-scoped proof of which configured IDs a completed sweep missed.
use crate::Store;
use serde_json::{Value, json};
use ta_config::Ids;
use ta_db::Database;

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Proof {
    pub limit: i64,
    /// The scan stopped at the limit. 9.x does not record it.
    pub limited: bool,
    pub ids: Ids,
}

fn key(account: i32) -> String {
    let base = "whitelist_unresolved_ids";
    if account == 1 {
        base.into()
    } else {
        format!("{base}_account_{account}")
    }
}

impl Proof {
    fn parse(raw: &str) -> Self {
        let Ok(value) = serde_json::from_str::<Value>(raw) else {
            return Self::default();
        };
        // Legacy lists have no recorded bound. They cannot suppress a scan.
        let ids = value.as_array().or_else(|| value["ids"].as_array());
        Self {
            limit: value["limit"].as_i64().unwrap_or_default().max(0),
            limited: value["limited"] == true,
            ids: ids
                .into_iter()
                .flatten()
                .filter_map(Value::as_i64)
                .collect(),
        }
    }

    pub async fn load(store: &Store) -> Self {
        const READ: &str = "SELECT value FROM metadata WHERE key=$1";
        let name = key(store.account);
        let raw = match &store.db {
            Database::Sqlite(pool) => {
                sqlx::query_scalar::<_, Option<String>>(READ)
                    .bind(name)
                    .fetch_optional(pool)
                    .await
            }
            Database::Postgres(pool) => {
                sqlx::query_scalar::<_, Option<String>>(READ)
                    .bind(name)
                    .fetch_optional(pool)
                    .await
            }
        };
        let Ok(Some(Some(raw))) = raw else {
            return Self::default();
        };
        Self::parse(&raw)
    }

    pub async fn save(&self, store: &Store) {
        let mut raw = json!({"limit": self.limit, "ids": self.ids});
        if self.limited {
            raw["limited"] = true.into();
        }
        let raw = raw.to_string();
        const UPSERT: &str = "INSERT INTO metadata(key,value) VALUES($1,$2)
            ON CONFLICT(key) DO UPDATE SET value=excluded.value";
        let name = key(store.account);
        // A cache write failure must never discard recovered dialogs.
        match &store.db {
            Database::Sqlite(pool) => {
                let _ = sqlx::query(UPSERT).bind(name).bind(raw).execute(pool).await;
            }
            Database::Postgres(pool) => {
                let _ = sqlx::query(UPSERT).bind(name).bind(raw).execute(pool).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_and_legacy_records_have_no_proven_bound() {
        for raw in ["", "bad json", "null", r#"{"limit":"10","ids":false}"#] {
            assert_eq!(Proof::parse(raw), Proof::default());
        }
        let legacy = Proof {
            limit: 0,
            limited: false,
            ids: Ids::from([-2, 3]),
        };
        assert_eq!(Proof::parse("[3,-2]"), legacy);
        assert_eq!(
            Proof::parse(r#"{"limit":-1,"ids":[3,"4",true,-2,3]}"#),
            legacy
        );
    }

    #[tokio::test]
    async fn metadata_is_scoped_to_the_archive_account_and_optional() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let first = Store {
            db: db.clone(),
            account: 1,
        };
        let second = Store {
            db: db.clone(),
            account: 7,
        };
        let proof = Proof {
            limit: 9,
            limited: false,
            ids: Ids::from([3, -2]),
        };
        // Missing metadata table: best effort in both directions.
        proof.save(&first).await;
        assert_eq!(Proof::load(&first).await, Proof::default());
        db.migrate().await.unwrap();
        proof.save(&first).await;
        assert_eq!(Proof::load(&second).await, Proof::default());
        Proof {
            limit: 4,
            limited: true,
            ids: Ids::from([6]),
        }
        .save(&second)
        .await;
        assert_eq!(Proof::load(&first).await, proof);
        assert!(Proof::load(&second).await.limited);
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT key,value FROM metadata
             WHERE key LIKE 'whitelist_unresolved_ids%' ORDER BY key",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, "whitelist_unresolved_ids");
        assert_eq!(rows[1].0, "whitelist_unresolved_ids_account_7");
        assert_eq!(
            serde_json::from_str::<Value>(&rows[0].1).unwrap(),
            json!({"limit":9,"ids":[-2,3]})
        );
        assert_eq!(Proof::load(&second).await.ids, Ids::from([6]));
    }
}
