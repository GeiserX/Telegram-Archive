use crate::{Database, Result};
use std::collections::{HashMap, HashSet};

impl Database {
    /// Match the Python viewer fallback. Only the backup process owns
    /// migrations. Even a single existing table rules out bootstrapping.
    pub async fn initialize_viewer(&self) -> Result<()> {
        let Database::Sqlite(pool) = self else {
            return Ok(());
        };
        const ANY: &str = "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='table')";
        if sqlx::query_scalar::<_, bool>(ANY).fetch_one(pool).await? {
            return Ok(());
        }
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let created = !sqlx::query_scalar::<_, bool>(ANY)
            .fetch_one(&mut *tx)
            .await?;
        if created {
            for sql in [
                include_str!("../sql/sqlite_core.sql"),
                include_str!("../sql/sqlite_history.sql"),
                include_str!("../sql/indexes.sql"),
            ] {
                sqlx::raw_sql(sql).execute(&mut *tx).await?;
            }
            if sqlx::query_scalar::<_, bool>("SELECT sqlite_compileoption_used('ENABLE_FTS5')")
                .fetch_one(&mut *tx)
                .await?
            {
                for sql in [
                    include_str!("../sql/sqlite_messages_fts.sql"),
                    include_str!("../sql/sqlite_transcripts_fts.sql"),
                ] {
                    sqlx::raw_sql(sql).execute(&mut *tx).await?;
                }
            }
        }
        tx.commit().await?;
        if created {
            // Python builds the schema on connections it closes at once, and
            // the last close copies the WAL into the main file. Copy it here
            // too, so the file holds the schema while this pool stays open
            // and `status` reports the same size. Like that close, this is
            // best effort: a busy reader only leaves the copy for later.
            let _ = sqlx::query("PRAGMA wal_checkpoint(PASSIVE)")
                .execute(pool)
                .await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fresh_viewer_schema_is_unstamped() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.initialize_viewer().await.unwrap();
        db.initialize_viewer().await.unwrap();
        let schema = db.capabilities().await.unwrap();
        assert!(schema.has_table("avatar_history"));
        assert!(schema.has_table("messages"));
        assert!(schema.messages_fts && schema.transcripts_fts);
        assert!(!schema.has_table("alembic_version"));
    }

    // Python builds this schema on connections it closes at once, so the
    // last close moves the WAL into the main file before status measures it.
    #[tokio::test]
    async fn a_fresh_viewer_schema_is_in_the_main_file_while_the_pool_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        let db = Database::connect(&crate::sqlite_url(&path).unwrap())
            .await
            .unwrap();
        db.initialize_viewer().await.unwrap();
        let open = std::fs::metadata(&path).unwrap().len();
        db.close().await;
        assert_eq!(open, std::fs::metadata(&path).unwrap().len());
        assert!(open > 4096);
    }

    #[tokio::test]
    async fn viewer_never_changes_existing_or_incomplete_schema() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("CREATE TABLE partial (v INT)")
            .execute(pool)
            .await
            .unwrap();
        db.initialize_viewer().await.unwrap();
        assert!(!db.capabilities().await.unwrap().has_table("messages"));
    }

    #[tokio::test]
    async fn a_failed_avatar_read_allows_no_file() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        // The chat has no recorded photo, so a successful empty history means
        // `Any`; the missing avatar_history table makes that read fail.
        sqlx::raw_sql(
            "CREATE TABLE chats (account_id INT, id INT, avatar_photo_id INT);
             INSERT INTO chats VALUES (1, 7, NULL);",
        )
        .execute(pool)
        .await
        .unwrap();
        let rules = db.avatar_photos(&[(1, 7)]).await;
        assert!(!rules[&(1, 7)].allows("7.jpg", 7));
        assert!(!rules[&(1, 7)].allows("7_5.jpg", 7));
        sqlx::raw_sql(
            "CREATE TABLE avatar_history (id INT, account_id INT, chat_id INT, photo_id INT, seen_at TEXT)",
        )
        .execute(pool)
        .await
        .unwrap();
        let rules = db.avatar_photos(&[(1, 7)]).await;
        assert!(rules[&(1, 7)].allows("7.jpg", 7));
        // The other way round: the history reads as empty and the `chats`
        // read fails. That photo may have been recorded, so nothing is served.
        sqlx::raw_sql("ALTER TABLE chats RENAME TO chats_away")
            .execute(pool)
            .await
            .unwrap();
        let rules = db.avatar_photos(&[(1, 7)]).await;
        assert!(!rules[&(1, 7)].allows("7.jpg", 7));
        assert!(!rules[&(1, 7)].allows("7_5.jpg", 7));
    }
}

