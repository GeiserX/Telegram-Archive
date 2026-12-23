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

// One instant has several spellings ("2024-01-01 05:00:00.1" and
// "2024-01-01T05:00:00.100000Z"); both parts read the same for all of them.
// A number stops at the first other character, so a zone is never a fraction.
// Like the decoder, this keeps the clock time as stored, whatever the zone.
const SECOND: &str = "replace(substr(m.date,1,19),'T',' ')";
const MICROS: &str = "printf('%.6f','0' || substr(m.date,20,7))";

// A page before or after a cursor, or the newest one, on the raw date index.
// 'T' sorts after ' ', so inside a day every T row follows every space row, and
// each spelling alone sorts by time. So the cursor starts one range per spelling.
// `near` is the one that comes first; the other only fills what it leaves open.
//
// `head` is the first limit+offset matches in raw order. A full head can still
// miss rows of its last second (`edge`) or, in the other spelling, of that day
// up to it. `tied` and `rest` add those; a short head holds every match.
//
// Only ids go through the sort. The caller's row, with its sender and version
// lookups, is read for the page alone, not for every row the offset skips (#880).
fn sqlite_page(
    args: &mut Args,
    predicate: &str,
    limit: i64,
    offset: i64,
    cursor: Option<(NaiveDateTime, Option<i64>)>,
    forward: bool,
) -> String {
    let (dir, back, after, most) = if forward {
        ("ASC", "DESC", ">", "MAX")
    } else {
        ("DESC", "ASC", "<", "MIN")
    };
    let mut bound = String::new();
    let mut starts = [String::new(), String::new()];
    // Rows of the cursor's day on its far side; `bound` would drop them anyway.
    let mut clamp = String::new();
    if let Some((date, id)) = cursor {
        let second = args.text(date.format("%F %T").to_string());
        let micros = args.text(date.format("0.%6f").to_string());
        bound = if let Some(id) = id {
            let id = args.id(id);
            format!(" AND ({SECOND},{MICROS},m.id){after}({second},{micros},{id})")
        } else {
            format!(" AND ({SECOND},{MICROS}){after}({second},{micros})")
        };
        let day = args.text(date.format("%FT").to_string());
        let t = args.text(date.format("%FT%T").to_string());
        // '~' sorts after every fraction and zone.
        clamp = if forward {
            format!(",substr({t},1,18)")
        } else {
            format!(",{second} || '~'")
        };
        starts = if forward {
            [
                format!(" AND m.date>={second} AND m.date<{day}"),
                format!(" AND m.date>={t}"),
            ]
        } else {
            [
                format!(" AND m.date>{day} AND m.date<={t} || '~'"),
                format!(" AND m.date<={second} || '~'"),
            ]
        };
    }
    // What the head can miss, as raw ranges: the space spelling, then T.
    let (spans, within) = if forward {
        (
            format!(
                "SELECT date,edge || '~' FROM last UNION ALL
                SELECT MAX(date,substr(edge,1,10) || 'T'{clamp}),replace(edge,' ','T') || '~' FROM last"
            ),
            "m.date>span.lo AND m.date<span.hi",
        )
    } else {
        (
            format!(
                "SELECT edge,MIN(date,substr(edge,1,10) || 'T'{clamp}) FROM last UNION ALL
                SELECT replace(edge,' ','T'),date FROM last"
            ),
            "m.date>=span.lo AND m.date<span.hi",
        )
    };
    let count = args.id(offset.saturating_add(limit));
    let last = args.id(offset.saturating_add(limit - 1));
    let limit = args.id(limit);
    let offset = args.id(offset);
    let rows = |columns: &str, from: &str| {
        format!(
            "SELECT m.id,{SECOND} AS second,{MICROS} AS micros{columns}
            FROM {from} WHERE {predicate}{bound}"
        )
    };
    let [near, far] = starts.map(|start| {
        rows(",m.date,m.rowid AS r", "messages m")
            + &start
            + &format!(" ORDER BY m.date {dir},m.rowid {back} LIMIT ")
    });
    let far = if cursor.is_some() {
        format!(" UNION ALL SELECT * FROM ({far}{count}-(SELECT COUNT(*) FROM near))")
    } else {
        String::new()
    };
    let tied = rows("", "last CROSS JOIN messages m");
    let rest = rows("", "span CROSS JOIN messages m");
    format!(
        " AND m.id IN (
            WITH near AS MATERIALIZED ({near}{count}), head AS MATERIALIZED (
                SELECT * FROM near{far}
            ), last AS (
                SELECT date,r,(SELECT {most}(second) FROM head) AS edge
                FROM head ORDER BY date {dir},r {back} LIMIT 1 OFFSET {last}
            ), span(lo,hi) AS ({spans})
            SELECT id FROM (
                SELECT id,second,micros FROM head
                UNION ALL {tied} AND m.date=last.date AND last.r{after}m.rowid
                UNION ALL {rest} AND {within}
            ) ORDER BY second {dir},micros {dir},id {dir} LIMIT {limit} OFFSET {offset}
        ) ORDER BY {SECOND} {dir},{MICROS} {dir},m.id {dir}"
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
                    let cursor = Some((date, after_id));
                    return sqlite_page(args, predicate, limit, offset, cursor, true);
                }
                if matches!(db, Database::Sqlite(_))
                    && after_id.is_none()
                    && (date.is_some() || before_id.is_none())
                {
                    // A cursor replaces the offset.
                    let offset = if date.is_some() { 0 } else { offset };
                    let cursor = date.map(|date| (date, before_id));
                    return sqlite_page(args, predicate, limit, offset, cursor, false);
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
    let source = chat
        .db()
        .sender_source(chat.principal.scope.limited())
        .await;
    let sender = source.join("m");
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
        FROM messages m {sender} {join} WHERE {predicate}{clause}"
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
        history::attach(
            chat,
            batch,
            &ids,
            matches!(window, Window::Date(..)),
            source,
        )
        .await?;
        media::attach(chat, batch, &ids).await?;
    }
    if !rows.is_empty() {
        media::senders(chat, &mut rows, source).await?;
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SQLITE_ORDER: &str = "substr(m.date,1,19) DESC,
    substr(substr(m.date,21) || '000000',1,6) DESC, m.id DESC";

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
            let offset = if date.is_some() { 0 } else { offset };
            let cursor = date.map(|date| (date, before_id));
            sqlite_page(&mut args, &predicate, limit, offset, cursor, false)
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
        let clause = sqlite_page(&mut args, &predicate, 50, 50_000, None, false);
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

    async fn dated(db: &Database, args: Args, sql: String) -> Vec<(NaiveDateTime, i64)> {
        let rows = args.rows(db, sql).await.ok().unwrap();
        rows.iter()
            .map(|row| {
                let date = calendar::cursor(row["date"].as_str().unwrap());
                (date.ok().unwrap(), row["id"].as_i64().unwrap())
            })
            .collect()
    }

    // A page read in full: every match, sorted by the date that the client gets.
    fn scanned_page(
        mut rows: Vec<(NaiveDateTime, i64)>,
        limit: i64,
        offset: i64,
        cursor: Option<(NaiveDateTime, Option<i64>)>,
        forward: bool,
    ) -> Vec<(NaiveDateTime, i64)> {
        rows.sort_unstable();
        if !forward {
            rows.reverse();
        }
        rows.into_iter()
            .filter(|&(date, id)| {
                let Some((cursor, cursor_id)) = cursor else {
                    return true;
                };
                let side = date.cmp(&cursor).then(
                    cursor_id.map_or(std::cmp::Ordering::Equal, |cursor_id| id.cmp(&cursor_id)),
                );
                if forward { side.is_gt() } else { side.is_lt() }
            })
            .skip(usize::try_from(offset).unwrap())
            .take(usize::try_from(limit).unwrap())
            .collect()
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

    // Few or many rows, on one second or over a month, in every spelling.
    // Two accounts share chat 10. Ids run against the dates.
    async fn random_chat(dice: &mut Dice) -> (Database, Vec<NaiveDateTime>) {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let days = dice.pick(&[1, 2, 4, 30]);
        let seconds = dice.pick(&[1, 3, 60, 86_400]);
        let rows = dice.pick(&[1, 20, 80, 200]);
        let t_of_ten = dice.pick(&[0, 1, 5, 10]);
        let zones = dice.pick(&[1, 3]);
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
            let date = format!(
                "{}{fraction}{}",
                whole.format(form),
                dice.pick(&["", "Z", "+00:00"][..zones])
            );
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

    // In four parts, which run side by side.
    #[tokio::test]
    async fn sqlite_page_matches_a_full_scan_in_both_directions_1() {
        compare_with_a_full_scan(1).await;
    }

    #[tokio::test]
    async fn sqlite_page_matches_a_full_scan_in_both_directions_2() {
        compare_with_a_full_scan(2).await;
    }

    #[tokio::test]
    async fn sqlite_page_matches_a_full_scan_in_both_directions_3() {
        compare_with_a_full_scan(3).await;
    }

    #[tokio::test]
    async fn sqlite_page_matches_a_full_scan_in_both_directions_4() {
        compare_with_a_full_scan(4).await;
    }

    async fn compare_with_a_full_scan(seed: u64) {
        let mut dice = Dice(seed);
        let filters = every_filter();
        let mut compared = vec![[0; 2]; filters.len()];
        for _ in 0..15 {
            let (db, dates) = random_chat(&mut dice).await;
            let chat = chat(&db, dice.roll(4) == 0);
            for (filter, compared) in filters.iter().zip(&mut compared) {
                for _ in 0..12 {
                    let date = dice.pick(&dates)
                        + chrono::Duration::seconds(dice.pick(&[0, 0, 0, -1, 40_000]));
                    let id = dice.pick(&[None, Some(0), Some(500), Some(2000)]);
                    let limit = dice.pick(&[1, 2, 7, 50, 500]);
                    let offset = dice.pick(&[0, 0, 1, 5, 60, 300]);
                    let forward = dice.roll(2) == 1;
                    // Only a backward page can start without a cursor.
                    let newest = !forward && dice.roll(4) == 0;
                    let cursor = (!newest).then_some((date, id));
                    let mut args = Args::scoped(&chat);
                    let (predicate, _) = filter.predicate(&chat, &mut args).await.ok().unwrap();
                    let all = format!("SELECT m.id,m.date FROM messages m WHERE {predicate}");
                    let expected =
                        scanned_page(dated(&db, args, all).await, limit, offset, cursor, forward);
                    let mut args = Args::scoped(&chat);
                    let (predicate, _) = filter.predicate(&chat, &mut args).await.ok().unwrap();
                    let clause = sqlite_page(&mut args, &predicate, limit, offset, cursor, forward);
                    let page =
                        format!("SELECT m.id,m.date FROM messages m WHERE {predicate}{clause}");
                    assert_eq!(
                        dated(&db, args, page).await,
                        expected,
                        "{cursor:?} {limit} {offset} {forward}"
                    );
                    compared[usize::from(forward)] += usize::from(!expected.is_empty());
                }
            }
        }
        // Every filter must have compared rows both ways, not only empty pages.
        assert!(compared.iter().flatten().all(|&n| n > 5), "{compared:?}");
    }

    // Page by page, each from the last date the client got. A zone read as a
    // fraction hides the row or brings it back for ever.
    #[tokio::test]
    async fn sqlite_pages_bring_every_spelling_of_a_date_once() {
        let db = tied().await;
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let mut sql = String::from("DELETE FROM message_versions; DELETE FROM messages;");
        let mut id = 1000;
        for second in ["05:00:00", "05:00:01", "23:59:59"] {
            for separator in [' ', 'T'] {
                for fraction in ["", ".1", ".123", ".123456"] {
                    // The viewer shows the clock time of any zone as it is stored.
                    for zone in ["", "Z", "+00:00", "+02:00", "-03:30"] {
                        id -= 1;
                        sql.push_str(&format!(
                            "INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
                             VALUES(1,10,{id},'2025-01-01{separator}{second}{fraction}{zone}',0,0);"
                        ));
                    }
                }
            }
        }
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(pool)
            .await
            .unwrap();
        let scope =
            |args: &mut Args| format!("m.account_id={} AND m.chat_id={}", args.id(1), args.id(10));
        let mut args = Args::default();
        let all = format!(
            "SELECT m.id,m.date FROM messages m WHERE {}",
            scope(&mut args)
        );
        let all = dated(&db, args, all).await;
        assert_eq!(all.len(), 120);
        for (forward, start) in [
            (true, "2025-01-01 00:00:00"),
            (false, "2025-01-02 00:00:00"),
        ] {
            let start = NaiveDateTime::parse_from_str(start, "%F %T").unwrap();
            for limit in [1, 7, 50] {
                let mut walked = Vec::new();
                let mut cursor = Some((start, None));
                while walked.len() <= all.len() {
                    let mut args = Args::default();
                    let predicate = scope(&mut args);
                    let clause = sqlite_page(&mut args, &predicate, limit, 0, cursor, forward);
                    let page =
                        format!("SELECT m.id,m.date FROM messages m WHERE {predicate}{clause}");
                    let page = dated(&db, args, page).await;
                    let Some(&(date, id)) = page.last() else {
                        break;
                    };
                    cursor = Some((date, Some(id)));
                    walked.extend(page);
                }
                let expected = scanned_page(all.clone(), 500, 0, None, forward);
                assert_eq!(walked, expected, "{forward} {limit}");
            }
        }
    }

    #[tokio::test]
    async fn sqlite_page_seeks_the_date_index() {
        let db = tied().await;
        let date = NaiveDateTime::parse_from_str("2025-01-01 00:00:07.1", "%F %T%.f").unwrap();
        for (cursor, forward) in [
            (Some((date, None)), true),
            (Some((date, Some(955))), true),
            (Some((date, None)), false),
            (Some((date, Some(955))), false),
        ] {
            let mut args = Args::default();
            let predicate = format!("m.account_id={} AND m.chat_id={}", args.id(1), args.id(10));
            let clause = sqlite_page(&mut args, &predicate, 50, 0, cursor, forward);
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

    // The plan names the index, not how far it is read. 5,000 messages on one
    // day: a page must cost the page, not the rest of the day.
    #[tokio::test]
    async fn sqlite_page_reads_no_more_of_a_busy_day_than_the_page() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let noon = NaiveDateTime::parse_from_str("2025-01-01 12:00:00", "%F %T").unwrap();
        // Spaces, T, both, and spaces with a filter that nothing after the page
        // matches: a full page must not look for more in the other spelling.
        for (separator, filter, every) in [
            ("' '", "", 17),
            ("'T'", "", 17),
            ("substr(' T',i%2+1,1)", "", 17),
            ("' '", " AND m.is_pinned=1", 60),
        ] {
            let db = tied().await;
            let Database::Sqlite(pool) = &db else {
                unreachable!()
            };
            let steps = std::sync::Arc::new(AtomicUsize::new(0));
            let mut one = pool.acquire().await.unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "DELETE FROM message_versions; DELETE FROM messages;
                 WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<4999)
                 INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned)
                 SELECT 1,10,i+1,replace(datetime('2025-01-01',(i*{every}) || ' seconds'),' ',{separator}),0,ABS(i*{every}-43200)<=70*{every} FROM n"
            )))
            .execute(&mut *one)
            .await
            .unwrap();
            let counter = steps.clone();
            one.lock_handle()
                .await
                .unwrap()
                .set_progress_handler(1, move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    true
                });
            drop(one);
            for forward in [true, false] {
                let mut args = Args::default();
                let predicate = format!(
                    "m.account_id={} AND m.chat_id={}{filter}",
                    args.id(1),
                    args.id(10)
                );
                let cursor = Some((noon, Some(0)));
                let clause = sqlite_page(&mut args, &predicate, 50, 0, cursor, forward);
                let sql = format!("SELECT m.id FROM messages m WHERE {predicate}{clause}");
                steps.store(0, Ordering::Relaxed);
                assert_eq!(args.rows(&db, sql).await.ok().unwrap().len(), 50);
                let steps = steps.load(Ordering::Relaxed);
                // About 7,000 here; the rest of the day alone is over 30,000.
                assert!(
                    (1_000..15_000).contains(&steps),
                    "{separator} {filter} {forward} {steps}"
                );
            }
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
