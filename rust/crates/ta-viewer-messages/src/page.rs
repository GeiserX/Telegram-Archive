use crate::{Chat, Result, Viewer, calendar, db::Args, history, media, params::Params};
use axum::{
    Json,
    http::HeaderValue,
    response::{IntoResponse, Response},
};
use chrono::NaiveDateTime;
use serde_json::{Value, json};
use ta_db::Database;

// Metadata-only media kinds: they have a viewer chip but no file, so they
// never hold the viewer filter.
const METADATA_ONLY_MEDIA_TYPES: &[&str] = &[
    "contact",
    "geo",
    "poll",
    "venue",
    "dice",
    "invoice",
    "story",
    "giveaway",
    "giveaway_results",
    "geo_live",
    "game",
    "unsupported",
];

/// Set on `/api/chats/{ref}/messages` when `hide_pending_media=1` and the chat
/// still has hidden rows. The viewer shows its notice from this; it carries no
/// number, because the page query never computes one.
const HIDDEN_PENDING_MEDIA_HEADER: &str = "x-viewer-pending-media-hidden";

/// An actionable pending download blocks its message, with `md` as the media
/// alias. A terminal row (downloaded, `skip_reason` set, metadata-only kind,
/// or the lifetime attempt cap reached) does not. Every dynamic value is a
/// bound parameter.
fn actionable_pending_media_predicate(args: &mut Args, max_attempts: i64) -> String {
    let cap = args.id(max_attempts);
    let kinds = METADATA_ONLY_MEDIA_TYPES
        .iter()
        .map(|kind| args.text(*kind))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "md.downloaded = 0 AND md.skip_reason IS NULL AND COALESCE(md.download_attempts, 0) < {cap} \
         AND COALESCE(md.type, '') NOT IN ({kinds})"
    )
}

/// Hide a message when any of its media rows is still an actionable pending
/// download. A message with no media, only completed media, only terminal
/// skips, or only metadata-only rows stays visible.
fn pending_media_message_filter(args: &mut Args, max_attempts: i64) -> String {
    let predicate = actionable_pending_media_predicate(args, max_attempts);
    format!(
        "NOT EXISTS (SELECT 1 FROM media md \
         WHERE md.account_id = m.account_id AND md.chat_id = m.chat_id \
           AND md.message_id = m.id AND {predicate})"
    )
}

/// A service message is one whose `raw_data` carries a non-null `action_type`
/// (`chat_joined_by_request`, `chat_add_user`, ...). The viewer's existing
/// `serviceActionType` reads the same field. A missing `raw_data`, an object
/// without the key, and `{}` all stay visible. No user input is part of this
/// SQL.
fn service_message_filter_clause(postgres: bool) -> &'static str {
    if postgres {
        "(m.raw_data::jsonb ->> 'action_type') IS NULL"
    } else {
        "json_extract(m.raw_data, '$.action_type') IS NULL"
    }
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
    /// Hide service messages (a non-null `raw_data.action_type`).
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
            sql.push_str(" AND ");
            sql.push_str(service_message_filter_clause(matches!(
                chat.db(),
                Database::Postgres(_)
            )));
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

pub async fn messages(mut chat: Chat) -> Result<Response> {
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
/// same predicate as the page filter, so it stops at the first row.
async fn chat_has_actionable_pending_media(chat: &Chat) -> bool {
    let mut args = Args::scoped(chat);
    let predicate = actionable_pending_media_predicate(&mut args, chat.viewer.attempts);
    args.rows(
        chat.db(),
        format!(
            "SELECT 1 AS found FROM media md \
             WHERE md.account_id = $1 AND md.chat_id = $2 AND md.message_id IS NOT NULL \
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn service_filter_sql_matches_each_backend() {
        assert_eq!(
            service_message_filter_clause(false),
            "json_extract(m.raw_data, '$.action_type') IS NULL"
        );
        assert_eq!(
            service_message_filter_clause(true),
            "(m.raw_data::jsonb ->> 'action_type') IS NULL"
        );
    }
}
