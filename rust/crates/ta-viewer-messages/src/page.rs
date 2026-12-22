use crate::{Chat, Result, Viewer, calendar, db::Args, history, media, params::Params};
use axum::{
    Json,
    http::HeaderValue,
    response::{IntoResponse, Response},
};
use chrono::NaiveDateTime;
use serde_json::{Value, json};
use ta_db::Database;

use ta_search::display::{
    self, JsonDialect, METADATA_ONLY_MEDIA_TYPES, service_message_filter_clause,
};

/// Set on `/api/chats/{ref}/messages` when `hide_pending_media=1` and the chat
/// still has hidden rows. The viewer shows its notice from this; it carries no
/// number, because the page query never computes one.
const HIDDEN_PENDING_MEDIA_HEADER: &str = "x-viewer-pending-media-hidden";

/// An actionable pending download blocks its message, with `md` as the media
/// alias. A terminal row (downloaded, `skip_reason` set, metadata-only kind,
/// or the lifetime attempt cap reached) does not. Every dynamic value is a
/// bound parameter. A row without a type is not actionable: the status count
/// and the download retry select `type NOT IN (...)`, which excludes NULL, so
/// nothing would ever fetch it and its message would stay hidden for good.
fn actionable_pending_media_predicate(args: &mut Args, max_attempts: i64) -> String {
    let cap = args.id(max_attempts);
    let kinds = METADATA_ONLY_MEDIA_TYPES
        .iter()
        .map(|kind| args.text(*kind))
        .collect::<Vec<_>>()
        .join(", ");
    display::actionable_pending_media(&cap, &kinds)
}

/// Hide a message when any of its media rows is still an actionable pending
/// download. A message with no media, only completed media, only terminal
/// skips, or only metadata-only rows stays visible.
fn pending_media_message_filter(args: &mut Args, max_attempts: i64) -> String {
    let predicate = actionable_pending_media_predicate(args, max_attempts);
    display::exclude_pending(&predicate)
}

#[derive(Default)]
pub(crate) struct Filters {
    pub topic: Option<i64>,
    search: Option<String>,
    deleted: bool,
    edited: bool,
    /// Hide messages that still have an actionable pending media download.
    /// Absent or false keeps every message (the API default).
    hide_pending_media: bool,
    /// Hide service messages (a string `raw_data.action_type`).
    hide_service: bool,
}

impl Filters {
    pub fn topic(topic: Option<i64>) -> Self {
        Self {
            topic,
            ..Self::default()
        }
    }
    fn read(params: &mut Params, count: bool) -> Self {
        Self {
            search: params.search(count),
            topic: params.int("topic_id"),
            deleted: params.flag("deleted_only"),
            edited: params.flag("edited_only"),
            hide_pending_media: params.flag("hide_pending_media"),
            hide_service: params.flag("hide_service"),
        }
    }

    async fn predicate(&self, chat: &Chat, args: &mut Args) -> Result<(String, String)> {
        let mut sql = String::from("m.account_id=$1 AND m.chat_id=$2");
        if let Some(id) = self.topic {
            sql.push_str(&format!(
                " AND COALESCE(m.reply_to_top_id,1)={}",
                args.id(id)
            ));
        }
        if self.deleted {
            sql.push_str(" AND m.is_deleted=1");
        }
        if self.edited {
            sql.push_str(
                " AND ((m.edit_date IS NOT NULL AND COALESCE(m.edit_hide,0)=0) OR
                EXISTS (SELECT 1 FROM message_versions v WHERE v.account_id=m.account_id
                AND v.chat_id=m.chat_id AND v.message_id=m.id))",
            );
        }
        if self.hide_pending_media {
            sql.push_str(" AND ");
            sql.push_str(&pending_media_message_filter(args, chat.viewer.attempts));
        }
        if self.hide_service {
            let dialect = chat.viewer.json_dialect().await?;
            sql.push_str(" AND ");
            sql.push_str(service_message_filter_clause(dialect));
        }
        let Some(search) = self.search.as_deref() else {
            return Ok((sql, String::new()));
        };
        let (messages, transcripts) = if ta_search::search_has_words(search) {
            *chat
                .viewer
                .indexes
                .get_or_try_init(|| chat.viewer.search_indexes())
                .await?
        } else {
            (false, false)
        };
        let mut matched = String::from(", 'message' AS matched_in");
        if !messages {
            let escaped = search
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            let pattern = args.text(format!("%{escaped}%"));
            let op = if matches!(chat.db(), Database::Postgres(_)) {
                "ILIKE"
            } else {
                "LIKE"
            };
            sql.push_str(&format!(" AND m.text {op} {pattern} ESCAPE '\\'"));
            return Ok((sql, matched));
        }

