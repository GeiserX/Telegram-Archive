//! The foreign keys at revision 044. A message sender is a lookup, not
//! a foreign key. Only a reaction can require a placeholder user.
use std::collections::BTreeSet;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::StreamExt;
use serde_json::Value;

use crate::{
    AccountMap, Counts, MergeError, Result,
    db::{BATCH, Db, Record, ids, int},
    refused,
};

#[derive(Default)]
pub(crate) struct Missing {
    users: BTreeSet<i64>,
    chats: BTreeSet<(i64, i64)>,
    folders: BTreeSet<(i64, i64)>,
    messages: BTreeSet<(i64, i64, i64)>,
}

const PARENTS: &[(&str, &str)] = &[
    ("messages", "chats"),
    ("forum_topics", "chats"),
    ("sync_status", "chats"),
    ("chat_folder_members", "chat_folders"),
    ("chat_folder_members", "chats"),
    ("media", "messages"),
    ("message_versions", "messages"),
    ("media_versions", "messages"),
    ("message_snapshots", "messages"),
    ("reactions", "messages"),
    ("reactions", "users"),
    ("reaction_history", "messages"),
];

impl Missing {
    pub async fn find(source: &mut Db, target: &mut Db, selected: &str, add: bool) -> Result<Self> {
        if !add && !matches!((&source, &target), (Db::Sqlite(_), Db::Postgres(_))) {
            return Ok(Self::default());
        }
        Self::scan(source, target, selected, add).await
    }

    async fn scan(source: &mut Db, target: &mut Db, selected: &str, add: bool) -> Result<Self> {
        let mut result = Self::default();
        let mut counts = Counts::new();
        for &(child, parent) in PARENTS {
            let (keys, condition) = match parent {
                "users" => ("c.user_id", "p.id=c.user_id"),
                "chats" => (
                    "c.account_id,c.chat_id",
                    "p.account_id=c.account_id AND p.id=c.chat_id",
                ),
                "chat_folders" => (
                    "c.account_id,c.folder_id",
                    "p.account_id=c.account_id AND p.id=c.folder_id",
                ),
                _ => (
                    "c.account_id,c.message_id,c.chat_id",
                    "p.account_id=c.account_id AND p.id=c.message_id AND p.chat_id=c.chat_id",
                ),
            };
            let filled = keys
                .split(',')
                .map(|k| format!("{k} IS NOT NULL"))
                .collect::<Vec<_>>()
                .join(" AND ");
            let sql = format!(
                "SELECT {keys},count(*) AS n FROM {child} c
                WHERE c.account_id IN ({selected}) AND {filled}
                AND NOT EXISTS (SELECT 1 FROM {parent} p WHERE {condition}) GROUP BY {keys}"
            );
            let mut batches = source.stream(sql).chunks(BATCH);
            while let Some(batch) = batches.next().await {
                let rows = batch.into_iter().collect::<Result<Vec<_>>>()?;
                let mut known = BTreeSet::new();
                if parent == "users" {
                    let users = ids(rows
                        .iter()
                        .map(|row| int(row, "user_id"))
                        .collect::<Result<Vec<_>>>()?);
                    for user in target
                        .rows(format!("SELECT id FROM users WHERE id IN ({users})"))
                        .await?
                    {
                        known.insert(int(&user, "id")?);
                    }
                }
                for row in rows {
                    if parent == "users" && known.contains(&int(&row, "user_id")?) {
                        continue;
                    }
                    if !add {
                        *counts.entry(child).or_default() += int(&row, "n")? as u64;
                        continue;
                    }
                    match parent {
                        "users" => {
                            result.users.insert(int(&row, "user_id")?);
                        }
                        "chats" => {
                            result
                                .chats
                                .insert((int(&row, "account_id")?, int(&row, "chat_id")?));
                        }
                        "chat_folders" => {
                            result
                                .folders
                                .insert((int(&row, "account_id")?, int(&row, "folder_id")?));
                        }
                        _ => {
                            result.messages.insert((
                                int(&row, "account_id")?,
                                int(&row, "message_id")?,
                                int(&row, "chat_id")?,
                            ));
                        }
                    }
                }
            }
        }
        if !counts.is_empty() {
            let list = counts
                .iter()
                .map(|(k, n)| format!("{k}: {n}"))
                .collect::<Vec<_>>()
                .join(", ");
            return Err(refused(format!(
                "the source has rows whose parent row it lacks ({list}). Pass --add-missing-parents to add an empty placeholder parent for each"
            )));
        }
        // A missing message may itself need a chat. Check the source for
        // the complete composite key, including the original account.
        let chats = result
            .messages
            .iter()
            .map(|&(a, _, c)| (a, c))
            .collect::<BTreeSet<_>>();
        for batch in chats.into_iter().collect::<Vec<_>>().chunks(BATCH) {
            let keys = batch
                .iter()
                .map(|(a, c)| format!("({a},{c})"))
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!("SELECT account_id,id FROM chats WHERE (account_id,id) IN ({keys})");
            let mut missing = BTreeSet::from_iter(batch.iter().copied());
            for row in source.rows(sql).await? {
                missing.remove(&(int(&row, "account_id")?, int(&row, "id")?));
            }
            result.chats.extend(missing);
        }
        Ok(result)
    }

