use super::{
    Error, Page, Params, Reply, date,
    sql::{CHAT, FOLD, Grants, ORDER, SENDER, access, scoped_query},
};
use axum::{
    Extension, Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use chrono::NaiveDateTime;
use futures_util::TryStreamExt;
use regex::Regex;
use regex_syntax::hir::{ClassUnicode, ClassUnicodeRange};
use serde_json::{Value, json};
use std::sync::LazyLock;
use ta_db::Database;
use ta_scope::{ChatScope, Principal};
use ta_search::display::{self, JsonDialect, METADATA_ONLY_MEDIA_TYPES};

#[derive(Clone, Copy)]
pub(crate) struct AttemptCap(pub i64);

fn flag(params: &Params, name: &str, errors: &mut Vec<Value>) -> bool {
    let Some(value) = params.get(name) else {
        return false;
    };
    match value.to_ascii_lowercase().as_str() {
        "true" | "t" | "yes" | "y" | "on" | "1" => true,
        "false" | "f" | "no" | "n" | "off" | "0" => false,
        _ => {
            errors.push(json!({"type":"bool_parsing","loc":["query",name],
                "msg":"Input should be a valid boolean, unable to interpret input","input":value}));
            false
        }
    }
}

async fn service_filter(db: &Database) -> Result<&'static str, Error> {
    let dialect = match db {
        Database::Sqlite(_) => JsonDialect::Sqlite,
        Database::Postgres(pool) => {
            if sqlx::query_scalar::<_, bool>(
                "SELECT to_regprocedure('pg_input_is_valid(text,text)') IS NOT NULL",
            )
            .fetch_one(pool)
            .await?
            {
                JsonDialect::Postgres
            } else {
                JsonDialect::PostgresLegacy
            }
        }
    };
    Ok(display::service_message_filter_clause(dialect))
}

const SCAN_CAP: usize = 3000;
const LOOKAHEAD: usize = SCAN_CAP + 1;

/// The SQL prefilter: every text holding the tag in any simple case-fold
/// variant, which is exactly what the `(?i)` boundary regex can accept.
/// SQLite `lower()` and LIKE fold only ASCII, and PostgreSQL ILIKE folds by
/// the database locale, so each letter becomes the set of its variants
/// instead (`k` also matches the Kelvin sign, `s` the long s). Only true
/// variants are candidates, so unrelated tags never use up the scan cap.
/// SQLite reads it as a GLOB pattern, PostgreSQL as a regular expression.
/// Route validation admits only letters, digits and `_` after `#`, and `$`
/// before a cashtag. Any other character is still matched literally.
/// A cashtag matches case-sensitively, so its letters are not folded.
fn candidate(tag: &str, pg: bool) -> String {
    let fold = tag.starts_with('#');
    let mut out = String::from(if pg { "" } else { "*" });
    for c in tag.chars() {
        let mut class = ClassUnicode::new([ClassUnicodeRange::new(c, c)]);
        if fold {
            class.case_fold_simple();
        }
        let variants: String = class
            .iter()
            .flat_map(|range| range.start()..=range.end())
            .collect();
        match (variants.chars().count(), c) {
            (1, c) if pg && !c.is_alphanumeric() => {
                out.push('\\');
                out.push(c);
            }
            (1, '*' | '?' | '[') => {
                out.push('[');
                out.push(c);
                out.push(']');
            }
            (1, _) => out.push(c),
            _ => {
                out.push('[');
                out.push_str(&variants);
                out.push(']');
            }
        }
    }
    if !pg {
        out.push('*');
    }
    out
}

// Python's \w is letters, numbers and underscore, excluding combining marks.
static VALID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:#[\pL\pN_]{1,64}|\$[A-Z]{1,8})$").unwrap());
static NUMERIC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^#\d+$").unwrap());

