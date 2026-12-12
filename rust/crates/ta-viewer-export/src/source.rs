//! One read transaction per response, with keyset pagination over parents.
//! All child queries are scoped to the same account, chat and page of ids.
use crate::message::{Parts, assemble};
use axum::body::Bytes;
use chrono::NaiveDateTime;
use jiff::civil::DateTime;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, Column, Postgres, Row, Sqlite, Transaction, TypeInfo, ValueRef};
use std::{collections::HashMap, io};
use ta_db::Database;
use ta_export::{ChatQuery, ChatSource, Rows};
use ta_scope::ChatScope;
use tokio::{runtime::Handle, sync::mpsc};

const PAGE: usize = 128;

pub(super) enum Snapshot {
    Sqlite(Transaction<'static, Sqlite>),
    Postgres(Transaction<'static, Postgres>),
}

enum Param {
    Number(i64),
    Text(String),
}

impl Snapshot {
    pub async fn begin(db: &Database) -> sqlx::Result<Self> {
        Ok(match db {
            Database::Sqlite(pool) => Self::Sqlite(pool.begin().await?),
            Database::Postgres(pool) => Self::Postgres(
                pool.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
                    .await?,
            ),
        })
    }

    pub async fn chat(
        &mut self,
        reference: &str,
        scope: &ChatScope,
    ) -> sqlx::Result<Option<Value>> {
        const SQL: &str = "SELECT account_id,id,ref,type,title,username FROM chats WHERE ref=$1";
        let mut rows = self.rows(SQL, &[Param::Text(reference.into())]).await?;
        Ok(rows.pop().filter(|row| {
            matches!((row["account_id"].as_i64(),row["id"].as_i64()), (Some(account),Some(id))
                if scope.allows(account,id,reference))
        }))
    }

    // Only static fragments and numbered parameter slots enter SQL text.
    async fn rows(&mut self, sql: &str, args: &[Param]) -> sqlx::Result<Vec<Value>> {
        macro_rules! fetch {
            ($tx:expr, $decode:expr) => {{
                let mut query = sqlx::query(AssertSqlSafe(sql.to_owned()));
                for arg in args {
                    query = match arg {
                        Param::Number(n) => query.bind(*n),
                        Param::Text(s) => query.bind(s),
                    };
                }
                query
                    .fetch_all(&mut **$tx)
                    .await?
                    .iter()
                    .map($decode)
                    .collect()
            }};
        }
        match self {
            Self::Sqlite(tx) => fetch!(tx, sqlite_row),
            Self::Postgres(tx) => fetch!(tx, postgres_row),
        }
    }

    async fn page(
        &mut self,
        query: ChatQuery,
        after: Option<i64>,
        render: bool,
    ) -> sqlx::Result<Vec<Value>> {
        let mut sql = String::from(
            "SELECT m.id,m.date,m.text,m.is_outgoing,m.reply_to_msg_id AS reply_to,
             m.sender_name,m.edit_date,m.edit_hide,m.is_deleted,m.deleted_at,m.raw_data,
             u.first_name,u.last_name,u.username",
        );
        if render {
            sql.push_str(",m.reply_to_text,m.is_pinned");
        }
        sql.push_str(
            " FROM messages m LEFT JOIN users u ON u.id=m.sender_id
            WHERE m.account_id=$1 AND m.chat_id=$2",
        );
        let mut args = vec![
            Param::Number(query.account_id),
            Param::Number(query.chat_id),
        ];
        if let Some(id) = after {
            // Look up the exact stored date, including SQLite's variable fractional precision.
            sql.push_str(
                " AND (m.date,m.id) > ((SELECT date FROM messages
                WHERE account_id=$1 AND chat_id=$2 AND id=$3),$3)",
            );
            args.push(Param::Number(id));
        }
        let mut timestamp = |dt: DateTime| {
            args.push(Param::Text(ta_export::timestamp_bound(dt, false)));
            let slot = format!("${}", args.len());
            match self {
                Self::Sqlite(_) => slot,
                Self::Postgres(_) => format!("CAST({slot} AS TIMESTAMP)"),
            }
        };
        if let Some(from) = query.from {
            sql.push_str(&format!(" AND m.date >= {}", timestamp(from)));
        }
        if let Some(to) = query.to {
            sql.push_str(&format!(" AND m.date < {}", timestamp(to)));
        }
        if let Some(changed) = query.changed_since {
            let since = timestamp(changed);
            sql.push_str(&format!(
                " AND (m.created_at >= {since} OR m.deleted_at >= {since}"
            ));
            for (table, column) in [
                ("message_versions", "captured_at"),
                ("media_versions", "captured_at"),
                ("message_snapshots", "observed_at"),
                ("reaction_history", "observed_at"),
            ] {
                sql.push_str(&format!(" OR EXISTS (SELECT 1 FROM {table} h
                    WHERE h.account_id=$1 AND h.chat_id=$2 AND h.message_id=m.id AND h.{column} >= {since})"));
            }
            sql.push(')');
        }
        sql.push_str(&format!(" ORDER BY m.date,m.id LIMIT {PAGE}"));
        let parents = self.rows(&sql, &args).await?;
        if parents.is_empty() {
            return Ok(parents);
        }

        args.truncate(2);
        let mut parts = HashMap::new();
        for row in &parents {
            let id = number(row, "id")?;
            args.push(Param::Number(id));
            parts.insert(id, Parts::default());
        }
        let slots = (3..=args.len())
            .map(|n| format!("${n}"))
            .collect::<Vec<_>>()
            .join(",");
        let scope = format!("account_id=$1 AND chat_id=$2 AND message_id IN ({slots})");
        let files = if render { ",file_path,downloaded" } else { "" };

        macro_rules! attach {
            ($field:ident, $sql:expr) => {
                for mut row in self.rows(&$sql, &args).await? {
                    let id = number(&row, "message_id")?;
                    row.as_object_mut().unwrap().shift_remove("message_id");
                    parts
                        .get_mut(&id)
                        .ok_or(sqlx::Error::RowNotFound)?
                        .$field
                        .push(row);
                }
            };
        }
        attach!(media, format!("SELECT message_id,id AS media_id,type,file_name,file_size,mime_type,width,height,duration{files}
            FROM media WHERE {scope} ORDER BY COALESCE(downloaded,0) DESC,id"));
        attach!(
            versions,
            format!(
                "SELECT message_id,text,date,captured_at,source,entities,rich_message
            FROM message_versions WHERE {scope} ORDER BY date,id"
            )
        );
        attach!(earlier, format!("SELECT message_id,media_id,type,file_name,file_size,mime_type,width,height,duration,date,captured_at,source
            FROM media_versions WHERE {scope} ORDER BY date,id"));
        attach!(
            history,
            format!(
                "SELECT message_id,emoji,count,previous_count,observed_at,source
            FROM reaction_history WHERE {scope} ORDER BY observed_at,id"
            )
        );
        attach!(
            snapshots,
            format!(
                "SELECT message_id,kind,payload,observed_at,source
            FROM message_snapshots WHERE {scope} ORDER BY id"
            )
        );
        attach!(transcripts, format!("SELECT t.id,t.account_id,t.media_id,t.content_hash,t.idempotency_key,t.source,
            t.engine_name,t.engine_version,t.preset,t.models,t.language,t.language_confidence,t.text,t.words,t.segments,
            t.confidence,t.duration_s,t.job_id,t.status,t.error,t.requested_at,t.completed_at,t.created_at,
            t.job_stored_at,t.diarize,t.options_tag,o.chat_id,o.message_id
            FROM media_transcripts t JOIN (
              SELECT account_id,chat_id,message_id,id AS media_id FROM media WHERE {scope}
              UNION ALL SELECT account_id,chat_id,message_id,media_id FROM media_versions WHERE {scope}
            ) o ON o.account_id=t.account_id AND o.media_id=t.media_id ORDER BY t.id DESC"));
        if render {
            attach!(reactions, format!("SELECT message_id,emoji,SUM(COALESCE(count,1)) AS count
                FROM reactions WHERE {scope} AND removed_at IS NULL GROUP BY message_id,emoji ORDER BY emoji"));
        }
        parents
            .into_iter()
            .map(|row| {
                let id = number(&row, "id")?;
                let items = parts.remove(&id).ok_or(sqlx::Error::RowNotFound)?;
                Ok(assemble(row, items, render))
            })
            .collect()
    }

    async fn finish(self) -> sqlx::Result<()> {
        match self {
            Self::Sqlite(tx) => tx.commit().await,
            Self::Postgres(tx) => tx.commit().await,
        }
    }
}

fn number(row: &Value, key: &str) -> sqlx::Result<i64> {
    row[key].as_i64().ok_or(sqlx::Error::RowNotFound)
}

fn iso(date: NaiveDateTime) -> Value {
    let format = if date.and_utc().timestamp_subsec_micros() == 0 {
        "%Y-%m-%dT%H:%M:%S"
    } else {
        "%Y-%m-%dT%H:%M:%S%.6f"
    };
    Value::String(date.format(format).to_string())
}

fn sqlite_row(row: &sqlx::sqlite::SqliteRow) -> sqlx::Result<Value> {
    let mut out = json!({});
    for (i, col) in row.columns().iter().enumerate() {
        let raw = row.try_get_raw(i)?;
        out[col.name()] = if raw.is_null() {
            Value::Null
        } else {
            match col.name() {
                "date" | "edit_date" | "deleted_at" | "created_at" | "captured_at"
                | "observed_at" | "requested_at" | "completed_at" | "job_stored_at" => {
                    iso(row.try_get(i)?)
                }
                "diarize" => Value::Bool(row.try_get(i)?),
                _ => match raw.type_info().name() {
                    "INTEGER" => json!(row.try_get::<i64, _>(i)?),
                    "REAL" => json!(row.try_get::<f64, _>(i)?),
                    _ => Value::String(row.try_get(i)?),
                },
            }
        }
    }
    Ok(out)
}

fn postgres_row(row: &sqlx::postgres::PgRow) -> sqlx::Result<Value> {
    let mut out = json!({});
    for (i, col) in row.columns().iter().enumerate() {
        out[col.name()] = if row.try_get_raw(i)?.is_null() {
            Value::Null
        } else {
            match col.type_info().name() {
                "INT4" => json!(row.try_get::<i32, _>(i)?),
                "INT8" => json!(row.try_get::<i64, _>(i)?),
                "BOOL" => Value::Bool(row.try_get(i)?),
                "FLOAT8" => json!(row.try_get::<f64, _>(i)?),
                "TIMESTAMP" => iso(row.try_get(i)?),
                _ => Value::String(row.try_get(i)?),
            }
        }
    }
    Ok(out)
}

pub(super) struct Source {
    snapshot: Option<Snapshot>,
    output: mpsc::Sender<Bytes>,
}

impl Source {
    pub fn new(snapshot: Snapshot, output: mpsc::Sender<Bytes>) -> Self {
        Self {
            snapshot: Some(snapshot),
            output,
        }
    }
}

impl ChatSource for Source {
    fn messages(&mut self, query: ChatQuery, render: bool) -> io::Result<Rows<'_>> {
        // Called only on the blocking writer thread. The iterator owns the
        // transaction, releasing it before HtmlExport starts emitting ZIP bytes.
        let runtime = Handle::current();
        let mut tx = self.snapshot.take();
        let mut page = Vec::new().into_iter();
        let mut after = None;
        Ok(Box::new(std::iter::from_fn(move || {
            if self.output.is_closed() {
                return Some(Err(io::ErrorKind::BrokenPipe.into()));
            }
            if let Some(row) = page.next() {
                return Some(Ok(row));
            }
            let mut snapshot = tx.take()?;
            let result = runtime.block_on(async {
                let rows = snapshot.page(query, after, render).await?;
                if rows.len() < PAGE {
                    snapshot.finish().await?;
                } else {
                    after = Some(number(rows.last().unwrap(), "id")?);
                    tx = Some(snapshot);
                }
                Ok::<_, sqlx::Error>(rows)
            });
            match result {
                Ok(rows) => {
                    page = rows.into_iter();
                    page.next().map(Ok)
                }
                Err(_) => Some(Err(io::Error::other("Archive read failed"))),
            }
        })))
    }
}