        let (message_hit, transcript_hit) = match chat.db() {
            Database::Sqlite(_) => {
                let query = args.text(ta_search::fts_match_query(search).unwrap_or_default());
                (
                    format!(
                        "m.rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH {query})"
                    ),
                    format!(
                        "t.id IN (SELECT rowid FROM media_transcripts_fts WHERE media_transcripts_fts MATCH {query})"
                    ),
                )
            }
            Database::Postgres(_) => {
                let query = ta_search::PG_TSQUERY_FROM_SEARCH.replace("$1", &args.text(search));
                (
                    format!("m.text_search @@ {query}"),
                    format!("t.text_search @@ {query}"),
                )
            }
        };
        if transcripts && !chat.principal.no_download {
            // Union message keys, so multiple transcripts never inflate counts.
            // The old media id continues to own its transcript after replacement.
            sql.push_str(&format!(" AND m.id IN (
                SELECT m.id FROM messages m WHERE m.account_id=$1 AND m.chat_id=$2 AND {message_hit}
                UNION SELECT owner.message_id FROM (
                    SELECT account_id,id AS media_id,message_id FROM media WHERE account_id=$1 AND chat_id=$2
                    UNION ALL SELECT account_id,media_id,message_id FROM media_versions WHERE account_id=$1 AND chat_id=$2
                ) owner JOIN media_transcripts t ON t.account_id=owner.account_id AND t.media_id=owner.media_id
                WHERE {transcript_hit})"));
            matched = format!(
                ", CASE WHEN {message_hit} THEN 'message' ELSE 'transcript' END AS matched_in"
            );
        } else {
            sql.push_str(&format!(" AND {message_hit}"));
        }
        Ok((sql, matched))
    }
}

impl Viewer {
    async fn json_dialect(&self) -> Result<JsonDialect> {
        Ok(match &self.db {
            Database::Sqlite(_) => JsonDialect::Sqlite,
            Database::Postgres(_) => {
                if *self
                    .json_input_check
                    .get_or_try_init(|| self.pg_input_is_valid())
                    .await?
                {
                    JsonDialect::Postgres
                } else {
                    JsonDialect::PostgresLegacy
                }
            }
        })
    }

    // Probe the function, not the version number: it is what the SQL calls.
    async fn pg_input_is_valid(&self) -> Result<bool> {
        let Database::Postgres(pool) = &self.db else {
            return Ok(false);
        };
        Ok(
            sqlx::query_scalar(
                "SELECT to_regprocedure('pg_input_is_valid(text,text)') IS NOT NULL",
            )
            .fetch_one(pool)
            .await?,
        )
    }

    async fn search_indexes(&self) -> Result<(bool, bool)> {
        Ok(match &self.db {
            Database::Sqlite(pool) => sqlx::query_as("SELECT
                EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='messages_fts'),
                EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='media_transcripts_fts')")
                .fetch_one(pool).await?,
            Database::Postgres(pool) => sqlx::query_as("SELECT
                EXISTS(SELECT 1 FROM pg_attribute WHERE attrelid=to_regclass('messages') AND attname='text_search' AND NOT attisdropped),
                EXISTS(SELECT 1 FROM pg_attribute WHERE attrelid=to_regclass('media_transcripts') AND attname='text_search' AND NOT attisdropped)")
                .fetch_one(pool).await?,
        })
    }
}

pub async fn count(mut chat: Chat) -> Result<Json<Value>> {
    let filters = Filters::read(&mut chat.params, true);
    chat.params.finish()?;
    let mut args = Args::scoped(&chat);
    let (predicate, _) = filters.predicate(&chat, &mut args).await?;
    let row = args
        .rows(
            chat.db(),
            format!("SELECT COUNT(*) AS count FROM messages m WHERE {predicate}"),
        )
        .await?;
    Ok(Json(
        row.into_iter().next().ok_or_else(crate::Error::internal)?,
    ))
}

pub async fn messages(mut chat: Chat) -> Result<Response> {
    let p = &mut chat.params;
    let limit = p.int("limit").unwrap_or(50);
    let offset = p.int("offset").unwrap_or(0);
    let before = p.string("before_date");
    let before_id = p.int("before_id");
    let after = p.string("after_date");
    let after_id = p.int("after_id");
    let filters = Filters::read(p, false);
    p.finish()?;
    let date = before
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(calendar::cursor)
        .transpose()?;
    let after_date = after
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(calendar::cursor)
        .transpose()?;
    let window = Window::Page {
        limit,
        offset,
        date,
        before_id,
        after_date,
        after_id,
    };
    let mut response = Json(read(&chat, &filters, window).await?).into_response();
    // A header, not a count: the viewer only needs to say that this chat
    // still holds hidden rows. An exact page-local N would cost a second
    // scan for a sentence that never prints a number.
    if filters.hide_pending_media && chat_has_actionable_pending_media(&chat).await {
        response
            .headers_mut()
            .insert(HIDDEN_PENDING_MEDIA_HEADER, HeaderValue::from_static("1"));
    }
    Ok(response)
}