/// Which cached avatar files the avatar route may serve for one account's
/// chat or user. The folder is shared by every account, so once the account
/// recorded a photo (`chats.avatar_photo_id`) or has any `avatar_history`
/// sighting for the id, only photos this account saw count, and the bare
/// legacy `{id}.jpg` does not. An id with no record and no sighting keeps the
/// newest-file fallback over `{id}.jpg` and `{id}_*.jpg`. `Only` with an empty
/// set serves nothing (a removed avatar).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AvatarPhotos {
    #[default]
    Any,
    Only(HashSet<i64>),
}

impl AvatarPhotos {
    /// Whether the file `file_name` in the avatar folder may stand for `id`.
    pub fn allows(&self, file_name: &str, id: i64) -> bool {
        let Some(stem) = file_name.strip_suffix(".jpg") else {
            return false;
        };
        match self {
            Self::Any => stem.split('_').next() == Some(id.to_string().as_str()),
            // The route opens `{id}_{photo}.jpg` with the id as written, so
            // another spelling of the number (`7_007.jpg`) is not served.
            Self::Only(photos) => stem
                .strip_prefix(&format!("{id}_"))
                .and_then(|photo| photo.parse::<i64>().ok().filter(|p| p.to_string() == photo))
                .is_some_and(|photo| photos.contains(&photo)),
        }
    }
}

// Rows for a list of (account, id) pairs; values are bound, never formatted.
macro_rules! for_pairs {
    ($db:expr, $pairs:expr, $head:expr, $tail:expr) => {
        match $db {
            Database::Sqlite(pool) => {
                let mut q = sqlx::QueryBuilder::new($head);
                q.push_values($pairs, |mut row, &(account, id)| {
                    row.push_bind(account).push_bind(id);
                });
                q.push($tail).build_query_as().fetch_all(pool).await
            }
            Database::Postgres(pool) => {
                let mut q = sqlx::QueryBuilder::new($head);
                q.push_values($pairs, |mut row, &(account, id)| {
                    row.push_bind(account).push_bind(id);
                });
                q.push($tail).build_query_as().fetch_all(pool).await
            }
        }
    };
}

