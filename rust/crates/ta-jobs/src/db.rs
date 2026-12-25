//! Both drivers accept the same static SQL with numbered bind parameters.
//! Keep driver errors (which can include archive contents) behind ta-db.
use sqlx::{Postgres, Sqlite, Transaction};
use ta_db::{Database, Result};

macro_rules! read {
    ($db:expr, $method:ident, $sql:expr $(, $arg:expr)* $(,)?) => {{
        match &$db {
            ta_db::Database::Sqlite(pool) => sqlx::query_as($sql)$(.bind($arg))*.$method(pool).await?,
            ta_db::Database::Postgres(pool) => sqlx::query_as($sql)$(.bind($arg))*.$method(pool).await?,
        }
    }};
}

// One write of the worker. It waits for a locked SQLite file as Tx::begin does.
macro_rules! run {
    ($db:expr, $sql:literal $(, $arg:expr)* $(,)?) => {{
        match &$db {
            ta_db::Database::Sqlite(pool) => {
                let mut tx = ta_db::begin_write(pool).await?;
                let done = sqlx::query($sql)$(.bind($arg))*.execute(&mut *tx).await?.rows_affected();
                tx.commit().await?;
                done
            }
            ta_db::Database::Postgres(pool) => sqlx::query($sql)$(.bind($arg))*.execute(pool).await?.rows_affected(),
        }
    }};
}

macro_rules! rows {
    ($tx:expr, $method:ident, $sql:expr $(, $arg:expr)* $(,)?) => {{
        match &mut $tx {
            $crate::db::Tx::Lite(t) => sqlx::query_as($sql)$(.bind($arg))*.$method(&mut **t).await?,
            $crate::db::Tx::Pg(t) => sqlx::query_as($sql)$(.bind($arg))*.$method(&mut **t).await?,
        }
    }};
}

pub(crate) use {read, rows, run};

pub(crate) enum Tx {
    Lite(Transaction<'static, Sqlite>),
    Pg(Transaction<'static, Postgres>),
}

impl Tx {
    /// Wait up to six times for a locked SQLite file, as 9.x does. An answer
    /// that is not stored is paid for again: its audio is sent a second time.
    pub async fn begin(db: &Database) -> Result<Self> {
        Ok(match db {
            Database::Sqlite(pool) => Self::Lite(ta_db::begin_write(pool).await?),
            Database::Postgres(pool) => Self::Pg(pool.begin().await?),
        })
    }

    // Serialize a viewer press with worker pickup, even before a transcript exists.
    pub async fn lock_media(&mut self, account: i64, id: &str) -> Result<()> {
        if let Self::Pg(tx) = self {
            sqlx::query("SELECT id FROM media WHERE account_id=$1 AND id=$2 FOR UPDATE")
                .bind(account)
                .bind(id)
                .execute(&mut **tx)
                .await?;
        }
        Ok(())
    }

    // The replay check and fan-out must see a previous delivery's commit.
    // A job can span accounts and has no single parent row to lock.
    pub async fn lock_job(&mut self, job: &str) -> Result<()> {
        if let Self::Pg(tx) = self {
            sqlx::query("SELECT pg_advisory_xact_lock(74102, hashtext($1))")
                .bind(job)
                .execute(&mut **tx)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn latest(&mut self, account: i64, id: &str) -> Result<Option<(i64, String)>> {
        Ok(rows!(
            *self,
            fetch_optional,
            "SELECT CAST(id AS BIGINT),status FROM media_transcripts
             WHERE account_id=$1 AND media_id=$2 ORDER BY id DESC LIMIT 1",
            account,
            id
        ))
    }

    pub(crate) async fn insert(
        &mut self,
        account: i64,
        id: &str,
        now: chrono::NaiveDateTime,
    ) -> Result<Option<i64>> {
        let row: Option<(i64,)> = rows!(
            *self,
            fetch_optional,
            "INSERT INTO media_transcripts (account_id,media_id,status,requested_at,created_at)
             VALUES ($1,$2,'queued',$3,$3) ON CONFLICT DO NOTHING RETURNING CAST(id AS BIGINT)",
            account,
            id,
            ta_db::Stamp(now)
        );
        Ok(row.map(|(id,)| id))
    }

    pub async fn commit(self) -> Result<()> {
        match self {
            Self::Lite(tx) => tx.commit().await?,
            Self::Pg(tx) => tx.commit().await?,
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Tx;
    use sqlx::SqlitePool;
    use ta_db::Database;

    // SQLite compares DATETIME as text. 9.x binds its 24-hour cutoff with six
    // fractional digits, so a request v10 wrote at that same instant must
    // store six digits too, or `2026-01-01 00:00:00` sorts before
    // `2026-01-01 00:00:00.000000` and drops out of the count.
    #[tokio::test]
    async fn a_request_at_the_cutoff_instant_counts_for_9x() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect(&format!("sqlite:///{}/archive.db", dir.path().display()))
            .await
            .unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        seed(pool).await;
        let at = chrono::DateTime::from_timestamp(1_800_000_000, 0)
            .unwrap()
            .naive_utc();
        let mut tx = Tx::begin(&db).await.unwrap();
        tx.insert(1, "m", at).await.unwrap().unwrap();
        tx.commit().await.unwrap();
        let stored: String =
            sqlx::query_scalar("SELECT CAST(requested_at AS TEXT) FROM media_transcripts")
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(stored, ta_db::Stamp(at).sqlite_text());
        let counted: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM media_transcripts WHERE requested_at >= $1")
                .bind(at.format("%F %T%.6f").to_string())
                .fetch_one(pool)
                .await
                .unwrap();
        assert_eq!(counted, 1, "stored {stored}");
    }

    async fn seed(pool: &SqlitePool) {
        sqlx::raw_sql(
            "INSERT OR IGNORE INTO accounts(id) VALUES (1);
             INSERT INTO chats(account_id,id,ref,type,last_synced_message_id)
               VALUES (1,1,'c1_1','private',1);
             INSERT INTO messages(account_id,id,chat_id,date,is_outgoing,is_pinned)
               VALUES (1,1,1,'2026-01-01 00:00:00.000000',0,0);
             INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded)
               VALUES (1,1,1,'m','voice',1);",
        )
        .execute(pool)
        .await
        .unwrap();
    }
}
