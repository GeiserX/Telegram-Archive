//! Shared bind types and transaction boundaries for both archive schemas.
use chrono::{NaiveDateTime, Utc};
use jiff::civil::DateTime;
use sqlx::{Postgres, Sqlite, Transaction};
use std::time::Duration;
use ta_db::{Database, clean};
use ta_import::{Error, Result};

pub(crate) type Sql<T> = sqlx::Result<T>;

pub(crate) fn storage_error() -> Error {
    // Driver errors can contain private archive values.
    Error::Storage(Box::new(ta_db::Error::Sql))
}

pub(crate) fn checked<T, U: TryFrom<T>>(value: T) -> Sql<U> {
    U::try_from(value).map_err(|_| sqlx::Error::Protocol("archive number out of range".into()))
}

/// As 9.x, a row that PostgreSQL refuses is left out and the import goes on.
/// Only for a transaction with no other write: PostgreSQL then ends it empty.
pub(crate) fn unless_refused<T>(result: Sql<T>, left_out: T, what: &str) -> Sql<T> {
    let Some(code) = result.as_ref().err().and_then(clean::refusal) else {
        return result;
    };
    ta_say::say!(
        Warn,
        "telegram_import",
        "The database refused {what}: {code}"
    );
    Ok(left_out)
}

// SQLite DATETIME text as 9.x writes it; PostgreSQL uses native timestamps.
pub(crate) use ta_db::Stamp;

pub(crate) fn now() -> Stamp {
    Stamp(Utc::now().naive_utc())
}

pub(crate) fn from_civil(value: DateTime) -> Sql<Stamp> {
    value
        .to_string()
        .parse()
        .map(Stamp)
        .map_err(|_| sqlx::Error::Protocol("invalid archive timestamp".into()))
}

pub(crate) fn civil(value: NaiveDateTime) -> Sql<DateTime> {
    value
        .format("%FT%T%.6f")
        .to_string()
        .parse()
        .map_err(|_| sqlx::Error::Protocol("invalid civil timestamp".into()))
}

pub(crate) enum Tx {
    Lite(Transaction<'static, Sqlite>),
    Pg(Transaction<'static, Postgres>),
}

impl Tx {
    pub(crate) fn pg(&self) -> bool {
        matches!(self, Self::Pg(_))
    }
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