impl Database {
    /// The avatar route's rule for each (account, chat or user id), read from
    /// `chats.avatar_photo_id` and `avatar_history`. An id whose account has
    /// no recorded photo and whose newest sighting has no photo was removed,
    /// so nothing is served. Archives without these rows keep `Any`. When
    /// either read fails, no id may use any file: a failure is not an empty
    /// history.
    pub async fn avatar_photos(&self, pairs: &[(i32, i64)]) -> HashMap<(i32, i64), AvatarPhotos> {
        let mut rules = HashMap::new();
        if pairs.is_empty() {
            return rules;
        }
        let recorded: std::result::Result<Vec<(i32, i64, Option<i64>)>, _> = for_pairs!(
            self,
            pairs,
            "SELECT account_id,id,avatar_photo_id FROM chats WHERE (account_id,id) IN (",
            ")"
        );
        let sightings: std::result::Result<Vec<(i32, i64, Option<i64>)>, _> = for_pairs!(
            self,
            pairs,
            "SELECT account_id,chat_id,photo_id FROM avatar_history WHERE (account_id,chat_id) IN (",
            ") ORDER BY account_id, chat_id, seen_at DESC, id DESC"
        );
        let (Ok(recorded), Ok(sightings)) = (recorded, sightings) else {
            return pairs
                .iter()
                .map(|&key| (key, AvatarPhotos::Only(HashSet::new())))
                .collect();
        };
        let recorded: HashMap<_, _> = recorded
            .into_iter()
            .filter_map(|(account, id, photo)| Some(((account, id), photo?)))
            .collect();
        // Newest sighting first per key, then the photo ids it saw.
        let mut seen = HashMap::<(i32, i64), (Option<i64>, HashSet<i64>)>::new();
        for (account, id, photo) in sightings {
            seen.entry((account, id))
                .or_insert((photo, HashSet::new()))
                .1
                .extend(photo);
        }
        for &key in pairs {
            let rule = match (recorded.get(&key), seen.get(&key)) {
                (None, None) => AvatarPhotos::Any,
                (None, Some((None, _))) => AvatarPhotos::Only(HashSet::new()),
                (photo, sighted) => {
                    let mut only = sighted.map(|(_, s)| s.clone()).unwrap_or_default();
                    only.extend(photo);
                    AvatarPhotos::Only(only)
                }
            };
            rules.insert(key, rule);
        }
        rules
    }
}

#[cfg(test)]
mod avatar_tests {
    use super::AvatarPhotos;
    use std::collections::HashSet;

    #[test]
    fn avatar_rule_matches_the_served_files() {
        let any = AvatarPhotos::Any;
        assert!(any.allows("8.jpg", 8) && any.allows("8_45.jpg", 8));
        assert!(!any.allows("80_1.jpg", 8) && !any.allows("8_45.png", 8));
        let only = AvatarPhotos::Only(HashSet::from([45]));
        assert!(only.allows("8_45.jpg", 8));
        assert!(!only.allows("8.jpg", 8) && !only.allows("8_46.jpg", 8));
        assert!(!only.allows("8_045.jpg", 8) && !only.allows("8_+45.jpg", 8));
        assert!(!AvatarPhotos::Only(HashSet::new()).allows("8_45.jpg", 8));
    }
}

/// Normalize `DISPLAY_CHAT_IDS` against the archive's `chats` table.
///
/// A bare positive id `raw` is rewritten to its `-100`-prefixed channel form
/// only when no other form of the same number (neither `-raw` nor
/// `-1_000_000_000_000 - raw`) is already in `ids`, `raw` is absent from
/// `chats`, and the `-100`-prefixed form is present in `chats`.
pub async fn normalize_display_chat_ids(db: &Database, ids: &[i64]) -> sqlx::Result<Vec<i64>> {
    let mut normalized = ids.to_vec();
    for id in &mut normalized {
        let raw = *id;
        if raw > 0
            && let Some(marked) = (-1_000_000_000_000i64).checked_sub(raw)
            && !ids.contains(&marked)
            && raw.checked_neg().is_none_or(|neg| !ids.contains(&neg))
        {
            let replace: bool = match db {
                Database::Sqlite(pool) => sqlx::query_scalar(
                    "SELECT NOT EXISTS(SELECT 1 FROM chats WHERE id=$1) AND EXISTS(SELECT 1 FROM chats WHERE id=$2)",
                )
                .bind(raw)
                .bind(marked)
                .fetch_one(pool)
                .await?,
                Database::Postgres(pool) => sqlx::query_scalar(
                    "SELECT NOT EXISTS(SELECT 1 FROM chats WHERE id=$1) AND EXISTS(SELECT 1 FROM chats WHERE id=$2)",
                )
                .bind(raw)
                .bind(marked)
                .fetch_one(pool)
                .await?,
            };
            if replace {
                *id = marked;
            }
        }
    }
    Ok(normalized)
}