    pub fn counts(&self) -> Counts {
        [
            ("users", self.users.len()),
            ("chats", self.chats.len()),
            ("chat_folders", self.folders.len()),
            ("messages", self.messages.len()),
        ]
        .into_iter()
        .filter(|(_, n)| *n != 0)
        .map(|(k, n)| (k, n as u64))
        .collect()
    }

    pub async fn insert(
        &self,
        target: &mut Db,
        table: &'static str,
        map: &AccountMap,
    ) -> Result<()> {
        let rows: Box<dyn Iterator<Item = Result<Record>> + Send + '_> = match table {
            "users" => Box::new(
                self.users
                    .iter()
                    .map(|&id| Ok(record([("id", id.into()), ("is_bot", 0.into())]))),
            ),
            "chats" => Box::new(self.chats.iter().map(|&(a, id)| {
                let kind = if id < -1_000_000_000_000 {
                    "supergroup"
                } else if id < 0 {
                    "group"
                } else {
                    "private"
                };
                let mut random = [0u8; 16];
                getrandom::fill(&mut random).map_err(|_| MergeError::Random)?;
                Ok(record([
                    ("account_id", map[&a].into()),
                    ("id", id.into()),
                    ("title", "".into()),
                    ("type", kind.into()),
                    ("ref", URL_SAFE_NO_PAD.encode(random).into()),
                    ("last_synced_message_id", 0.into()),
                ]))
            })),
            "chat_folders" => Box::new(self.folders.iter().map(|&(a, id)| {
                Ok(record([
                    ("account_id", map[&a].into()),
                    ("id", id.into()),
                    ("title", "".into()),
                ]))
            })),
            "messages" => Box::new(self.messages.iter().map(|&(a, id, c)| {
                Ok(record([
                    ("account_id", map[&a].into()),
                    ("id", id.into()),
                    ("chat_id", c.into()),
                    ("date", "1970-01-01 00:00:00.000000".into()),
                    ("is_outgoing", 0.into()),
                    ("is_pinned", 0.into()),
                ]))
            })),
            _ => return Ok(()),
        };
        let mut batch = Vec::new();
        for row in rows {
            batch.push(row?);
            if batch.len() == BATCH {
                target.insert(table, &batch).await?;
                batch.clear();
            }
        }
        target.insert(table, &batch).await?;
        Ok(())
    }
}

fn record<const N: usize>(values: [(&str, Value); N]) -> Record {
    values.into_iter().map(|(k, v)| (k.to_owned(), v)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{ConnectOptions, sqlite::SqliteConnectOptions};

    async fn fixture(seed: &'static str) -> Db {
        let mut conn = SqliteConnectOptions::new()
            .in_memory(true)
            .foreign_keys(false)
            .connect()
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("../tests/schema.sql"))
            .execute(&mut conn)
            .await
            .unwrap();
        sqlx::raw_sql(seed).execute(&mut conn).await.unwrap();
        Db::Sqlite(conn)
    }

    #[tokio::test]
    async fn strict_preflight_counts_missing_references_by_child_table() {
        let mut source = fixture(
            "INSERT INTO media VALUES (1,'missing',1,-1,NULL,NULL,NULL,0),
            (1,'partial',NULL,-1,NULL,NULL,NULL,0),(2,'excluded',1,-1,NULL,NULL,NULL,0);
            INSERT INTO reactions VALUES (1,1,1,-1,11,'x'),(2,1,1,-1,12,'y');",
        )
        .await;
        let mut target = fixture("INSERT INTO users(id) VALUES(11)").await;
        let result = Missing::scan(&mut source, &mut target, "1", false).await;
        assert!(matches!(result, Err(MergeError::Refused(msg))
            if msg.contains("media: 1, reactions: 3") && msg.contains("--add-missing-parents")));
    }
}
