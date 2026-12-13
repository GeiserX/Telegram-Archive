use crate::{Chat, Result, Viewer, calendar, db::Args, history, media, params::Params};
use axum::Json;
use chrono::NaiveDateTime;
use serde_json::{Value, json};
use ta_db::Database;

#[derive(Default)]
pub(crate) struct Filters {
    pub topic: Option<i64>,
    search: Option<String>,
    deleted: bool,
    edited: bool,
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

pub async fn messages(mut chat: Chat) -> Result<Json<Vec<Value>>> {
    let p = &mut chat.params;
    let limit = p.int("limit").unwrap_or(50);
    let offset = p.int("offset").unwrap_or(0);
    let before = p.string("before_date");
    let before_id = p.int("before_id");
    let after_id = p.int("after_id");
    let filters = Filters::read(p, false);
    p.finish()?;
    let date = before
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(calendar::cursor)
        .transpose()?;
    let window = Window::Page {
        limit,
        offset,
        date,
        before_id,
        after_id,
    };
    Ok(Json(read(&chat, &filters, window).await?))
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
    format!(
        "{bound} AND m.date >= COALESCE((
            SELECT substr(m.date,1,19) FROM messages m WHERE {predicate}{bound}
            ORDER BY m.date DESC LIMIT 1 OFFSET {edge}
        ), '')
        ORDER BY substr(m.date,1,19) DESC,
                 substr(substr(m.date,21) || '000000',1,6) DESC, m.id DESC
        LIMIT {limit} OFFSET {offset}"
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
                after_id,
            } => {
                if matches!(db, Database::Sqlite(_))
                    && after_id.is_none()
                    && (date.is_some() || before_id.is_none())
                {
                    return sqlite_page(args, predicate, limit, offset, date, before_id);
                }
                let limit = args.id(limit);
                if let Some(id) = after_id {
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
    if matches!(
        window,
        Window::Page {
            after_id: Some(_),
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