pub(super) async fn search(
    State(db): State<Database>,
    principal: Option<Extension<Principal>>,
    Path(tag): Path<String>,
    Query(params): Query<Params>,
    cap: Option<Extension<AttemptCap>>,
) -> Reply {
    let Extension(user) = principal.ok_or_else(Error::unauthorized)?;
    let scope = params.get("scope").map(String::as_str).unwrap_or("all");
    let mut errors = Vec::new();
    if !matches!(scope, "all" | "mine" | "chat") {
        errors.push(json!({"loc":["query","scope"],"type":"string_pattern_mismatch","msg":"String should match pattern '^(chat|mine|all)$'","input":scope,"ctx":{"pattern":"^(chat|mine|all)$"}}));
    }
    let pending = flag(&params, "hide_pending_media", &mut errors) && scope == "chat";
    let service = flag(&params, "hide_service", &mut errors) && scope == "chat";
    let Page { limit, offset } = Page::parse(&params, 50, 200, None, errors)?;
    if !VALID.is_match(&tag) || NUMERIC.is_match(&tag) {
        return Err(Error::detail(
            StatusCode::BAD_REQUEST,
            "Not a recognizable #hashtag or $cashtag",
        ));
    }
    let chat = if scope == "chat" {
        let chat_ref = params
            .get("chat_ref")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                Error::detail(StatusCode::BAD_REQUEST, "scope=chat requires chat_ref")
            })?;
        Some(resolve(&db, &user.scope, chat_ref).await?)
    } else {
        None
    };

    let flags = if tag.starts_with('#') { "(?i)" } else { "" };
    let boundary = Regex::new(&format!(
        r"{flags}(?:^|[^\pL\pN_#$]){}(?:$|[^\pL\pN_])",
        regex::escape(&tag)
    ))
    .expect("validated literal tag");
    let grants = Grants::from(&user.scope);
    let pg = matches!(db, Database::Postgres(_));
    let pattern = candidate(&tag, pg);
    let prefilter = if pg { "m.text ~ $1" } else { "m.text GLOB $1" };
    let filter = match scope {
        "chat" => "m.account_id=$5 AND m.chat_id=$6",
        "mine" => "m.is_outgoing=1",
        _ => "TRUE",
    };
    let fold = if chat.is_some() { "TRUE" } else { FOLD };
    let mut visibility = String::new();
    if service {
        visibility.push_str(" AND ");
        visibility.push_str(service_filter(&db).await?);
    }
    if pending {
        // Parameters 1 through 6 carry text, grants, account and chat.
        let kinds = (8..8 + METADATA_ONLY_MEDIA_TYPES.len())
            .map(|i| format!("${i}"))
            .collect::<Vec<_>>()
            .join(", ");
        visibility.push_str(" AND ");
        visibility.push_str(&display::exclude_pending(
            &display::actionable_pending_media("$7", &kinds),
        ));
    }
    let cap = cap.map_or(5, |Extension(AttemptCap(max))| max);
    let sql = format!(
        "{}
        SELECT m.id, m.date, m.text, m.reply_to_top_id, m.is_outgoing, m.sender_name,
               s.id AS sender_account_id, c.ref AS chat_ref, c.title, c.first_name, c.last_name,
               c.type AS chat_type
        FROM messages m {CHAT} {SENDER}
        WHERE m.text IS NOT NULL AND {prefilter} AND {filter} AND {fold}{visibility}
        ORDER BY {ORDER} LIMIT {LOOKAHEAD}",
        access(pg)
    );

    // Stream the bounded candidate set. Keep only the requested page, and
    // stop after the lookahead on later pages where no count is required.
    let mut rows = match &db {
        Database::Sqlite(pool) => {
            let mut query = scoped_query!(sqlite, TagHit, sql, pattern, grants);
            if let Some((account, id)) = chat {
                query = query.bind(account).bind(id);
            }
            if pending {
                query = query.bind(cap);
                for kind in METADATA_ONLY_MEDIA_TYPES {
                    query = query.bind(*kind);
                }
            }
            query.fetch(pool)
        }
        Database::Postgres(pool) => {
            let mut query = scoped_query!(pg, TagHit, sql, pattern, grants);
            if let Some((account, id)) = chat {
                query = query.bind(account).bind(id);
            }
            if pending {
                query = query.bind(cap);
                for kind in METADATA_ONLY_MEDIA_TYPES {
                    query = query.bind(*kind);
                }
            }
            query.fetch(pool)
        }
    };
    let end = offset.saturating_add(limit);
    let mut scanned = 0;
    let mut matched = 0;
    let mut results = Vec::new();
    let mut capped = false;
    while let Some(row) = rows.try_next().await? {
        // One row past the cap only proves the scan stopped before the end.
        if scanned == SCAN_CAP {
            capped = true;
            break;
        }
        scanned += 1;
        if boundary.is_match(&row.text) {
            if (offset..end).contains(&matched) {
                results.push(row.json());
            }
            matched += 1;
            if offset > 0 && matched > end {
                break;
            }
        }
    }
    let more = matched > end;
    Ok(Json(json!({
        "tag": tag, "results": results, "has_more": more, "truncated": capped && !more,
        "total": (offset == 0).then_some(matched), "total_capped": (offset == 0).then_some(capped)
    })))
}