/// Whether this chat holds at least one actionable pending media row. Uses the
/// same predicate as the page filter, so it stops at the first row. An orphan
/// row whose message is gone hides nothing, so it never counts.
async fn chat_has_actionable_pending_media(chat: &Chat) -> bool {
    let mut args = Args::scoped(chat);
    let predicate = actionable_pending_media_predicate(&mut args, chat.viewer.attempts);
    args.rows(
        chat.db(),
        format!(
            "SELECT 1 AS found FROM media md \
             WHERE md.account_id = $1 AND md.chat_id = $2 AND md.message_id IS NOT NULL \
               AND EXISTS (SELECT 1 FROM messages m WHERE m.account_id = md.account_id \
                   AND m.chat_id = md.chat_id AND m.id = md.message_id) \
               AND {predicate} LIMIT 1"
        ),
    )
    .await
    .is_ok_and(|rows| !rows.is_empty())
}

pub async fn pinned(chat: Chat) -> Result<Json<Vec<Value>>> {
    Ok(Json(
        read(&chat, &Filters::default(), Window::Pinned).await?,
    ))
}

#[derive(Clone, Copy)]
pub(crate) enum Window {
    Page {
        limit: i64,
        offset: i64,
        date: Option<NaiveDateTime>,
        before_id: Option<i64>,
        after_date: Option<NaiveDateTime>,
        after_id: Option<i64>,
    },
    Pinned,
    Date(NaiveDateTime, bool),
}

// A raw date index orders distinct instants correctly, but e.g. ".1" and
// ".100000" sort separately. Seek to the last second needed for this page
// before ordering by microseconds and id, so ties can cross the page edge
// without sorting the entire chat. Both scans use the same filters.
fn sqlite_page(
    args: &mut Args,
    predicate: &str,
    limit: i64,
    offset: i64,
    date: Option<NaiveDateTime>,
    before_id: Option<i64>,
) -> String {
    let offset = if date.is_some() { 0 } else { offset };
    let mut bound = String::new();
    if let Some(date) = date {
        let first = args.date(date);
        bound = if let Some(id) = before_id {
            // Include every spelling of the cursor's microsecond in the
            // index range, then break that tie solely by message id.
            let last = args.text(date.format("%F %T%.6f999").to_string());
            let id = args.id(id);
            format!(" AND m.date<={last} AND (m.date<{first} OR m.id<{id})")
        } else {
            format!(" AND m.date<{first}")
        };
    }
    let edge = args.id(offset.saturating_add(limit - 1));
    let limit = args.id(limit);
    let offset = args.id(offset);
    // Only ids go through that sort. The caller's row, with its sender and
    // version lookups, is read for the page alone, not for every row the
    // offset skips (#880).
    format!(
        " AND m.id IN (
            SELECT m.id FROM messages m WHERE {predicate}{bound} AND m.date >= COALESCE((
                SELECT substr(m.date,1,19) FROM messages m WHERE {predicate}{bound}
                ORDER BY m.date DESC LIMIT 1 OFFSET {edge}
            ), '')
            ORDER BY {SQLITE_ORDER} LIMIT {limit} OFFSET {offset}
        ) ORDER BY {SQLITE_ORDER}"
    )
}

const SQLITE_ORDER: &str = "substr(m.date,1,19) DESC,
    substr(substr(m.date,21) || '000000',1,6) DESC, m.id DESC";

// One instant has several spellings ("2024-01-01 05:00:00.1" and
// "2024-01-01T05:00:00.100000"); both parts read the same for all of them.
const SECOND: &str = "replace(substr(m.date,1,19),'T',' ')";
const MICROS: &str = "substr(substr(m.date,21) || '000000',1,6)";

