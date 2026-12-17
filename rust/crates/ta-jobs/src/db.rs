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

macro_rules! run {
    ($db:expr, $sql:literal $(, $arg:expr)* $(,)?) => {{
        match &$db {
            ta_db::Database::Sqlite(pool) => sqlx::query($sql)$(.bind($arg))*.execute(pool).await?.rows_affected(),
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
    pub async fn begin(db: &Database) -> Result<Self> {
        Ok(match db {
            Database::Sqlite(pool) => Self::Lite(pool.begin_with("BEGIN IMMEDIATE").await?),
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
            now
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
