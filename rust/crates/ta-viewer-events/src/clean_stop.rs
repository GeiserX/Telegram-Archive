//! Push subscriptions survive a restart only when the viewer stopped cleanly
//! and nothing has written the sign-in or push tables since. A clean stop
//! stores a digest of those tables. The next start keeps the subscriptions
//! only when that digest is still there and still matches, and clears them
//! otherwise: the first start after an upgrade, a start after another program
//! wrote these tables, a start after a crash, or a second viewer on the same
//! archive. Browsers subscribe again when the app is opened.

use sha2::{Digest, Sha256};
use sqlx::{Column, Row, TypeInfo, ValueRef, postgres::PgRow, sqlite::SqliteRow};
use ta_db::{Database, Stamp};

/// The metadata key that holds the digest from a clean stop until the next
/// start reads and removes it.
pub const KEY: &str = "viewer_clean_stop";

/// Every column of every row, in primary-key order.
fn tables() -> &'static [(&'static str, &'static str)] {
    &[
        (
            "viewer_accounts",
            "SELECT * FROM viewer_accounts ORDER BY id",
        ),
        ("viewer_tokens", "SELECT * FROM viewer_tokens ORDER BY id"),
        (
            "push_subscriptions",
            "SELECT * FROM push_subscriptions ORDER BY id",
        ),
    ]
}

/// No other transaction can write these tables until this one commits. The
/// order matches the admin writes, which change an account or a link before
/// they remove its subscriptions.
fn lock() -> &'static str {
    "LOCK TABLE viewer_accounts, viewer_tokens, push_subscriptions \
     IN SHARE ROW EXCLUSIVE MODE"
}

const READ: &str = "SELECT value FROM metadata WHERE key = $1";
const REMOVE: &str = "DELETE FROM metadata WHERE key = $1";
const STORE: &str = "INSERT INTO metadata (key, value) VALUES ($1, $2) \
    ON CONFLICT (key) DO UPDATE SET value = excluded.value";

/// One stored value, reduced to the same form on both engines.
enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Bytes(Vec<u8>),
}