// The page after a date, on the raw date index. 'T' sorts after ' ', so inside
// a day every T row follows every space row: no newer row, in either spelling,
// sorts before the cursor's second written with a space.
//
// `head` is the first limit+offset matches in raw order. A full head can still
// miss rows of its latest second (`edge`) or, in the T spelling, of that day's
// earlier ones. `tied` and `rest` add those; a short head holds every match.
fn sqlite_after_page(
    args: &mut Args,
    predicate: &str,
    limit: i64,
    offset: i64,
    date: NaiveDateTime,
    after_id: Option<i64>,
) -> String {
    let second = args.text(date.format("%F %T").to_string());
    let micros = args.text(date.format("%6f").to_string());
    let bound = if let Some(id) = after_id {
        let id = args.id(id);
        format!("({SECOND},{MICROS},m.id)>({second},{micros},{id})")
    } else {
        format!("({SECOND},{MICROS})>({second},{micros})")
    };
    let count = args.id(offset.saturating_add(limit));
    let last = args.id(offset.saturating_add(limit - 1));
    let limit = args.id(limit);
    let offset = args.id(offset);
    let rows = |columns: &str, from: &str| {
        format!(
            "SELECT m.id,{SECOND} AS second,{MICROS} AS micros{columns}
            FROM {from} WHERE {predicate} AND {bound}"
        )
    };
    let head = rows(",m.date,m.rowid AS r", "messages m");
    let tied = rows("", "last CROSS JOIN messages m");
    let rest = rows("", "span CROSS JOIN messages m");
    format!(
        " AND m.id IN (
            WITH head AS MATERIALIZED (
                {head} AND m.date>={second} ORDER BY m.date,m.rowid DESC LIMIT {count}
            ), last AS (
                SELECT date,r,(SELECT MAX(second) FROM head) AS edge
                FROM head ORDER BY date,r DESC LIMIT 1 OFFSET {last}
            ), span(lo,hi) AS (
                SELECT date,edge || '~' FROM last UNION ALL
                SELECT MAX(date,substr(edge,1,10) || 'T'),replace(edge,' ','T') || '~' FROM last
            )
            SELECT id FROM (
                SELECT id,second,micros FROM head
                UNION ALL {tied} AND m.date=last.date AND m.rowid<last.r
                UNION ALL {rest} AND m.date>span.lo AND m.date<span.hi
            ) ORDER BY second,micros,id LIMIT {limit} OFFSET {offset}
        ) ORDER BY {SECOND},{MICROS},m.id"
    )
}

impl Window {
    fn clause(self, args: &mut Args, db: &Database, predicate: &str) -> String {
        match self {
            Self::Pinned => " AND m.is_pinned=1 ORDER BY m.date DESC".into(),
            Self::Date(date, forward) => {
                let (op, order) = if forward {
                    (">=", "ASC")
                } else {
                    ("<", "DESC")
                };
                format!(
                    " AND m.date {op} {} ORDER BY m.date {order} LIMIT 1",
                    args.date(date)
                )
            }
            Self::Page {
                limit,
                offset,
                date,
                before_id,
                after_date,
                after_id,
            } => {
                if matches!(db, Database::Sqlite(_))
                    && let Some(date) = after_date
                {
                    return sqlite_after_page(args, predicate, limit, offset, date, after_id);
                }
                if matches!(db, Database::Sqlite(_))
                    && after_id.is_none()
                    && (date.is_some() || before_id.is_none())
                {
                    return sqlite_page(args, predicate, limit, offset, date, before_id);
                }
                let limit = args.id(limit);
                if let Some(date) = after_date {
                    let date = args.date(date);
                    let bound = if let Some(id) = after_id {
                        format!("(m.date,m.id)>({date},{})", args.id(id))
                    } else {
                        format!("m.date>{date}")
                    };
                    format!(" AND {bound} ORDER BY m.date ASC,m.id ASC LIMIT {limit}")
                } else if let Some(id) = after_id {
                    format!(" AND m.id>{} ORDER BY m.id ASC LIMIT {limit}", args.id(id))
                } else if let Some(date) = date {
                    let date = args.date(date);
                    let bound = if let Some(id) = before_id {
                        format!("(m.date,m.id)<({date},{})", args.id(id))
                    } else {
                        format!("m.date<{date}")
                    };
                    format!(" AND {bound} ORDER BY m.date DESC,m.id DESC LIMIT {limit}")
                } else if let Some(id) = before_id {
                    format!(" AND m.id<{} ORDER BY m.id DESC LIMIT {limit}", args.id(id))
                } else {
                    format!(
                        " ORDER BY m.date DESC,m.id DESC LIMIT {limit} OFFSET {}",
                        args.id(offset)
                    )
                }
            }
        }
    }
}

// Match search: resolve duplicate sender identities before masking the owner.
// The 9.x adapter kept the last row, normally the highest id on SQLite.
const FIELDS: &str = "m.id,m.chat_id,m.sender_id,m.sender_name,m.date,m.text,m.reply_to_msg_id,
    m.reply_to_top_id,m.reply_to_text,m.forward_from_id,m.edit_date,m.edit_hide,m.raw_data,m.created_at,
    m.is_outgoing,m.is_pinned,m.is_deleted,m.deleted_at,u.first_name,u.last_name,u.username,
    u.account_deleted_at AS sender_account_deleted_at,
    (SELECT MAX(owner.id) FROM accounts owner WHERE owner.telegram_user_id=m.sender_id) AS sender_account_id";

