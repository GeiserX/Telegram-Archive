//! Shared bind types and transaction boundaries for both archive schemas.
use chrono::{NaiveDateTime, Utc};
use jiff::civil::DateTime;
use sqlx::{Encode, Postgres, Sqlite, Transaction, Type, encode::IsNull, error::BoxDynError};
use std::time::Duration;
use ta_db::Database;
use ta_import::{Error, Result};

pub(crate) type Sql<T> = sqlx::Result<T>;

pub(crate) fn storage_error() -> Error {
    // Driver errors can contain private archive values.
    Error::Storage(Box::new(ta_db::Error::Sql))
}

pub(crate) fn checked<T, U: TryFrom<T>>(value: T) -> Sql<U> {
    U::try_from(value).map_err(|_| sqlx::Error::Protocol("archive number out of range".into()))
}

// Python compares SQLite DATETIME values lexically including six decimal
// places. PostgreSQL uses native timestamp parameters.
#[derive(Clone, Copy)]
pub(crate) struct Stamp(pub NaiveDateTime);

impl Stamp {
    pub fn now() -> Self {
        Self(Utc::now().naive_utc())
    }

    pub fn from_civil(value: DateTime) -> Sql<Self> {
        value
            .to_string()
            .parse()
            .map(Self)
            .map_err(|_| sqlx::Error::Protocol("invalid archive timestamp".into()))
    }
}

pub(crate) fn civil(value: NaiveDateTime) -> Sql<DateTime> {
    value
        .format("%FT%T%.6f")
        .to_string()
        .parse()
        .map_err(|_| sqlx::Error::Protocol("invalid civil timestamp".into()))
}

impl<DB: sqlx::Database> Type<DB> for Stamp
where
    NaiveDateTime: Type<DB>,
{
    fn type_info() -> DB::TypeInfo {
        <NaiveDateTime as Type<DB>>::type_info()
    }
}
impl Encode<'_, Sqlite> for Stamp {
    fn encode_by_ref(
        &self,
        buf: &mut sqlx::sqlite::SqliteArgumentsBuffer,
    ) -> std::result::Result<IsNull, BoxDynError> {
        Encode::<Sqlite>::encode(self.0.format("%F %T%.6f").to_string(), buf)
    }
}
impl Encode<'_, Postgres> for Stamp {
    fn encode_by_ref(
        &self,
        buf: &mut sqlx::postgres::PgArgumentBuffer,
    ) -> std::result::Result<IsNull, BoxDynError> {
        Encode::<Postgres>::encode(self.0, buf)
    }
}

pub(crate) enum Tx {
    Lite(Transaction<'static, Sqlite>),
    Pg(Transaction<'static, Postgres>),
}

// Both drivers understand numbered parameters. Keep all SQL static.
macro_rules! execute {
    ($tx:expr, $sql:literal $(,$arg:expr)* $(,)?) => {{
        match &mut *$tx {
            $crate::db::Tx::Lite(t) => sqlx::query($sql)$(.bind($arg))*.execute(&mut **t).await?.rows_affected(),
            $crate::db::Tx::Pg(t) => sqlx::query($sql)$(.bind($arg))*.execute(&mut **t).await?.rows_affected(),
        }
    }};
}

macro_rules! rows {
    ($tx:expr, $method:ident, $sql:literal $(,$arg:expr)* $(,)?) => {{
        match &mut *$tx {
            $crate::db::Tx::Lite(t) => sqlx::query_as($sql)$(.bind($arg))*.$method(&mut **t).await?,
            $crate::db::Tx::Pg(t) => sqlx::query_as($sql)$(.bind($arg))*.$method(&mut **t).await?,
        }
    }};
}

pub(crate) use {execute, rows};

async fn begin(db: &Database, write: bool) -> Sql<Tx> {
    Ok(match db {
        Database::Sqlite(pool) if write => Tx::Lite(pool.begin_with("BEGIN IMMEDIATE").await?),
        Database::Sqlite(pool) => Tx::Lite(pool.begin().await?),
        Database::Postgres(pool) => Tx::Pg(pool.begin().await?),
    })
}

pub(crate) async fn transaction<T>(
    db: &Database,
    write: bool,
    op: impl AsyncFn(&mut Tx) -> Sql<T>,
) -> Result<T> {
    for attempt in 0..=5 {
        let result = async {
            let mut tx = begin(db, write).await?;
            let value = op(&mut tx).await?;
            Ok::<_, sqlx::Error>((tx, value))
        }
        .await;
        match result {
            Ok((tx, value)) => {
                // Do not replay a commit with an ambiguous outcome.
                match tx {
                    Tx::Lite(t) => t.commit().await,
                    Tx::Pg(t) => t.commit().await,
                }
                .map_err(|_| storage_error())?;
                return Ok(value);
            }
            Err(error) => {
                let message = error.to_string().to_lowercase();
                if !write
                    || attempt == 5
                    || !(message.contains("locked") || message.contains("connection"))
                {
                    return Err(storage_error());
                }
                tokio::time::sleep(Duration::from_millis(100 << attempt)).await;
            }
        }
    }
    Err(storage_error())
}
