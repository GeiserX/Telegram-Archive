use crate::{Database, Result};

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