pub(crate) async fn read(chat: &Chat, filters: &Filters, window: Window) -> Result<Vec<Value>> {
    let mut args = Args::scoped(chat);
    let (predicate, matched) = filters.predicate(chat, &mut args).await?;
    let clause = window.clause(&mut args, chat.db(), &predicate);
    // The pinned and date endpoints historically render joined media rows.
    // A paginated result must limit distinct messages before choosing media.
    let (extra, join) = if matches!(window, Window::Page { .. }) {
        (
            ", (SELECT COUNT(*) FROM message_versions v WHERE v.account_id=m.account_id
            AND v.chat_id=m.chat_id AND v.message_id=m.id) AS version_count",
            "",
        )
    } else {
        (
            ", a.id AS attachment",
            " LEFT JOIN media a ON a.account_id=m.account_id AND a.chat_id=m.chat_id AND a.message_id=m.id",
        )
    };
    let mut rows = args
        .rows(
            chat.db(),
            format!(
                "SELECT {FIELDS}{matched}{extra}
        FROM messages m LEFT JOIN users u ON u.id=m.sender_id {join} WHERE {predicate}{clause}"
            ),
        )
        .await?;
    // A forward page reads oldest first; serve it newest first like the rest.
    if matches!(
        window,
        Window::Page {
            after_id: Some(_),
            ..
        } | Window::Page {
            after_date: Some(_),
            ..
        }
    ) {
        rows.reverse();
    }
    for row in &mut rows {
        row["sender_name"] = json!(
            row["sender_name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        );
        if let Some(s) = row["raw_data"].as_str().filter(|s| !s.is_empty()) {
            row["raw_data"] = serde_json::from_str(s).unwrap_or_else(|_| json!({}));
        }
    }
    for batch in rows.chunks_mut(500) {
        let ids = batch
            .iter()
            .map(|r| crate::db::number(r, "id"))
            .collect::<Result<Vec<_>>>()?;
        history::attach(chat, batch, &ids, matches!(window, Window::Date(..))).await?;
        media::attach(chat, batch, &ids).await?;
    }
    if !rows.is_empty() {
        media::senders(chat, &mut rows).await?;
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The SQLite offset window as it was before #880: the caller's full row,
    // with every correlated lookup, went through the sort.
    fn legacy_sqlite_page(
        args: &mut Args,
        predicate: &str,
        limit: i64,
        offset: i64,
        date: Option<NaiveDateTime>,
        before_id: Option<i64>,
    ) -> String {
        let offset = if date.is_some() { 0 } else { offset };
        let mut bound = String::new();
        if let Some(date) = date {
            let first = args.date(date);
            bound = if let Some(id) = before_id {
                let last = args.text(date.format("%F %T%.6f999").to_string());
                let id = args.id(id);
                format!(" AND m.date<={last} AND (m.date<{first} OR m.id<{id})")
            } else {
                format!(" AND m.date<{first}")
            };
        }
        let edge = args.id(offset.saturating_add(limit - 1));
        let limit = args.id(limit);
        let offset = args.id(offset);
        format!(
            "{bound} AND m.date >= COALESCE((
                SELECT substr(m.date,1,19) FROM messages m WHERE {predicate}{bound}
                ORDER BY m.date DESC LIMIT 1 OFFSET {edge}
            ), '')
            ORDER BY {SQLITE_ORDER} LIMIT {limit} OFFSET {offset}"
        )
    }

    // Six spellings per second, ids running against the dates, so ties
    // cross page edges: ".1" and ".100000" are one instant, "" and
    // ".000000" another. Other chats and accounts interleave.
    const TIED: &str = "
INSERT INTO accounts(id,label) VALUES(2,'second');
INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
 (1,10,'a','group',0),(1,11,'b','group',0),(2,10,'c','group',0),(2,11,'d','group',0);
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<90)
INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
SELECT CASE WHEN i%9=0 THEN 2 ELSE 1 END, CASE WHEN i%7=0 THEN 11 ELSE 10 END, 1000-i,
  '2025-01-01 00:00:' || printf('%02d', i/6) ||
  CASE i%6 WHEN 0 THEN '' WHEN 1 THEN '.1' WHEN 2 THEN '.100000' WHEN 3 THEN '.05'
           WHEN 4 THEN '.000000' ELSE '.999999' END, 0, 0
