use crate::{
    Error, Grants, Result, Shared, User,
    cursor::{self, Kind, Position},
    iso, parse_date, private, user, visible_sql,
};
use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::NaiveDateTime;
use serde_json::{Value, json};
use sqlx::AssertSqlSafe;
use std::{cmp::Reverse, collections::HashMap};
use ta_db::Database;
use ta_scope::Principal;

const NOT_FOUND: Error = Error(StatusCode::NOT_FOUND, "Chat not found");

struct Filter {
    grants: Grants,
    chat: Option<i64>,
    private_account: Option<i64>,
    since: Option<NaiveDateTime>,
    before: Option<NaiveDateTime>,
    after: Option<Position>,
    limit: usize,
}

async fn resolve(
    db: &Database,
    principal: &Principal,
    chat_ref: &str,
) -> Result<(i64, Option<i64>)> {
    let (account, chat, kind) = with_pool!(db, |pool| sqlx::query_as::<_, (i64, i64, String)>(
        "SELECT CAST(account_id AS BIGINT), id, type FROM chats WHERE ref=$1"
    )
    .bind(chat_ref)
    .fetch_optional(pool)
    .await)?
    .ok_or(NOT_FOUND)?;
    if !principal.scope.allows(account, chat, chat_ref) {
        return Err(NOT_FOUND);
    }
    Ok((chat, (kind == "private").then_some(account)))
}

fn invalid(param: &str, kind: &str, msg: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({"detail":[{
            "loc":["query",param],"msg":msg,"type":kind
        }]})),
    )
        .into_response()
}

