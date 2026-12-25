//! One read transaction per response, with keyset pagination over parents.
//! All child queries are scoped to the same account, chat and page of ids.
use crate::message::{Parts, assemble};
use axum::body::Bytes;
use chrono::NaiveDateTime;
use jiff::civil::DateTime;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, Column, Postgres, Row, Sqlite, Transaction, TypeInfo, ValueRef};
use std::{collections::HashMap, io};
use ta_db::{Database, SenderSource};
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
        sender: SenderSource,
    ) -> sqlx::Result<Vec<Value>> {
        let mut sql = String::from(
            "SELECT m.id,m.date,m.text,m.is_outgoing,m.reply_to_msg_id AS reply_to,
             m.sender_name,m.edit_date,m.edit_hide,m.is_deleted,m.deleted_at,m.raw_data,
             u.first_name,u.last_name,u.username",
        );
        if render {
            sql.push_str(",m.reply_to_text,m.is_pinned");
        }
        sql.push_str(&format!(
            " FROM messages m {}
            WHERE m.account_id=$1 AND m.chat_id=$2",
            sender.join("m")
        ));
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
        for mut row in self
            .transcripts(query.account_id, query.chat_id, &parts)
            .await?
        {
            let id = number(&row, "message_id")?;
            row.as_object_mut().unwrap().shift_remove("message_id");
            parts
                .get_mut(&id)
                .ok_or(sqlx::Error::RowNotFound)?
                .transcripts
                .push(row);
        }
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

    // Each owning media row, current or earlier, gets its own copy, as the
    // old join of media_transcripts to the page's media did. Looking them up
    // by the media ids already read keeps SQLite on the (account_id,
    // media_id) index instead of every transcript of the account on every
    // page (#879).
    async fn transcripts(
        &mut self,
        account: i64,
        chat: i64,
        parts: &HashMap<i64, Parts>,
    ) -> sqlx::Result<Vec<Value>> {
        let mut owners: HashMap<String, Vec<i64>> = HashMap::new();
        for (&message, items) in parts {
            for item in items.media.iter().chain(&items.earlier) {
                let media = item["media_id"].as_str().ok_or(sqlx::Error::RowNotFound)?;
                owners.entry(media.to_owned()).or_default().push(message);
            }
        }
        if owners.is_empty() {
            return Ok(Vec::new());
        }
        // PAGE caps messages, not their media history. Each query binds the
        // account and a bounded share of media ids, well below SQLite's
        // 32766 and PostgreSQL's 65535 binds, and the shares merge newest
        // first. A transcript has one media id, so no row comes back twice.
        let media = owners.keys().collect::<Vec<_>>();
        let mut found = Vec::new();
        for share in media.chunks(MEDIA_PER_QUERY) {
            let mut keys = vec![Param::Number(account)];
            keys.extend(share.iter().map(|media| Param::Text((*media).clone())));
            found.extend(self.rows(&transcript_sql(keys.len()), &keys).await?);
        }
        found.sort_by_key(|row| std::cmp::Reverse(row["id"].as_i64()));
        let mut out = Vec::new();
        for row in found {
            let found = row["media_id"].as_str().and_then(|media| owners.get(media));
            for &message in found.ok_or(sqlx::Error::RowNotFound)? {
                let mut row = row.clone();
                row["chat_id"] = json!(chat);
                row["message_id"] = json!(message);
                out.push(row);
            }
        }
        Ok(out)
    }

    async fn finish(self) -> sqlx::Result<()> {
        match self {
            Self::Sqlite(tx) => tx.commit().await,
            Self::Postgres(tx) => tx.commit().await,
        }
    }
}

/// The media ids one transcript query binds. Tests use 2, so the shapes of a
/// page already span several queries.
const MEDIA_PER_QUERY: usize = if cfg!(test) { 2 } else { 1000 };

/// Every transcript of account `$1` whose media id is one of `$2..=$last`,
/// newest first. Both columns lead ix_media_transcripts_account_media.
fn transcript_sql(last: usize) -> String {
    let slots = (2..=last).map(|n| format!("${n}")).collect::<Vec<_>>();
    format!(
        "SELECT t.id,t.account_id,t.media_id,t.content_hash,t.idempotency_key,t.source,
            t.engine_name,t.engine_version,t.preset,t.models,t.language,t.language_confidence,t.text,t.words,t.segments,
            t.confidence,t.duration_s,t.job_id,t.status,t.error,t.requested_at,t.completed_at,t.created_at,
            t.job_stored_at,t.diarize,t.options_tag
            FROM media_transcripts t WHERE t.account_id=$1 AND t.media_id IN ({})
            ORDER BY t.id DESC",
        slots.join(",")
    )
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
    sender: SenderSource,
}