fn put(hash: &mut Sha256, tag: u8, bytes: &[u8]) {
    hash.update([tag]);
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

impl Value {
    fn add(&self, hash: &mut Sha256) {
        match self {
            Self::Null => put(hash, b'N', &[]),
            Self::Integer(v) => put(hash, b'I', &v.to_le_bytes()),
            Self::Real(v) => put(hash, b'F', &v.to_bits().to_le_bytes()),
            Self::Text(v) => put(hash, b'S', v.as_bytes()),
            Self::Bytes(v) => put(hash, b'B', v),
        }
    }
}

fn unsupported(kind: &str) -> sqlx::Error {
    sqlx::Error::Decode(format!("unsupported column type {kind}").into())
}

// SQLite reports the type of the stored value, not of the column.
fn sqlite_value(row: &SqliteRow, i: usize) -> sqlx::Result<Value> {
    let kind = {
        let raw = row.try_get_raw(i)?;
        if raw.is_null() {
            return Ok(Value::Null);
        }
        raw.type_info().name().to_owned()
    };
    Ok(match kind.as_str() {
        "INTEGER" => Value::Integer(row.try_get_unchecked(i)?),
        "REAL" => Value::Real(row.try_get_unchecked(i)?),
        "TEXT" => Value::Text(row.try_get_unchecked(i)?),
        "BLOB" => Value::Bytes(row.try_get_unchecked(i)?),
        other => return Err(unsupported(other)),
    })
}

// A timestamp becomes the text SQLite stores for it, and a flag 0 or 1.
fn postgres_value(row: &PgRow, i: usize) -> sqlx::Result<Value> {
    let kind = {
        let raw = row.try_get_raw(i)?;
        if raw.is_null() {
            return Ok(Value::Null);
        }
        raw.type_info().name().to_owned()
    };
    Ok(match kind.as_str() {
        "INT2" => Value::Integer(row.try_get::<i16, _>(i)?.into()),
        "INT4" => Value::Integer(row.try_get::<i32, _>(i)?.into()),
        "INT8" => Value::Integer(row.try_get(i)?),
        "BOOL" => Value::Integer(row.try_get::<bool, _>(i)?.into()),
        "FLOAT4" => Value::Real(row.try_get::<f32, _>(i)?.into()),
        "FLOAT8" => Value::Real(row.try_get(i)?),
        "TEXT" | "VARCHAR" | "BPCHAR" | "NAME" => Value::Text(row.try_get(i)?),
        "TIMESTAMP" => Value::Text(Stamp(row.try_get(i)?).sqlite_text()),
        "BYTEA" => Value::Bytes(row.try_get(i)?),
        other => return Err(unsupported(other)),
    })
}

macro_rules! digest {
    ($conn:expr, $value:ident) => {{
        let mut hash = Sha256::new();
        hash.update(b"viewer clean stop 1");
        let mut result = Ok(());
        for &(table, select) in tables() {
            put(&mut hash, b'T', table.as_bytes());
            for row in sqlx::query(select).fetch_all(&mut *$conn).await? {
                hash.update([b'R']);
                for (i, column) in row.columns().iter().enumerate() {
                    put(&mut hash, b'C', column.name().as_bytes());
                    match $value(&row, i) {
                        Ok(value) => value.add(&mut hash),
                        Err(error) => result = Err(error),
                    }
                }
            }
        }
        result.map(|()| {
            hash.finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        })
    }};
}

/// Run before the viewer serves anything or delivers a push. Clear every push
/// subscription unless the stored digest matches, then remove the digest, all
/// in one committed transaction, so a crash after this start clears them
/// again. Returns how many subscriptions were cleared.
pub async fn settle(db: &Database) -> sqlx::Result<u64> {
    macro_rules! run {
        ($tx:ident, $value:ident) => {{
            let stored: Option<String> = sqlx::query_scalar(READ)
                .bind(KEY)
                .fetch_optional(&mut *$tx)
                .await?;
            // A value this cannot read leaves nothing to compare: clear.
            let current: sqlx::Result<String> = digest!($tx, $value);
            let kept = matches!((stored, current), (Some(a), Ok(b)) if a == b);
            let cleared = if kept {
                0
            } else {
                sqlx::query("DELETE FROM push_subscriptions")
                    .execute(&mut *$tx)
                    .await?
                    .rows_affected()
            };
            sqlx::query(REMOVE).bind(KEY).execute(&mut *$tx).await?;
            $tx.commit().await?;
            Ok(cleared)
        }};
    }
    match db {
        Database::Sqlite(pool) => {
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
            run!(tx, sqlite_value)
        }
        Database::Postgres(pool) => {
            let mut tx = pool.begin().await?;
            sqlx::query(lock()).execute(&mut *tx).await?;
            run!(tx, postgres_value)
        }
    }
}

/// Run at a clean stop, after push delivery has stopped and the requests have
/// drained or their time is up. A request that is still open and changes these
/// tables after the digest makes [settle] clear the subscriptions.
pub async fn record(db: &Database) -> sqlx::Result<()> {
    macro_rules! run {
        ($tx:ident, $value:ident) => {{
            let current: String = digest!($tx, $value)?;
            sqlx::query(STORE)
                .bind(KEY)
                .bind(current)
                .execute(&mut *$tx)
                .await?;
            $tx.commit().await?;
            Ok(())
        }};
    }
    match db {
        Database::Sqlite(pool) => {
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
            run!(tx, sqlite_value)
        }
        Database::Postgres(pool) => {
            let mut tx = pool.begin().await?;
            sqlx::query(lock()).execute(&mut *tx).await?;
            run!(tx, postgres_value)
        }
    }
}

/// The digest a clean stop would store now.
#[cfg(test)]
pub(crate) async fn digest(db: &Database) -> sqlx::Result<String> {
    match db {
        Database::Sqlite(pool) => {
            let mut conn = pool.acquire().await?;
            digest!(conn, sqlite_value)
        }
        Database::Postgres(pool) => {
            let mut conn = pool.acquire().await?;
            digest!(conn, postgres_value)
        }
    }
}
