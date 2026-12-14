// SPDX-License-Identifier: GPL-3.0-or-later
//! Page over parent messages in a single snapshot. Child reads use every
//! component of the parent key, even for an unfiltered recovery export.
use super::message::{Parts, assemble};
use chrono::NaiveDateTime;
use jiff::civil::DateTime;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, Column, Postgres, Row, Sqlite, Transaction, TypeInfo, ValueRef};
use std::{collections::HashMap, io};
use ta_db::Database;
use ta_export::{
    ChatQuery, ChatSource, Rows,
    backup::{BackupQuery, BackupSource, Statistics},
    cli::{ChatLookup, Lookup},
};
use tokio::runtime::Handle;

const PAGE: usize = 128;
type Key = (i64, i64, i64);

enum Snapshot {
    Sqlite(Transaction<'static, Sqlite>),
    Postgres(Transaction<'static, Postgres>),
}

enum Param {
    Number(i64),
    Text(String),
}

fn key(row: &Value, id: &str) -> sqlx::Result<Key> {
    let number = |name: &str| row[name].as_i64().ok_or(sqlx::Error::RowNotFound);
    Ok((number("account_id")?, number("chat_id")?, number(id)?))
}

fn read_error(_: sqlx::Error) -> io::Error {
    io::Error::other("Archive read failed")
}

#[derive(Clone, Copy)]
struct Selection {
    account: Option<i64>,
    chat: Option<i64>,
    from: Option<DateTime>,
    to: Option<DateTime>,
    changed: Option<DateTime>,
    render: bool,
}

impl Snapshot {
    // SQL fragments below are static column lists, operators and numbered
    // placeholders. All archive values and user input are bound.
    async fn rows(&mut self, sql: &str, args: &[Param], iso: bool) -> sqlx::Result<Vec<Value>> {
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
                    .map(|r| $decode(r, iso))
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
        filter: Selection,
        after: Option<Key>,
    ) -> sqlx::Result<(Vec<Value>, Option<Key>)> {
        let backup = filter.account.is_none();
        let mut sql = String::from(if backup {
            "SELECT m.id,m.chat_id,m.sender_id,m.sender_name,m.date,m.text,m.reply_to_msg_id,
             m.reply_to_top_id,m.reply_to_text,m.forward_from_id,m.edit_date,m.edit_hide,
             m.raw_data,m.created_at,m.is_outgoing,m.is_pinned,m.is_deleted,m.deleted_at,m.account_id
             FROM messages m WHERE TRUE"
        } else {
            "SELECT m.id,m.account_id,m.chat_id,m.date,m.text,m.is_outgoing,m.reply_to_msg_id,
             m.sender_name,m.edit_date,m.edit_hide,m.is_deleted,m.deleted_at,m.raw_data,
             m.reply_to_text,m.is_pinned,u.first_name,u.last_name,u.username
             FROM messages m LEFT JOIN users u ON u.id=m.sender_id WHERE TRUE"
        });
        let mut args = Vec::new();
        for (column, value) in [("account_id", filter.account), ("chat_id", filter.chat)] {
            if let Some(n) = value {
                args.push(Param::Number(n));
                sql.push_str(&format!(" AND m.{column}=${}", args.len()));
            }
        }
        if let Some((a, c, m)) = after {
            // Read the exact stored date so SQLite fractional precision
            // survives the page boundary, including tied dates across chats.
            let i = args.len() + 1;
            let (j, k) = (i + 1, i + 2);
            sql.push_str(&format!(" AND (m.date,m.account_id,m.chat_id,m.id) >
                 ((SELECT date FROM messages WHERE account_id=${i} AND chat_id=${j} AND id=${k}),${i},${j},${k})"));
            args.extend([a, c, m].map(Param::Number));
        }
        let sqlite = matches!(self, Self::Sqlite(_));
        let mut timestamp = |dt: DateTime, inclusive_end: bool| {
            args.push(Param::Text(ta_export::timestamp_bound(dt, inclusive_end)));
            let slot = format!("${}", args.len());
            if sqlite {
                slot
            } else {
                format!("CAST({slot} AS TIMESTAMP)")
            }
        };
        if let Some(from) = filter.from {
            sql.push_str(&format!(" AND m.date >= {}", timestamp(from, false)));
        }
        if let Some(to) = filter.to {
            let op = if backup { "<=" } else { "<" };
            sql.push_str(&format!(" AND m.date {op} {}", timestamp(to, backup)));
        }
        if let Some(changed) = filter.changed {
            let since = timestamp(changed, false);
            let keys = [
                ("messages", "id", "created_at"),
                ("messages", "id", "deleted_at"),
                ("message_versions", "message_id", "captured_at"),
                ("media_versions", "message_id", "captured_at"),
                ("message_snapshots", "message_id", "observed_at"),
                ("reaction_history", "message_id", "observed_at"),
            ]
            .map(|(table, id, time)| {
                format!("SELECT account_id,chat_id,{id} FROM {table} WHERE {time}>={since}")
            });
            // Separate INs let SQLite use each change-time index. PostgreSQL
            // can use one semi-join over the union.
            let join = if sqlite {
                ") OR (m.account_id,m.chat_id,m.id) IN ("
            } else {
                " UNION ALL "
            };
            sql.push_str(&format!(
                " AND ((m.account_id,m.chat_id,m.id) IN ({}))",
                keys.join(join)
            ));
        }
        sql.push_str(&format!(
            " ORDER BY m.date,m.account_id,m.chat_id,m.id LIMIT {PAGE}"
        ));
        let parents = self.rows(&sql, &args, !backup).await?;
        if parents.is_empty() {
            return Ok((parents, None));
        }

        // Save the cursor before removing account and chat from the public JSON.
        let next = parents
            .get(PAGE - 1)
            .map(|row| key(row, "id"))
            .transpose()?;
        let mut parts = HashMap::new();
        args.clear();
        let mut slots = Vec::new();
        for row in &parents {
            let (a, c, m) = key(row, "id")?;
            parts.insert((a, c, m), Parts::default());
            let i = args.len() + 1;
            slots.push(format!("(${i},${},${})", i + 1, i + 2));
            args.extend([a, c, m].map(Param::Number));
        }
        let scope = format!(
            "(account_id,chat_id,message_id) IN (VALUES {})",
            slots.join(",")
        );
        let files = if filter.render {
            ",file_path,downloaded"
        } else {
            ""
        };
        macro_rules! attach {
            ($field:ident, $sql:expr) => {
                for mut row in self.rows(&$sql, &args, !backup).await? {
                    let id = key(&row, "message_id")?;
                    let obj = row.as_object_mut().unwrap();
                    for name in ["account_id", "chat_id", "message_id"] {
                        obj.shift_remove(name);
                    }
                    parts
                        .get_mut(&id)
                        .ok_or(sqlx::Error::RowNotFound)?
                        .$field
                        .push(row);
                }
            };
        }
        attach!(media, format!("SELECT account_id,chat_id,message_id,id AS media_id,type,file_name,file_size,mime_type,width,height,duration{files}
            FROM media WHERE {scope} ORDER BY COALESCE(downloaded,0) DESC,id"));
        attach!(versions,format!("SELECT account_id,chat_id,message_id,text,date,captured_at,source,entities,rich_message
            FROM message_versions WHERE {scope} ORDER BY date,id"));
        attach!(earlier,format!("SELECT account_id,chat_id,message_id,media_id,type,file_name,file_size,mime_type,width,height,duration,date,captured_at,source
            FROM media_versions WHERE {scope} ORDER BY date,id"));
        attach!(
            history,
            format!(
                "SELECT account_id,chat_id,message_id,emoji,count,previous_count,observed_at,source
            FROM reaction_history WHERE {scope} ORDER BY observed_at,id"
            )
        );
        attach!(
            snapshots,
            format!(
                "SELECT account_id,chat_id,message_id,kind,payload,observed_at,source
            FROM message_snapshots WHERE {scope} ORDER BY id"
            )
        );
        if filter.render {
            attach!(reactions, format!("SELECT account_id,chat_id,message_id,emoji,SUM(COALESCE(count,1)) AS count
                FROM reactions WHERE {scope} AND removed_at IS NULL GROUP BY account_id,chat_id,message_id,emoji ORDER BY emoji"));
        }
        // Transcripts keep all three key fields and ISO dates in both formats.
        let transcripts = format!("SELECT t.id,t.account_id,t.media_id,t.content_hash,t.idempotency_key,t.source,
            t.engine_name,t.engine_version,t.preset,t.models,t.language,t.language_confidence,t.text,t.words,t.segments,
            t.confidence,t.duration_s,t.job_id,t.status,t.error,t.requested_at,t.completed_at,t.created_at,
            t.job_stored_at,t.diarize,t.options_tag,o.chat_id,o.message_id
            FROM media_transcripts t JOIN (
              SELECT account_id,chat_id,message_id,id AS media_id FROM media WHERE {scope}
              UNION ALL SELECT account_id,chat_id,message_id,media_id FROM media_versions WHERE {scope}
            ) o ON o.account_id=t.account_id AND o.media_id=t.media_id ORDER BY t.id DESC");
        for row in self.rows(&transcripts, &args, true).await? {
            parts
                .get_mut(&key(&row, "message_id")?)
                .ok_or(sqlx::Error::RowNotFound)?
                .transcripts
                .push(row);
        }
        let rows = parents
            .into_iter()
            .map(|row| {
                let items = parts
                    .remove(&key(&row, "id")?)
                    .ok_or(sqlx::Error::RowNotFound)?;
                Ok(assemble(row, items, backup, filter.render))
            })
            .collect::<sqlx::Result<Vec<_>>>()?;
        Ok((rows, next))
    }
}

fn datetime(date: NaiveDateTime, iso: bool) -> Value {
    let format = if date.and_utc().timestamp_subsec_micros() == 0 {
        "%Y-%m-%dT%H:%M:%S"
    } else {
        "%Y-%m-%dT%H:%M:%S%.6f"
    };
    let stamp = date.format(format).to_string();
    Value::String(if iso { stamp } else { stamp.replace('T', " ") })
}

fn sqlite_row(row: &sqlx::sqlite::SqliteRow, iso: bool) -> sqlx::Result<Value> {
    let mut out = json!({});
    for (i, col) in row.columns().iter().enumerate() {
        let raw = row.try_get_raw(i)?;
        out[col.name()] = if raw.is_null() {
            Value::Null
        } else {
            match col.name() {
                "account_deleted_at" | "updated_at" | "last_message_date" | "date"
                | "edit_date" | "deleted_at" | "created_at" | "captured_at" | "observed_at"
                | "requested_at" | "completed_at" | "job_stored_at" => {
                    datetime(row.try_get(i)?, iso)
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

fn postgres_row(row: &sqlx::postgres::PgRow, iso: bool) -> sqlx::Result<Value> {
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
                "TIMESTAMP" => datetime(row.try_get(i)?, iso),
                _ => Value::String(row.try_get(i)?),
            }
        }
    }
    Ok(out)
}

// The synchronous writer runs on spawn_blocking. The CLI's async task keeps
// the current-thread Tokio reactor running for these SQLx futures.
pub(super) struct Source(Option<Snapshot>);

impl Source {
    pub async fn begin(db: &Database) -> sqlx::Result<Self> {
        Ok(Self(Some(match db {
            Database::Sqlite(pool) => Snapshot::Sqlite(pool.begin().await?),
            Database::Postgres(pool) => Snapshot::Postgres(
                pool.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
                    .await?,
            ),
        })))
    }

    fn snapshot(&mut self) -> io::Result<&mut Snapshot> {
        self.0
            .as_mut()
            .ok_or_else(|| io::Error::other("Export snapshot closed"))
    }

    fn messages_pagewise(&mut self, filter: Selection) -> Rows<'_> {
        let mut page = Vec::new().into_iter();
        let mut after = None;
        let mut done = false;
        Box::new(std::iter::from_fn(move || {
            if let Some(row) = page.next() {
                return Some(Ok(row));
            }
            if done {
                return None;
            }
            done = true;
            let fetch = async {
                let tx = self.snapshot()?;
                let (rows, next) = tx.page(filter, after).await.map_err(read_error)?;
                if next.is_some() {
                    after = next;
                    done = false;
                } else if filter.account.is_some() {
                    // HTML streams its ZIP only after this snapshot closes.
                    self.0.take();
                }
                Ok::<_, io::Error>(rows)
            };
            match Handle::current().block_on(fetch) {
                Ok(rows) => {
                    page = rows.into_iter();
                    page.next().map(Ok)
                }
                Err(e) => Some(Err(e)),
            }
        }))
    }
}

impl ChatLookup for Source {
    fn find(&mut self, by: Lookup<'_>, account: Option<i64>) -> io::Result<Vec<Value>> {
        let (predicate, param) = match by {
            Lookup::Username(name) => ("LOWER(username)=$1", Param::Text(name.to_lowercase())),
            Lookup::Ref(reference) => ("ref=$1", Param::Text(reference.into())),
            Lookup::Id(id) => ("id=$1", Param::Number(id)),
        };
        let mut args = vec![param];
        let mut sql =
            format!("SELECT id,account_id,ref,type,title,username FROM chats WHERE {predicate}");
        if let Some(account) = account {
            sql.push_str(" AND account_id=$2");
            args.push(Param::Number(account));
        }
        sql.push_str(" ORDER BY account_id");
        Handle::current()
            .block_on(self.snapshot()?.rows(&sql, &args, true))
            .map_err(read_error)
    }
}

impl ChatSource for Source {
    fn messages(&mut self, query: ChatQuery, render: bool) -> io::Result<Rows<'_>> {
        Ok(self.messages_pagewise(Selection {
            account: Some(query.account_id),
            chat: Some(query.chat_id),
            from: query.from,
            to: query.to,
            changed: query.changed_since,
            render,
        }))
    }
}

impl BackupSource for Source {
    fn messages(&mut self, query: BackupQuery) -> io::Result<Rows<'_>> {
        Ok(self.messages_pagewise(Selection {
            account: None,
            chat: query.chat_id.filter(|id| *id != 0),
            from: query.start,
            to: query.end,
            changed: query.changed_since,
            render: false,
        }))
    }

    fn chats(&mut self) -> io::Result<Vec<Value>> {
        const SQL: &str = "SELECT id,account_id,ref,type,title,username,first_name,last_name,phone,description,
            participants_count,is_forum,is_archived,avatar_photo_id,account_deleted_at,
            last_synced_message_id,created_at,updated_at,
            (SELECT MAX(m.date) FROM messages m WHERE m.account_id=c.account_id AND m.chat_id=c.id) AS last_message_date
            FROM chats c ORDER BY last_message_date DESC NULLS LAST,id DESC,account_id DESC";
        let rows = Handle::current()
            .block_on(self.snapshot()?.rows(SQL, &[], false))
            .map_err(read_error)?;
        self.0.take();
        Ok(rows)
    }

    fn statistics(&mut self) -> io::Result<Statistics> {
        // The CLI's separate stats command owns cached statistics. The
        // recovery writer computes its own counts while spooling messages.
        Err(io::ErrorKind::Unsupported.into())
    }
}