impl Source {
    pub fn new(snapshot: Snapshot, output: mpsc::Sender<Bytes>, sender: SenderSource) -> Self {
        Self {
            snapshot: Some(snapshot),
            output,
            sender,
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
        let sender = self.sender;
        Ok(Box::new(std::iter::from_fn(move || {
            if self.output.is_closed() {
                return Some(Err(io::ErrorKind::BrokenPipe.into()));
            }
            if let Some(row) = page.next() {
                return Some(Ok(row));
            }
            let mut snapshot = tx.take()?;
            let result = runtime.block_on(async {
                let rows = snapshot.page(query, after, render, sender).await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    // Page: messages 1-4 of account 2, chat -7. Message 1 has two media and
    // an earlier one; message 2 has media "c" both current and earlier;
    // "shared" is current on 3 and earlier on 4. Off-page, other-chat,
    // other-account and ownerless transcripts must stay out.
    const SEED: &str = "
INSERT INTO accounts(id,label) VALUES(2,'second');
INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
 (1,-7,'one','group',0),(2,-7,'two','group',0),(2,-8,'three','group',0);
INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned) VALUES
 (1,-7,1,'2025-01-01 00:00:00',0,0),(2,-8,1,'2025-01-01 00:00:00',0,0),
 (2,-7,1,'2025-01-01 00:00:01',0,0),(2,-7,2,'2025-01-01 00:00:02',0,0),
 (2,-7,3,'2025-01-01 00:00:03',0,0),(2,-7,4,'2025-01-01 00:00:04',0,0),
 (2,-7,5,'2025-01-01 00:00:05',0,0);
INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded) VALUES
 (2,-7,1,'a','voice',1),(2,-7,1,'b','voice',0),(2,-7,2,'c','voice',1),
 (2,-7,3,'shared','voice',1),(2,-7,5,'off','voice',1),(1,-7,1,'a','voice',1),
 (2,-8,1,'z','voice',1);
INSERT INTO media_versions(account_id,chat_id,message_id,media_id,downloaded,date,captured_at) VALUES
 (2,-7,1,'old',1,'2025-01-01 00:00:01','2025-01-02 00:00:00'),
 (2,-7,2,'c',1,'2025-01-01 00:00:02','2025-01-02 00:00:00'),
 (2,-7,4,'shared',1,'2025-01-01 00:00:04','2025-01-02 00:00:00');
INSERT INTO media_transcripts(account_id,media_id,job_id,status,requested_at,created_at,text,words,diarize) VALUES
 (2,'a','j1','done','2025-01-03 00:00:00','2025-01-03 00:00:00','a first','[1]',TRUE),
 (2,'old','j2','failed','2025-01-03 00:00:00','2025-01-03 00:00:00',NULL,NULL,NULL),
 (2,'c','j3','done','2025-01-03 00:00:00','2025-01-03 00:00:00','c','[]',FALSE),
 (2,'shared','j4','done','2025-01-03 00:00:00','2025-01-03 00:00:00','shared',NULL,NULL),
 (2,'off','j5','done','2025-01-03 00:00:00','2025-01-03 00:00:00','off',NULL,NULL),
 (1,'a','j6','done','2025-01-03 00:00:00','2025-01-03 00:00:00','other account',NULL,NULL),
 (2,'z','j7','done','2025-01-03 00:00:00','2025-01-03 00:00:00','other chat',NULL,NULL),
 (2,'gone','j8','done','2025-01-03 00:00:00','2025-01-03 00:00:00','no owner',NULL,NULL),
 (2,'a','j9','done','2025-01-04 00:00:00','2025-01-04 00:00:00','a second','[2]',NULL);";

    // The lookup this crate used before #879.
    const LEGACY: &str = "SELECT t.id,t.account_id,t.media_id,t.content_hash,t.idempotency_key,t.source,
        t.engine_name,t.engine_version,t.preset,t.models,t.language,t.language_confidence,t.text,t.words,t.segments,
        t.confidence,t.duration_s,t.job_id,t.status,t.error,t.requested_at,t.completed_at,t.created_at,
        t.job_stored_at,t.diarize,t.options_tag,o.chat_id,o.message_id
        FROM media_transcripts t JOIN (
          SELECT account_id,chat_id,message_id,id AS media_id FROM media WHERE {scope}
          UNION ALL SELECT account_id,chat_id,message_id,media_id FROM media_versions WHERE {scope}
        ) o ON o.account_id=t.account_id AND o.media_id=t.media_id ORDER BY t.id DESC";
    const SCOPE: &str = "account_id=$1 AND chat_id=$2 AND message_id IN ($3,$4,$5,$6)";

    async fn sqlite() -> Database {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::raw_sql(SEED).execute(pool).await.unwrap();
        db
    }

    // Per message, in page order, as exact JSON text so key order counts.
    fn by_message(rows: Vec<Value>) -> BTreeMap<i64, Vec<String>> {
        let mut out = BTreeMap::<i64, Vec<String>>::new();
        for row in rows {
            let id = number(&row, "message_id").unwrap();
            out.entry(id).or_default().push(row.to_string());
        }
        out
    }

    // The transcripts of messages 1-4 by the legacy join, per message, after
    // checking that the lookup returns the same rows in the same order.
    async fn legacy_matches(db: &Database) -> BTreeMap<i64, Vec<String>> {
        let mut snapshot = Snapshot::begin(db).await.unwrap();
        let mut args = vec![Param::Number(2), Param::Number(-7)];
        args.extend((1..=4).map(Param::Number));
        let mut parts = HashMap::<i64, Parts>::new();
        for id in 1..=4 {
            parts.insert(id, Parts::default());
        }
        let current = format!("SELECT message_id,id AS media_id FROM media WHERE {SCOPE}");
        for row in snapshot.rows(&current, &args).await.unwrap() {
            let id = number(&row, "message_id").unwrap();
            parts.get_mut(&id).unwrap().media.push(row);
        }
        let earlier = format!("SELECT message_id,media_id FROM media_versions WHERE {SCOPE}");
        for row in snapshot.rows(&earlier, &args).await.unwrap() {
            let id = number(&row, "message_id").unwrap();
            parts.get_mut(&id).unwrap().earlier.push(row);
        }

        let legacy = LEGACY.replace("{scope}", SCOPE);
        let expected = by_message(snapshot.rows(&legacy, &args).await.unwrap());
        let actual = by_message(snapshot.transcripts(2, -7, &parts).await.unwrap());
        assert_eq!(actual, expected);
        expected
    }

    #[tokio::test]
    async fn transcript_lookup_matches_the_legacy_join() {
        let expected = legacy_matches(&sqlite().await).await;
        // Every shape is present: two jobs, an earlier media, one media id
        // both current and earlier, and one id owned by two messages.
        let count = |id: i64| expected.get(&id).map_or(0, Vec::len);
        assert_eq!([count(1), count(2), count(3), count(4)], [3, 2, 1, 1]);
        assert!(expected[&1][0].contains("\"a second\""));
    }

    // PAGE caps messages, not media history. Message 1's earlier media alone
    // pass SQLite's 32766 binds, which one statement for every id exceeded
    // ("too many SQL variables"). The shares still merge newest first and
    // keep the account binding.
    #[tokio::test]
    async fn transcript_lookup_bounds_the_media_ids_of_a_history_heavy_page() {
        let db = sqlite().await;
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::raw_sql(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<33000)
            INSERT INTO media_versions(account_id,chat_id,message_id,media_id,downloaded,date,captured_at)
            SELECT 2,-7,1,'h'||i,1,'2025-01-01 00:00:01','2025-01-02 00:00:00' FROM n;
            INSERT INTO media_transcripts(account_id,media_id,job_id,status,requested_at,created_at,text) VALUES
             (2,'h32999','h1','done','2025-01-05 00:00:00','2025-01-05 00:00:00','last'),
             (2,'h1','h2','done','2025-01-05 00:00:00','2025-01-05 00:00:00','first'),
             (1,'h2','h3','done','2025-01-05 00:00:00','2025-01-05 00:00:00','other account'),
             (2,'h16500','h4','done','2025-01-05 00:00:00','2025-01-05 00:00:00','middle');",
        )
        .execute(pool)
        .await
        .unwrap();
        let expected = legacy_matches(&db).await;
        let texts = expected[&1]
            .iter()
            .map(|row| serde_json::from_str::<Value>(row).unwrap()["text"].clone())
            .collect::<Vec<_>>();
        assert_eq!(
            texts,
            [
                json!("middle"),
                json!("first"),
                json!("last"),
                json!("a second"),
                Value::Null,
                json!("a first")
            ]
        );
    }

    #[tokio::test]
    async fn sqlite_transcript_lookup_seeks_account_and_media() {
        let db = sqlite().await;
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let sql = format!("EXPLAIN QUERY PLAN {}", transcript_sql(3));
        let plan = sqlx::query(AssertSqlSafe(sql))
            .bind(2_i64)
            .bind("a")
            .bind("c")
            .fetch_all(pool)
            .await
            .unwrap()
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect::<Vec<_>>();
        // Either index that leads with (account_id, media_id) seeks the
        // page's own transcripts; account_id alone walks them all.
        assert!(
            plan.iter().any(|line| line.starts_with("SEARCH t USING")
                && line.contains("(account_id=? AND media_id=?)")),
            "{plan:?}"
        );
        assert!(
            !plan.iter().any(|line| line.starts_with("SCAN")),
            "{plan:?}"
        );
    }
}
