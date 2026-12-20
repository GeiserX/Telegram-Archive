//! Only static SQL fragments and numbered placeholders go into statement text.
//! Both SQLx drivers understand $N, including repeated parameters.
use crate::{Chat, Error, Result};
use chrono::NaiveDateTime;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, Column, Row, TypeInfo, ValueRef};
use ta_db::Database;

enum Bind {
    Id(i64),
    Text(String),
    Date(NaiveDateTime),
}

#[derive(Default)]
pub(crate) struct Args(Vec<Bind>);

impl Args {
    pub fn scoped(chat: &Chat) -> Self {
        Self(vec![Bind::Id(chat.account), Bind::Id(chat.id)])
    }
    fn add(&mut self, arg: Bind) -> String {
        self.0.push(arg);
        format!("${}", self.0.len())
    }
    pub fn id(&mut self, id: i64) -> String {
        self.add(Bind::Id(id))
    }
    pub fn text(&mut self, text: impl Into<String>) -> String {
        self.add(Bind::Text(text.into()))
    }
    pub fn date(&mut self, date: NaiveDateTime) -> String {
        self.add(Bind::Date(date))
    }
    pub fn ids(&mut self, ids: &[i64]) -> String {
        ids.iter()
            .map(|&id| self.id(id))
            .collect::<Vec<_>>()
            .join(",")
    }
    pub fn texts(&mut self, values: &[&str]) -> String {
        values
            .iter()
            .map(|&value| self.text(value))
            .collect::<Vec<_>>()
            .join(",")
    }
    pub async fn rows(self, db: &Database, sql: impl Into<String>) -> Result<Vec<Value>> {
        let sql = AssertSqlSafe(sql.into());
        match db {
            Database::Sqlite(pool) => {
                let mut q = sqlx::query(sql);
                for arg in self.0 {
                    q = match arg {
                        Bind::Id(n) => q.bind(n),
                        Bind::Text(s) => q.bind(s),
                        // The shortest spelling sorts before all zero-padded
                        // equivalents, including at a half-open day boundary.
                        Bind::Date(d) => {
                            let stamp = d.format("%F %T%.6f").to_string();
                            q.bind(stamp.trim_end_matches('0').trim_end_matches('.').to_owned())
                        }
                    };
                }
                q.fetch_all(pool).await?.iter().map(sqlite_row).collect()
            }
            Database::Postgres(pool) => {
                let mut q = sqlx::query(sql);
                for arg in self.0 {
                    q = match arg {
                        Bind::Id(n) => q.bind(n),
                        Bind::Text(s) => q.bind(s),
                        Bind::Date(d) => q.bind(d),
                    };
                }
                q.fetch_all(pool).await?.iter().map(pg_row).collect()
            }
        }
    }
}

fn timestamp(dt: NaiveDateTime) -> Value {
    let format = if dt.and_utc().timestamp_subsec_micros() == 0 {
        "%Y-%m-%dT%H:%M:%S"
    } else {
        "%Y-%m-%dT%H:%M:%S%.6f"
    };
    Value::String(dt.format(format).to_string())
}

// Project only columns explicitly named in each query. SQLite's dynamic
// types and PostgreSQL's int4/int8 distinction stay local to this module.
fn sqlite_row(row: &sqlx::sqlite::SqliteRow) -> Result<Value> {
    let mut out = json!({});
    for (i, col) in row.columns().iter().enumerate() {
        let raw = row.try_get_raw(i)?;
        out[col.name()] = if raw.is_null() {
            Value::Null
        } else if matches!(
            col.name(),
            "date"
                | "edit_date"
                | "created_at"
                | "deleted_at"
                | "sender_account_deleted_at"
                | "observed_at"
                | "removed_at"
                | "captured_at"
                | "first_seen"
                | "requested_at"
                | "completed_at"
        ) {
            timestamp(row.try_get(i)?)
        } else {
            match raw.type_info().name() {
                "INTEGER" => json!(row.try_get::<i64, _>(i)?),
                "REAL" => json!(row.try_get::<f64, _>(i)?),
                _ => Value::String(row.try_get(i)?),
            }
        };
    }
    Ok(out)
}

fn pg_row(row: &sqlx::postgres::PgRow) -> Result<Value> {
    let mut out = json!({});
    for (i, col) in row.columns().iter().enumerate() {
        out[col.name()] = if row.try_get_raw(i)?.is_null() {
            Value::Null
        } else {
            match col.type_info().name() {
                "INT4" => json!(row.try_get::<i32, _>(i)?),
                "INT8" => json!(row.try_get::<i64, _>(i)?),
                "FLOAT8" => json!(row.try_get::<f64, _>(i)?),
                "TIMESTAMP" => timestamp(row.try_get(i)?),
                _ => Value::String(row.try_get(i)?),
            }
        };
    }
    Ok(out)
}

pub fn number(row: &Value, key: &str) -> Result<i64> {
    row[key].as_i64().ok_or(Error::internal())
}