async fn resolve(db: &Database, scope: &ChatScope, chat_ref: &str) -> Result<(i32, i64), Error> {
    const SQL: &str = "SELECT account_id, id FROM chats WHERE ref=$1";
    let pair: Option<(i32, i64)> = match db {
        Database::Sqlite(pool) => {
            sqlx::query_as(SQL)
                .bind(chat_ref)
                .fetch_optional(pool)
                .await?
        }
        Database::Postgres(pool) => {
            sqlx::query_as(SQL)
                .bind(chat_ref)
                .fetch_optional(pool)
                .await?
        }
    };
    pair.filter(|&(account, id)| scope.allows(account.into(), id, chat_ref))
        .ok_or_else(|| Error::detail(StatusCode::NOT_FOUND, "Chat not found"))
}

#[derive(sqlx::FromRow)]
struct TagHit {
    id: i64,
    date: NaiveDateTime,
    text: String,
    reply_to_top_id: Option<i64>,
    is_outgoing: i32,
    sender_name: Option<String>,
    sender_account_id: Option<i32>,
    chat_ref: String,
    title: Option<String>,
    first_name: Option<String>,
    last_name: Option<String>,
    chat_type: String,
}

impl TagHit {
    fn json(self) -> Value {
        let title = self.title.filter(|s| !s.is_empty()).unwrap_or_else(|| {
            let name = [self.first_name, self.last_name]
                .into_iter()
                .flatten()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            if name.is_empty() {
                "Unknown".into()
            } else {
                name
            }
        });
        json!({
            "id": self.id, "date": date(self.date), "text": self.text,
            "reply_to_top_id": self.reply_to_top_id, "is_outgoing": self.is_outgoing,
            "sender_name": self.sender_name, "sender_account_id": self.sender_account_id,
            "chat_ref": self.chat_ref, "chat_title": title, "chat_type": self.chat_type,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::candidate;

    // Each tag matches its own text and nothing a metacharacter could reach.
    const LITERALS: [(&str, &str, &str); 6] = [
        ("#a.b", "x #A.B y", "x #axb y"),
        ("#c++", "x #c++ y", "x #cc y"),
        ("#x[1]", "x #X[1] y", "x #x1 y"),
        ("#a*b", "x #a*b y", "x #azzb y"),
        ("#a?b", "x #a?b y", "x #azb y"),
        ("$a|b(c)^{2}\\", "$a|b(c)^{2}\\", "$a"),
    ];

    #[tokio::test]
    async fn sqlite_pattern_matches_metacharacters_literally() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        for (tag, hit, miss) in LITERALS {
            let pattern = candidate(tag, false);
            let glob = |text: &'static str| {
                let pattern = pattern.clone();
                let pool = pool.clone();
                async move {
                    sqlx::query_scalar::<_, bool>("SELECT $1 GLOB $2")
                        .bind(text)
                        .bind(pattern)
                        .fetch_one(&pool)
                        .await
                        .unwrap()
                }
            };
            assert!(glob(hit).await, "{tag} {pattern} {hit}");
            assert!(!glob(miss).await, "{tag} {pattern} {miss}");
        }
    }

    #[test]
    fn postgres_pattern_escapes_every_metacharacter() {
        assert_eq!(candidate("#a.b", true), r"\#[Aa]\.[Bb]");
        assert_eq!(candidate("#c++", true), r"\#[Cc]\+\+");
        assert_eq!(candidate("#x[1]", true), r"\#[Xx]\[1\]");
        assert_eq!(candidate("$XY", true), r"\$XY");
        assert_eq!(candidate("$a|b(c)^{2}\\", true), r"\$a\|b\(c\)\^\{2\}\\");
        assert_eq!(candidate("#k\u{17f}", true), "\\#[Kk\u{212a}][Ss\u{17f}]");
    }
}