pub(crate) async fn read(
    State(state): State<Shared>,
    principal: User,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response> {
    let principal = user(principal)?;
    let limit = match params
        .get("limit")
        .map_or("50", String::as_str)
        .trim()
        .parse::<i64>()
    {
        Ok(n @ 1..=200) => n as usize,
        Ok(n) if n < 1 => {
            return Ok(invalid(
                "limit",
                "greater_than_equal",
                "Input should be greater than or equal to 1",
            ));
        }
        Ok(_) => {
            return Ok(invalid(
                "limit",
                "less_than_equal",
                "Input should be less than or equal to 200",
            ));
        }
        Err(_) => {
            return Ok(invalid(
                "limit",
                "int_parsing",
                "Input should be a valid integer",
            ));
        }
    };
    let reactions = match params
        .get("reactions")
        .map_or("false", String::as_str)
        .to_ascii_lowercase()
        .as_str()
    {
        "true" | "yes" | "on" | "y" | "t" | "1" => true,
        "false" | "no" | "off" | "n" | "f" | "0" => false,
        _ => {
            return Ok(invalid(
                "reactions",
                "bool_parsing",
                "Input should be a valid boolean",
            ));
        }
    };
    let date = |name, detail| {
        params
            .get(name)
            .filter(|v| !v.is_empty())
            .map(|s| parse_date(s).ok_or(Error(StatusCode::BAD_REQUEST, detail)))
            .transpose()
    };
    let since = date("since", "Invalid since date. Use ISO 8601.")?;
    let before = date("before", "Invalid before date. Use ISO 8601.")?;
    let after = if let Some(token) = params.get("cursor") {
        Some(Position::open(cursor::key(&state).await?, token)?)
    } else {
        None
    };
    let (chat, private_account) = if let Some(chat_ref) = params.get("chat_ref") {
        let (chat, account) = resolve(&state.db, &principal, chat_ref).await?;
        (Some(chat), account)
    } else {
        (None, None)
    };
    let filter = Filter {
        grants: Grants::new(&principal.scope),
        chat,
        private_account,
        since,
        before,
        after,
        limit,
    };
    let key = cursor::key(&state).await?;
    let mut page = Vec::new();
    for kind in [
        Kind::Deleted,
        Kind::Edited,
        Kind::Transcript,
        Kind::Reaction,
    ] {
        if (kind == Kind::Transcript && principal.no_download)
            || (kind == Kind::Reaction && !reactions)
        {
            continue;
        }
        for row in stream(&state.db, &filter, kind).await? {
            page.push((
                Position {
                    date: row.at,
                    kind: Reverse(kind),
                    keys: [row.k0, row.k1, row.k2],
                },
                row,
            ));
        }
    }
    page.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    let mut changes = Vec::new();
    for (position, row) in page.into_iter().take(limit) {
        changes.push(row.change(position.kind.0, position.seal(key)?));
    }
    let last = changes.last().filter(|_| changes.len() == limit);
    Ok(private(json!({
        "next_cursor":last.map(|v| &v["cursor"]),
        "next_before":last.map(|v| &v["date"]),
        "changes":changes,
    })))
}

#[derive(sqlx::FromRow)]
struct Event {
    at: NaiveDateTime,
    k0: i64,
    k1: i64,
    k2: i64,
    message_id: i64,
    sender_name: Option<String>,
    chat_ref: String,
    chat_type: String,
    title: Option<String>,
    first_name: Option<String>,
    last_name: Option<String>,
    username: Option<String>,
    body: Option<String>,
    old_text: Option<String>,
    language: Option<String>,
    emoji: Option<String>,
    count_before: Option<i64>,
    count_after: Option<i64>,
}

impl Event {
    fn change(self, kind: Kind, cursor: String) -> Value {
        let name = [self.first_name, self.last_name]
            .into_iter()
            .flatten()
            .filter(|v| !v.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let title = [self.title, Some(name), self.username]
            .into_iter()
            .flatten()
            .find(|v| !v.is_empty())
            .unwrap_or_default();
        let mut event = json!({
            "kind":kind, "date":iso(self.at),"cursor":cursor,
            "chat":{"ref":self.chat_ref,"title":title,"type":self.chat_type},
            "message_id":self.message_id,"sender_name":self.sender_name
        });
        if kind == Kind::Edited {
            event["old_text"] = json!(self.old_text);
            event["new_text"] = json!(self.body);
        } else {
            event["text"] = json!(self.body);
        }
        if kind == Kind::Transcript {
            event["language"] = json!(self.language);
        }
        if kind == Kind::Reaction {
            event["emoji"] = json!(self.emoji);
            event["count_before"] = json!(self.count_before);
            event["count_after"] = json!(self.count_after);
            event["count"] = json!(self.count_before.zip(self.count_after).map(|(a, b)| a - b));
        }
        event
    }
}

// Each stream projects the message key, date, tie-break keys and its own
// payload. Keep the date window inside the duplicate check, but apply the
// cursor only outside it, so a lower copy on an earlier page stays suppressed.
// `event_at` is the sort and page key. SQLite accepts both Python's six-digit
// fractions and bare seconds, so it compares a fixed-width form of the
// timestamp; that exact expression on the table's own column is what the
// change indexes cover, so the newest page reads the index instead of sorting
// the whole stream.
// `lower` builds the rows the duplicate check reads for a lower copy of an
// event, which it looks up by message.
fn source(db: &Database, kind: Kind, lower: bool) -> String {
    let sqlite = matches!(db, Database::Sqlite(_));
    macro_rules! at {
        ($column:literal) => {
            if sqlite {
                ta_db::sqlite_event_at!($column)
            } else {
                $column
            }
        };
    }
    match kind {
        Kind::Deleted => format!(
            "SELECT account_id, chat_id, id AS message_id, deleted_at AS observed,
            {} AS event_at,
            account_id AS k0, chat_id AS k1, id AS k2, text AS detail, sender_name,
            NULL AS language, NULL AS emoji, NULL AS previous_count, NULL AS count
            FROM messages WHERE is_deleted=1 AND deleted_at IS NOT NULL",
            at!("deleted_at")
        ),
        Kind::Edited => format!(
            "SELECT account_id, chat_id, message_id, captured_at AS observed,
            {} AS event_at,
            id AS k0, 0 AS k1, 0 AS k2, text AS detail,
            NULL AS language, NULL AS emoji, NULL AS previous_count, NULL AS count
            FROM message_versions",
            at!("captured_at")
        ),
        // One join per owner table, as 9.x does, so each transcript finds its
        // owner by primary key. A join against the union of both tables made
        // SQLite read every media row to index the union first.
        Kind::Transcript => {
            let owner = |id: &str, current: u8, join: &str| {
                format!(
                    "SELECT t.account_id, o.chat_id, o.message_id, t.completed_at AS observed,
                    {} AS event_at,
                    t.id AS k0, o.chat_id AS k1, o.message_id AS k2, t.text AS detail,
                    t.language, NULL AS emoji, NULL AS previous_count, NULL AS count,
                    {current} AS is_current
                    {join}
                      ON o.account_id=t.account_id AND o.{id}=t.media_id
                    WHERE t.status='done' AND t.completed_at IS NOT NULL",
                    at!("t.completed_at")
                )
            };
            if lower {
                // A lower copy counts only as current media (`identity`), so
                // only `media` is read, from the message: idx_media_message,
                // then the transcript by (account_id, media_id), as 9.x does.
                // Without statistics SQLite would start from every done
                // transcript; CROSS JOIN keeps `media` outer. PostgreSQL has
                // no CROSS JOIN ... ON and plans from its own statistics.
                return owner(
                    "id",
                    1,
                    if sqlite {
                        "FROM media o CROSS JOIN media_transcripts t"
                    } else {
                        "FROM media o JOIN media_transcripts t"
                    },
                );
            }
            if !sqlite {
                // Keep one ordered scan of done transcripts. Joining the full
                // stream twice before UNION ALL builds parallel hash tables
                // of owners and sorts every hit before applying the limit.
                return "SELECT t.account_id, o.chat_id, o.message_id, t.completed_at AS observed,
                    t.completed_at AS event_at, t.id AS k0, o.chat_id AS k1, o.message_id AS k2,
                    t.text AS detail, t.language, NULL AS emoji, NULL AS previous_count, NULL AS count
                    FROM media_transcripts t CROSS JOIN LATERAL (
                        SELECT chat_id, message_id FROM media
                        WHERE account_id=t.account_id AND id=t.media_id
                        UNION ALL
                        SELECT chat_id, message_id FROM media_versions
                        WHERE account_id=t.account_id AND media_id=t.media_id
                    ) o WHERE t.status='done' AND t.completed_at IS NOT NULL".into();
            }
            format!(
                "{} UNION ALL {}",
                owner("id", 1, "FROM media_transcripts t JOIN media o"),
                owner(
                    "media_id",
                    0,
                    "FROM media_transcripts t JOIN media_versions o"
                )
            )
        }
        Kind::Reaction => format!(
            "SELECT account_id, chat_id, message_id, observed_at AS observed,
            {} AS event_at,
            id AS k0, 0 AS k1, 0 AS k2, NULL AS detail,
            NULL AS language, emoji, previous_count, count
            FROM reaction_history WHERE count<previous_count",
            at!("observed_at")
        ),
    }
}

fn identity(db: &Database, kind: Kind) -> &'static str {
    match kind {
        Kind::Deleted => "TRUE",
        Kind::Edited => "lo.detail IS NOT DISTINCT FROM e.detail",
        // Historical owners contribute hits. The adapter checks for a
        // duplicate transcript against the lower copy's current media only.
        Kind::Transcript => "lo.is_current=1 AND lo.detail IS NOT DISTINCT FROM e.detail",
        Kind::Reaction => match db {
            Database::Sqlite(_) => {
                "lo.emoji=e.emoji AND lo.count=e.count AND lo.previous_count=e.previous_count
                AND abs(julianday(lo.observed)-julianday(e.observed))*86400 <= 900"
            }
            Database::Postgres(_) => {
                "lo.emoji=e.emoji AND lo.count=e.count AND lo.previous_count=e.previous_count
                AND abs(extract(epoch FROM lo.observed-e.observed)) <= 900"
            }
        },
    }
}

// With a cursor, `after` adds a plain `event_at <= cursor` beside the
// cursor's OR, as 9.x does, so a deep page seeks the event index to the
// cursor instead of reading every newer row (adapter.py:215-236).
pub(crate) fn stream_sql(db: &Database, kind: Kind, after: bool) -> String {
    let bound = if after { "AND e.event_at <= $8" } else { "" };
    let (body, old_text) = match kind {
        Kind::Transcript | Kind::Deleted => ("e.detail", "NULL"),
        Kind::Edited => ("m.text", "e.detail"),
        _ => ("m.text", "NULL"),
    };
    // Keep the event index on the outside of the PostgreSQL page walk.
    // OFFSET 0 prevents flattening these point lookups back into a join
    // that can sort the entire archive. The duplicate probe stays free to
    // start from the message key, including on deep cursor pages.
    let pg = matches!(db, Database::Postgres(_));
    let (message, sender) = if kind == Kind::Deleted {
        // The event is already the message, as in the 9.x deleted stream.
        ("", "e.sender_name")
    } else if pg {
        (
            "CROSS JOIN LATERAL (
            SELECT sender_name, text FROM messages
            WHERE account_id=e.account_id AND chat_id=e.chat_id AND id=e.message_id OFFSET 0
        ) m",
            "m.sender_name",
        )
    } else {
        (
            "JOIN messages m ON m.account_id=e.account_id AND m.chat_id=e.chat_id AND m.id=e.message_id",
            "m.sender_name",
        )
    };
    let eligible = |name: &str, rows: &str, page: bool| {
        let chat = if pg && page {
            "CROSS JOIN LATERAL (
                SELECT * FROM visible WHERE account_id=s.account_id AND id=s.chat_id OFFSET 0
            ) c"
        } else {
            "JOIN visible c ON c.account_id=s.account_id AND c.id=s.chat_id"
        };
        format!(
            "{name} AS NOT MATERIALIZED (
            SELECT s.*, c.ref AS chat_ref, c.type AS chat_type,
                   c.title, c.first_name, c.last_name, c.username
            FROM ({rows}) s {chat}
            WHERE (CAST($4 AS BIGINT) IS NULL OR
                (s.chat_id=$4 AND ((CAST($5 AS BIGINT) IS NULL AND c.type<>'private') OR s.account_id=$5)))
              AND ($6 IS NULL OR s.event_at >= $6)
              AND ($7 IS NULL OR s.event_at < $7)
        )"
        )
    };
    let events = eligible("eligible", "SELECT * FROM events", true);
    let lower = eligible("lower_copies", &source(db, kind, true), false);
    format!("WITH visible AS NOT MATERIALIZED ({}),
        events AS NOT MATERIALIZED (
            SELECT src.* FROM ({}) src
        ),
        {events},
        {lower}
        SELECT e.event_at AS at, CAST(e.k0 AS BIGINT) AS k0, CAST(e.k1 AS BIGINT) AS k1,
               CAST(e.k2 AS BIGINT) AS k2, e.message_id, {sender}, e.chat_ref, e.chat_type,
               e.title, e.first_name, e.last_name, e.username, {body} AS body,
               {old_text} AS old_text, e.language, e.emoji,
               CAST(e.previous_count AS BIGINT) AS count_before, CAST(e.count AS BIGINT) AS count_after
        FROM eligible e {message}
        WHERE (e.chat_type='private' OR NOT EXISTS (
            SELECT 1 FROM lower_copies lo
            WHERE lo.chat_type<>'private' AND lo.account_id<e.account_id
              AND lo.chat_id=e.chat_id AND lo.message_id=e.message_id AND {}
        ))
        AND ($8 IS NULL OR e.event_at < $8 OR (e.event_at=$8 AND
            (CAST($9 AS BIGINT)>0 OR ($9=0 AND (e.k0,e.k1,e.k2) < ($10,$11,$12)))))
        {bound}
        ORDER BY e.event_at DESC, e.k0 DESC, e.k1 DESC, e.k2 DESC LIMIT $13",
        visible_sql(db), source(db, kind, false), identity(db,kind))
}

async fn stream(db: &Database, filter: &Filter, kind: Kind) -> Result<Vec<Event>> {
    let Grants([ids, accounts, refs]) = &filter.grants;
    let after = filter.after.as_ref();
    let sql = stream_sql(db, kind, after.is_some());
    let rank = after.map_or(0, |p| kind as i64 - p.kind.0 as i64);
    let [a, b, c] = after.map_or([0; 3], |p| p.keys);
    macro_rules! fetch {
        ($pool:expr, $date:expr) => {
            sqlx::query_as(AssertSqlSafe(sql))
                .bind(ids)
                .bind(accounts)
                .bind(refs)
                .bind(filter.chat)
                .bind(filter.private_account)
                .bind(filter.since.map($date))
                .bind(filter.before.map($date))
                .bind(after.map(|p| $date(p.date)))
                .bind(rank)
                .bind(a)
                .bind(b)
                .bind(c)
                .bind(filter.limit as i64)
                .fetch_all($pool)
                .await?
        };
    }
    Ok(match db {
        Database::Sqlite(pool) => {
            fetch!(pool, ta_db::Stamp)
        }
        Database::Postgres(pool) => fetch!(pool, std::convert::identity),
    })
}
