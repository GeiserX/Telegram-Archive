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
        if !sqlx::query_scalar::<_, bool>(ANY)
            .fetch_one(&mut *tx)
            .await?
        {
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
}

/// Which cached avatar files the avatar route may serve for one account's
/// chat or user. The folder is shared by every account, so once the account
/// recorded a photo (`chats.avatar_photo_id`) or has any `avatar_history`
/// sighting for the id, only photos this account saw count, and the bare
/// legacy `{id}.jpg` does not. An id with no record and no sighting keeps the
/// newest-file fallback over `{id}.jpg` and `{id}_*.jpg`.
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
            Self::Only(photos) => stem
                .strip_prefix(&format!("{id}_"))
                .and_then(|photo| photo.parse().ok())
                .is_some_and(|photo| photos.contains(&photo)),
        }
    }
}

impl Database {
    /// The avatar rule for each (account, id, recorded photo id). Archives
    /// without avatar_history have no sightings, so only the recorded id
    /// narrows the rule there.
    pub async fn avatar_photos(
        &self,
        chats: &[(i32, i64, Option<i64>)],
    ) -> HashMap<(i32, i64), AvatarPhotos> {
        let pairs: Vec<(i32, i64)> = chats.iter().map(|&(a, id, _)| (a, id)).collect();
        let sightings = self.avatar_sightings(&pairs).await.unwrap_or_default();
        let mut seen = HashMap::<(i32, i64), HashSet<i64>>::new();
        for (account, chat, photo) in sightings {
            seen.entry((account, chat)).or_default().extend(photo);
        }
        chats
            .iter()
            .map(|&(account, id, recorded)| {
                let rule = match (recorded, seen.get(&(account, id))) {
                    (None, None) => AvatarPhotos::Any,
                    (recorded, photos) => {
                        let mut only = photos.cloned().unwrap_or_default();
                        only.extend(recorded);
                        AvatarPhotos::Only(only)
                    }
                };
                ((account, id), rule)
            })
            .collect()
    }

    async fn avatar_sightings(&self, pairs: &[(i32, i64)]) -> Result<Vec<(i32, i64, Option<i64>)>> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        const HEAD: &str = "SELECT account_id,chat_id,photo_id FROM avatar_history
             WHERE (account_id,chat_id) IN (";
        Ok(match self {
            Database::Sqlite(pool) => {
                let mut q = sqlx::QueryBuilder::new(HEAD);
                q.push_values(pairs, |mut row, &(account, id)| {
                    row.push_bind(account).push_bind(id);
                });
                q.push(")").build_query_as().fetch_all(pool).await?
            }
            Database::Postgres(pool) => {
                let mut q = sqlx::QueryBuilder::new(HEAD);
                q.push_values(pairs, |mut row, &(account, id)| {
                    row.push_bind(account).push_bind(id);
                });
                q.push(")").build_query_as().fetch_all(pool).await?
            }
        })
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
        assert!(!AvatarPhotos::Only(HashSet::new()).allows("8_45.jpg", 8));
    }
}