FROM n;
INSERT INTO message_versions(account_id,chat_id,message_id,date,change_hash,text,captured_at)
SELECT account_id,chat_id,id,date,'h' || chat_id || '-' || id,'old',date FROM messages WHERE id%5=0;";

    async fn tied() -> Database {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::raw_sql(TIED).execute(pool).await.unwrap();
        db
    }

    async fn ids(
        db: &Database,
        legacy: bool,
        window: (i64, i64, Option<NaiveDateTime>, Option<i64>),
    ) -> Vec<Value> {
        let (limit, offset, date, before_id) = window;
        let mut args = Args::default();
        let predicate = format!("m.account_id={} AND m.chat_id={}", args.id(1), args.id(10));
        let clause = if legacy {
            legacy_sqlite_page(&mut args, &predicate, limit, offset, date, before_id)
        } else {
            sqlite_page(&mut args, &predicate, limit, offset, date, before_id)
        };
        let sql = format!("SELECT m.id FROM messages m WHERE {predicate}{clause}");
        args.rows(db, sql).await.ok().unwrap()
    }

    #[tokio::test]
    async fn sqlite_offset_page_matches_the_legacy_window() {
        let db = tied().await;
        let cursor = NaiveDateTime::parse_from_str("2025-01-01 00:00:07.1", "%F %T%.f").unwrap();
        let mut compared = 0;
        for limit in [1, 4, 50] {
            for offset in 0..=80 {
                for (date, before_id) in [
                    (None, None),
                    (Some(cursor), None),
                    (Some(cursor), Some(955)),
                ] {
                    let window = (limit, offset, date, before_id);
                    let expected = ids(&db, true, window).await;
                    assert_eq!(ids(&db, false, window).await, expected, "{window:?}");
                    compared += usize::from(!expected.is_empty());
                }
            }
        }
        // The deepest pages are empty; the others must have compared rows.
        assert!(compared > 150, "{compared}");
    }

    #[tokio::test]
    async fn sqlite_offset_page_reads_full_rows_for_the_page_only() {
        let db = tied().await;
        let mut args = Args::default();
        let predicate = format!("m.account_id={} AND m.chat_id={}", args.id(1), args.id(10));
        let clause = sqlite_page(&mut args, &predicate, 50, 50_000, None, None);
        let sql = format!(
            "EXPLAIN QUERY PLAN SELECT m.id, (SELECT COUNT(*) FROM message_versions v
                WHERE v.account_id=m.account_id AND v.chat_id=m.chat_id AND v.message_id=m.id)
            FROM messages m WHERE {predicate}{clause}"
        );
        let plan = args.rows(&db, sql).await.ok().unwrap();
        // The outer row, the one carrying the lookups, is read by primary
        // key for the ids of the page. A date range here means every
        // skipped row is read and sorted with its lookups.
        let outer = plan
            .iter()
            .filter(|row| row["parent"] == 0)
            .map(|row| row["detail"].as_str().unwrap_or_default())
            .collect::<Vec<_>>();
        assert!(
            outer
                .first()
                .is_some_and(|line| line.starts_with("SEARCH m USING")
                    && line.ends_with("(account_id=? AND chat_id=? AND id=?)")),
            "{plan:?}"
        );
    }

    // The page after a date as it was: it normalizes and sorts every message
    // of the chat.
    fn scanned_after_page(
        args: &mut Args,
        predicate: &str,
        limit: i64,
        offset: i64,
        date: NaiveDateTime,
        after_id: Option<i64>,
    ) -> String {
        let normalized = "substr(replace(m.date,'T',' '),1,19) || '.' || substr(substr(replace(m.date,'T',' '),21) || '000000',1,6)";
        let cursor = args.text(date.format("%F %T%.6f").to_string());
        let bound = if let Some(id) = after_id {
            format!(" AND ({normalized},m.id)>({cursor},{})", args.id(id))
        } else {
            format!(" AND {normalized}>{cursor}")
        };
        format!(
            " AND {predicate}{bound} ORDER BY {normalized} ASC,m.id ASC LIMIT {} OFFSET {}",
            args.id(limit),
            args.id(offset)
        )
    }

    // A fixed sequence, so a failing case comes back on every run.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: i64) -> i64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            i64::try_from(self.0 >> 33).unwrap() % sides
        }
        fn pick<T: Copy>(&mut self, of: &[T]) -> T {
            of[usize::try_from(self.roll(i64::try_from(of.len()).unwrap())).unwrap()]
        }
    }

    const FRACTIONS: [&str; 10] = [
        "", ".0", ".000000", ".1", ".100000", ".05", ".123", ".999999", ".0001", ".12345",
    ];

    // Few or many rows, on one second or over a month, with both spellings.
    // Two accounts share chat 10. Ids run against the dates.
    async fn random_chat(dice: &mut Dice) -> (Database, Vec<NaiveDateTime>) {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let days = dice.pick(&[1, 2, 4, 30]);
        let seconds = dice.pick(&[1, 3, 60, 86_400]);
        let rows = dice.pick(&[1, 20, 80, 200]);
        let t_of_ten = dice.pick(&[0, 1, 5, 10]);
        let midnight = NaiveDateTime::parse_from_str("2024-02-27 00:00:00", "%F %T").unwrap();
        let mut dates = Vec::new();
        let mut sql = String::from(
            "INSERT INTO accounts(id,label) VALUES(2,'second');
             INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
             (1,10,'a','group',0),(1,11,'b','group',0),(2,10,'c','group',0),(2,11,'d','group',0);",
        );
        for n in 1..=rows {
            // 1009 is prime, so every id comes once and in no date order.
            let id = n * 259 % 1009;
            let account = dice.pick(&[1, 1, 1, 2]);
            let chat = dice.pick(&[10, 10, 10, 11]);
            let second = dice.roll(seconds);
            let second = dice.pick(&[second, second, 0, 86_399]);
            let day = midnight + chrono::Duration::days(dice.roll(days));
            let whole = day + chrono::Duration::seconds(second);
            let form = if dice.roll(10) < t_of_ten {
                "%FT%T"
            } else {
                "%F %T"
            };
            let fraction = dice.pick(&FRACTIONS);
            let date = format!("{}{fraction}", whole.format(form));
            dates.push(calendar::cursor(&date).ok().unwrap());
            let word = dice.pick(&["needle", "50% off", "other"]);
            let topic = dice.pick(&["NULL", "1", "4"]);
            let deleted = dice.roll(2);
            let edited = dice.pick(&["NULL", "'2024-05-01 00:00:00'"]);
            let raw = dice.pick(&["NULL", "'bad json'", r#"'{"action_type":"joined"}'"#]);
            sql.push_str(&format!(
                "INSERT INTO messages(account_id,chat_id,id,date,text,reply_to_top_id,is_deleted,
                    edit_date,raw_data,is_outgoing,is_pinned)
                 VALUES({account},{chat},{id},'{date}','{word}',{topic},{deleted},{edited},{raw},0,0);"
            ));
            if dice.roll(3) == 0 {
                sql.push_str(&format!(
                    "INSERT INTO message_versions(account_id,chat_id,message_id,date,change_hash,text)
                     VALUES({account},{chat},{id},'{date}','h{chat}-{id}','old');"
                ));
            }
            if dice.roll(3) == 0 {
                let done = dice.roll(2);
                sql.push_str(&format!(
                    "INSERT INTO media(account_id,chat_id,message_id,id,type,downloaded)
                     VALUES({account},{chat},{id},'m{chat}-{id}','voice',{done});
                     INSERT INTO media_transcripts(account_id,media_id,status,requested_at,created_at,text)
                     VALUES({account},'m{chat}-{id}','done',CURRENT_TIMESTAMP,CURRENT_TIMESTAMP,'needle');"
                ));
            }
        }
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(pool)
            .await
            .unwrap();
        (db, dates)
    }

    fn chat(db: &Database, no_download: bool) -> Chat {
        let viewer = Viewer {
            db: db.clone(),
            timezone: chrono_tz::Tz::UTC,
            media_root: "/data/backups/media".into(),
            transcripts: true,
            attempts: 5,
            indexes: tokio::sync::OnceCell::new(),
            json_input_check: tokio::sync::OnceCell::new(),
            avatars: media::Avatars::default(),
            chat_avatars: media::Avatars::default(),
        };
        Chat {
            viewer: std::sync::Arc::new(viewer),
            principal: ta_scope::Principal {
                username: "viewer".into(),
                role: "viewer".into(),
                scope: ta_scope::ChatScope::from_columns([], None, None, false),
                no_download,
            },
            account: 1,
            id: 10,
            reference: "a".into(),
            params: Params::new(Default::default(), None),
        }
    }

    // Every filter the page route can pass, and some of them together.
    fn every_filter() -> Vec<Filters> {
        let search = |text: &str| Filters {
            search: Some(text.into()),
            ..Filters::default()
        };
        vec![
            Filters::default(),
            Filters::topic(Some(1)),
            Filters {
                deleted: true,
                ..Filters::default()
            },
            Filters {
                edited: true,
                ..Filters::default()
            },
            Filters {
                hide_pending_media: true,
                ..Filters::default()
            },
            Filters {
                hide_service: true,
                ..Filters::default()
            },
            search("needle"),
            // No word to look up, so this one reads the text itself.
            search("%"),
            Filters {
                topic: Some(4),
                hide_pending_media: true,
                hide_service: true,
                ..search("needle")
            },
        ]
    }

    #[tokio::test]
    async fn sqlite_after_page_matches_a_full_scan() {
        let mut dice = Dice(20_241_222);
        let filters = every_filter();
        let mut compared = vec![0; filters.len()];
        for _ in 0..60 {
            let (db, dates) = random_chat(&mut dice).await;
            let chat = chat(&db, dice.roll(4) == 0);
            for (filter, compared) in filters.iter().zip(&mut compared) {
                for _ in 0..12 {
                    let date = dice.pick(&dates)
                        + chrono::Duration::seconds(dice.pick(&[0, 0, 0, -1, 40_000]));
                    let id = dice.pick(&[None, Some(0), Some(500), Some(2000)]);
                    let limit = dice.pick(&[1, 2, 7, 50, 500]);
                    let offset = dice.pick(&[0, 0, 1, 5, 60, 300]);
                    let mut pages = Vec::new();
                    for page in [scanned_after_page, sqlite_after_page] {
                        let mut args = Args::scoped(&chat);
                        let (predicate, _) = filter.predicate(&chat, &mut args).await.ok().unwrap();
                        let clause = page(&mut args, &predicate, limit, offset, date, id);
                        let sql = format!("SELECT m.id FROM messages m WHERE {predicate}{clause}");
                        pages.push(args.rows(&db, sql).await.ok().unwrap());
                    }
                    assert_eq!(pages[1], pages[0], "{date} {id:?} {limit} {offset}");
                    *compared += usize::from(!pages[0].is_empty());
                }
            }
        }
        // Most cases of every filter must have compared rows, not empty pages.
        assert!(compared.iter().all(|&n| n > 100), "{compared:?}");
    }

    #[tokio::test]
    async fn sqlite_after_page_seeks_the_date_index() {
        let db = tied().await;
        let date = NaiveDateTime::parse_from_str("2025-01-01 00:00:07.1", "%F %T%.f").unwrap();
        for id in [None, Some(955)] {
            let mut args = Args::default();
            let predicate = format!("m.account_id={} AND m.chat_id={}", args.id(1), args.id(10));
            let clause = sqlite_after_page(&mut args, &predicate, 50, 0, date, id);
            let sql =
                format!("EXPLAIN QUERY PLAN SELECT m.id FROM messages m WHERE {predicate}{clause}");
            let plan = args.rows(&db, sql).await.ok().unwrap();
            let reads = plan
                .iter()
                .filter_map(|row| row["detail"].as_str())
                .filter(|line| line.starts_with("SEARCH m ") || line.starts_with("SCAN m "))
                .collect::<Vec<_>>();
            // The page by primary key, its ids by date. A read that names only
            // the account and the chat goes through every message.
            assert!(
                reads.len() > 1
                    && reads.iter().all(|line| line
                        .contains("INDEX idx_messages_chat_date_desc (chat_id=? AND date")
                        || line.ends_with("(account_id=? AND chat_id=? AND id=?)")),
                "{plan:?}"
            );
        }
    }

    #[test]
    fn pending_media_filter_binds_every_dynamic_value() {
        let mut args = Args::default();
        let clause = pending_media_message_filter(&mut args, 7);
        assert!(clause.starts_with("NOT EXISTS (SELECT 1 FROM media md"));
        assert!(clause.contains("md.message_id = m.id"));
        assert!(clause.contains("COALESCE(md.download_attempts, 0) < $1"));
        // No value reaches the SQL text: one placeholder per bind, the attempt
        // cap first, then the kind list. The next placeholder proves the count.
        let binds = 1 + METADATA_ONLY_MEDIA_TYPES.len();
        assert_eq!(clause.matches('$').count(), binds);
        assert!(clause.contains(&format!("${binds})")));
        assert_eq!(args.id(0), format!("${}", binds + 1));
        for kind in METADATA_ONLY_MEDIA_TYPES {
            assert!(!clause.contains(kind));
        }
    }

    #[test]
    fn pending_media_filter_leaves_untyped_rows_visible() {
        let clause = pending_media_message_filter(&mut Args::default(), 5);
        assert!(clause.contains("md.type NOT IN ("));
        assert!(!clause.contains("COALESCE(md.type"));
    }

    #[test]
    fn service_filter_validates_before_parsing() {
        let sqlite = service_message_filter_clause(JsonDialect::Sqlite);
        assert!(sqlite.starts_with("(CASE WHEN json_valid(m.raw_data) THEN json_type("));
        assert!(sqlite.ends_with("<> '' END) IS NOT TRUE"));
        // Every parse of the column sits behind the validity test.
        assert_eq!(sqlite.matches("m.raw_data").count(), 3);
        assert!(sqlite.find("json_valid").unwrap() < sqlite.find("json_type").unwrap());
        let postgres = service_message_filter_clause(JsonDialect::Postgres);
        assert!(postgres.starts_with("(CASE WHEN pg_input_is_valid(m.raw_data, 'jsonb') THEN "));
        assert!(postgres.contains("jsonb_typeof(m.raw_data::jsonb -> 'action_type') = 'string'"));
        assert!(postgres.ends_with("<> '' END) IS NOT TRUE"));
        assert_eq!(postgres.matches("::jsonb").count(), 2);
        assert!(postgres.find("pg_input_is_valid").unwrap() < postgres.find("::jsonb").unwrap());
        let legacy = service_message_filter_clause(JsonDialect::PostgresLegacy);
        assert!(!legacy.contains("::"));
        assert_eq!(legacy, "TRUE");
    }
}
