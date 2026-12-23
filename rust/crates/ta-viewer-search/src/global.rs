use super::{
    Error, Page, Params, Reply,
    avatars::{Avatars, Key},
    date,
    sql::{CHAT, FOLD, Grants, ORDER, SENDER, access, scoped_query},
};
use axum::{
    Extension, Json,
    extract::{Query, State},
};
use chrono::NaiveDateTime;
use serde_json::{Value, json};
use std::collections::HashSet;
use ta_db::Database;
use ta_scope::Principal;
use ta_search::{PG_TSQUERY_FROM_SEARCH, fts_match_query, search_has_words};

const CAP: i64 = 10_000;

pub(super) async fn search(
    State(db): State<Database>,
    Extension(cache): Extension<Avatars>,
    principal: Option<Extension<Principal>>,
    Query(params): Query<Params>,
) -> Reply {
    let Extension(user) = principal.ok_or_else(Error::unauthorized)?;
    let mut errors = Vec::new();
    let q = params.get("q");
    match q.map(|q| q.chars().count()) {
        None=>errors.push(json!({"loc":["query","q"],"type":"missing","msg":"Field required","input":null})),
        Some(0)=>errors.push(json!({"loc":["query","q"],"type":"string_too_short","msg":"String should have at least 1 character","input":q,"ctx":{"min_length":1}})),
        Some(1..=500)=>(),
        _=>errors.push(json!({"loc":["query","q"],"type":"string_too_long","msg":"String should have at most 500 characters","input":q,"ctx":{"max_length":500}})),
    }
    let page = Page::parse(&params, 20, 100, Some(5000), errors)?;
    let q = q.expect("validated required query");
    let mut indexed = true;
    let mut total = (page.offset == 0).then_some(0);
    let mut rows = Vec::new();
    if search_has_words(q) {
        let (messages, transcripts, history) = indexes(&db).await?;
        indexed = messages;
        if indexed {
            let pg = matches!(db, Database::Postgres(_));
            let term = if pg {
                q.clone()
            } else {
                fts_match_query(q).expect("search has words")
            };
            let query = Search {
                pg,
                term,
                grants: Grants::from(&user.scope),
                transcripts: transcripts && !user.no_download,
                history,
            };
            let mut dense = false;
            if pg || total.is_some() {
                let count = query.count(&db).await?;
                dense = count >= CAP;
                total = total.map(|_| count);
            }
            rows = query.rows(&db, &page, dense).await?;
        }
    }
    let more = rows.len() > page.limit;
    rows.truncate(page.limit);
    let chats: Vec<_> = rows
        .iter()
        .filter(|r| !r.removed)
        .map(|r| (r.chat_account_id, r.chat_id))
        .collect();
    let source = db.sender_source(user.scope.limited()).await;
    let rules = db.avatar_photos(&chats, source).await;
    let avatars = cache
        .lookup(
            rows.iter()
                .filter(|r| !r.removed)
                .map(|r| {
                    let rule = rules
                        .get(&(r.chat_account_id, r.chat_id))
                        .cloned()
                        .unwrap_or_default();
                    (r.avatar_key(), rule)
                })
                .collect(),
        )
        .await;
    let results: Vec<_> = rows.into_iter().map(|hit| hit.json(&avatars)).collect();
    Ok(Json(json!({
        "query": q, "limit": page.limit, "offset": page.offset, "indexed": indexed,
        "has_more": more, "total": total, "total_capped": total.map(|n| n >= CAP),
        "results": results,
    })))
}

// Probe the same objects as the queries, including the connection's search path.
async fn indexes(db: &Database) -> sqlx::Result<(bool, bool, bool)> {
    match db {
        Database::Sqlite(pool) => sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='messages_fts'),
                    EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='media_transcripts_fts'),
                    EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='avatar_history')"
        ).fetch_one(pool).await,
        Database::Postgres(pool) => sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM pg_attribute WHERE attrelid=to_regclass('messages')
                           AND attname='text_search' AND NOT attisdropped),
                    EXISTS(SELECT 1 FROM pg_attribute WHERE attrelid=to_regclass('media_transcripts')
                           AND attname='text_search' AND NOT attisdropped),
                    to_regclass('avatar_history') IS NOT NULL"
        ).fetch_one(pool).await,
    }
}

struct Search {
    pg: bool,
    term: String,
    grants: Grants,
    transcripts: bool,
    history: bool,
}

impl Search {
    // The two indexes produce independent key sets. An edit may have moved
    // the transcribed attachment into media_versions.
    fn sides(&self, tail: &str) -> String {
        let predicate = if self.pg {
            format!("m.text_search @@ {PG_TSQUERY_FROM_SEARCH}")
        } else {
            "m.rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH $1)".into()
        };
        // A grant on chats alone lets PostgreSQL read every text hit before
        // joining the allowed chats. Give both hit sets the account key too.
        // Equality on one account also propagates through the owner joins.
        let account = match (self.pg, self.grants.accounts.as_deref()) {
            (true, Some([_])) => "m.account_id=($3::bigint[])[1] AND ",
            (true, Some(_)) => "m.account_id=ANY($3::bigint[]) AND ",
            _ => "",
        };
        let mut sql = format!(
            "{}, body_hits AS (
            SELECT m.account_id, m.chat_id, m.id, m.date, 0 AS via
            FROM messages m {CHAT} WHERE {account}{predicate} AND {FOLD} {tail}
        )",
            access(self.pg)
        );
        if self.transcripts {
            let predicate = if self.pg {
                format!("t.text_search @@ {PG_TSQUERY_FROM_SEARCH}")
            } else {
                "t.id IN (SELECT rowid FROM media_transcripts_fts WHERE media_transcripts_fts MATCH $1)".into()
            };
            sql.push_str(&format!(", voice_hits AS (
                SELECT DISTINCT m.account_id, m.chat_id, m.id, m.date, 1 AS via
                FROM media_transcripts t JOIN (
                    SELECT account_id, id AS media_id, chat_id, message_id FROM media
                    UNION ALL
                    SELECT account_id, media_id, chat_id, message_id FROM media_versions
                ) o ON o.account_id=t.account_id AND o.media_id=t.media_id
                JOIN messages m ON m.account_id=o.account_id AND m.chat_id=o.chat_id AND m.id=o.message_id
                {CHAT} WHERE {account}{predicate} AND {FOLD} {tail}
            )"));
        }
        sql
    }

    async fn count(&self, db: &Database) -> sqlx::Result<i64> {
        let sides = self.sides(&format!("LIMIT {CAP}"));
        let union = if self.transcripts {
            "UNION SELECT account_id, chat_id, id FROM voice_hits"
        } else {
            ""
        };
        let sql = format!(
            "{sides} SELECT COUNT(*) FROM (
            SELECT account_id, chat_id, id FROM body_hits {union} LIMIT {CAP}
        ) counted"
        );
        let (count,) = match db {
            Database::Sqlite(pool) => {
                scoped_query!(sqlite, (i64,), sql, &self.term, self.grants)
                    .fetch_one(pool)
                    .await?
            }
            Database::Postgres(pool) => {
                scoped_query!(pg, (i64,), sql, &self.term, self.grants)
                    .fetch_one(pool)
                    .await?
            }
        };
        Ok(count)
    }

    fn page_sql(&self, walk: bool) -> String {
        // The top N of the union fits inside the union of each side's top N.
        let tail = if walk {
            format!("ORDER BY {ORDER} LIMIT ($5 + $6)")
        } else {
            String::new()
        };
        let sides = self.sides(&tail);
        let materialize = if walk { "" } else { "MATERIALIZED" };
        let (union, keys) = if self.transcripts {
            (
                "UNION ALL SELECT * FROM voice_hits",
                "SELECT account_id, chat_id, id, date, MIN(via) AS via FROM hits GROUP BY account_id, chat_id, id, date",
            )
        } else {
            ("", "SELECT * FROM hits")
        };
        let removed = if self.history {
            "c.avatar_photo_id IS NULL AND COALESCE((
                SELECT photo_id IS NULL FROM avatar_history a
                WHERE a.account_id=c.account_id AND a.chat_id=c.id
                ORDER BY seen_at DESC, a.id DESC LIMIT 1
            ), FALSE)"
        } else {
            "FALSE"
        };
        format!("{sides}, hits AS {materialize} (
            SELECT * FROM body_hits {union}
        ), page AS (
            {keys} ORDER BY date DESC, account_id DESC, chat_id DESC, id DESC
            LIMIT $5 OFFSET $6
        )
        SELECT m.id, m.date, m.text, m.sender_name, s.id AS sender_account_id,
               m.is_deleted, f.title AS topic_title, p.via, m.chat_id,
               c.ref AS chat_ref, c.title, c.first_name, c.last_name, c.username, c.type AS kind,
               c.is_forum, c.account_deleted_at, ({removed}) AS removed,
               c.account_id AS chat_account_id
        FROM page p JOIN messages m ON m.account_id=p.account_id AND m.chat_id=p.chat_id AND m.id=p.id
        {CHAT} {SENDER}
        LEFT JOIN forum_topics f ON f.account_id=m.account_id AND f.chat_id=m.chat_id
             AND f.id=COALESCE(m.reply_to_top_id, 1)
        ORDER BY {ORDER}")
    }

    async fn rows(&self, db: &Database, page: &Page, dense: bool) -> sqlx::Result<Vec<Hit>> {
        // Both values are bounded by the global route's query validation.
        let limit = (page.limit + 1) as i64;
        let offset = page.offset as i64;
        match db {
            Database::Sqlite(pool) => {
                scoped_query!(sqlite, Hit, self.page_sql(false), &self.term, self.grants)
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(pool)
                    .await
            }
            Database::Postgres(pool) => {
                if dense {
                    let mut tx = pool.begin().await?;
                    sqlx::query("SET LOCAL statement_timeout = 2000")
                        .execute(&mut *tx)
                        .await?;
                    let result =
                        scoped_query!(pg, Hit, self.page_sql(true), &self.term, self.grants)
                            .bind(limit)
                            .bind(offset)
                            .fetch_all(&mut *tx)
                            .await;
                    match result {
                        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("57014") => {
                            tx.rollback().await?
                        }
                        Err(error) => return Err(error),
                        Ok(rows) => {
                            tx.commit().await?;
                            return Ok(rows);
                        }
                    }
                }
                scoped_query!(pg, Hit, self.page_sql(false), &self.term, self.grants)
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(pool)
                    .await
            }
        }
    }
}

#[derive(sqlx::FromRow)]
struct Hit {
    id: i64,
    date: NaiveDateTime,
    text: Option<String>,
    sender_name: Option<String>,
    sender_account_id: Option<i32>,
    is_deleted: i32,
    topic_title: Option<String>,
    via: i32,
    chat_id: i64,
    chat_ref: String,
    title: Option<String>,
    first_name: Option<String>,
    last_name: Option<String>,
    username: Option<String>,
    kind: String,
    is_forum: i32,
    account_deleted_at: Option<NaiveDateTime>,
    removed: bool,
    chat_account_id: i32,
}

impl Hit {
    fn avatar_key(&self) -> Key {
        (self.kind == "private", self.chat_id, self.chat_account_id)
    }

    fn json(self, avatars: &HashSet<Key>) -> Value {
        let avatar_url =
            (!self.removed && !self.chat_ref.is_empty() && avatars.contains(&self.avatar_key()))
                .then(|| format!("/media/avatar/{}", self.chat_ref));
        json!({
            "id": self.id, "date": date(self.date), "text": self.text, "sender_name": self.sender_name,
            "sender_account_id": self.sender_account_id, "is_deleted": self.is_deleted != 0,
            "topic_title": self.topic_title, "matched_in": if self.via == 0 { "message" } else { "transcript" },
            "chat": {
                "ref": self.chat_ref, "title": self.title, "first_name": self.first_name,
                "last_name": self.last_name, "username": self.username, "type": self.kind,
                "is_forum": self.is_forum != 0, "account_deleted_at": self.account_deleted_at.map(date),
                "avatar_url": avatar_url,
                // #996: the archived account the chat belongs to, as /api/chats
                // sends it, so the page can badge hits from several accounts.
                // 9.15.1 sends none (telegram_archive/web/main.py:2542-2557).
                "account_id": self.chat_account_id
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ta_scope::ChatScope;

    #[test]
    fn postgres_walk_and_materialized_queries_keep_separate_indexed_sides() {
        let scope = ChatScope::from_columns([], None, Some(r#"["fixture-ref"]"#), false);
        let mut query = Search {
            pg: true,
            grants: Grants::from(&scope),
            term: "fixture-word".into(),
            transcripts: true,
            history: true,
        };
        for walk in [true, false] {
            let sql = query.page_sql(walk);
            assert_eq!(sql.contains("hits AS MATERIALIZED"), !walk);
            assert_eq!(
                sql.matches("LIMIT ($5 + $6)").count(),
                if walk { 2 } else { 0 }
            );
            assert_eq!(sql.matches(PG_TSQUERY_FROM_SEARCH).count(), 2);
            assert_eq!(sql.matches(FOLD).count(), 2);
            assert!(!sql.contains("fixture-"));
            assert!(!sql.contains("rowid"));
        }
        query.transcripts = false;
        let sql = query.page_sql(true);
        assert!(!sql.contains("media_transcripts"));
        assert!(!sql.contains("voice_hits"));
    }

    #[test]
    fn postgres_restricted_search_bounds_both_hit_sets_by_account() {
        for (accounts, predicate) in [
            ("[123456789]", "m.account_id=($3::bigint[])[1]"),
            ("[123456789,987654321]", "m.account_id=ANY($3::bigint[])"),
            ("[]", "m.account_id=ANY($3::bigint[])"),
        ] {
            let scope = ChatScope::from_columns([], Some(accounts), None, false);
            let query = Search {
                pg: true,
                grants: Grants::from(&scope),
                term: "hello".into(),
                transcripts: true,
                history: true,
            };
            for sql in [
                query.sides("LIMIT 10000"),
                query.page_sql(true),
                query.page_sql(false),
            ] {
                assert_eq!(
                    sql.matches(predicate).count(),
                    2,
                    "each hit set must constrain messages by account before its limit"
                );
                assert!(!sql.contains("123456789"));
            }
        }
    }

    // F026: run both PostgreSQL plans, not only their text.
    #[tokio::test]
    #[ignore = "requires a fresh disposable PostgreSQL archive"]
    async fn postgres_walk_and_materialized_plans_return_the_same_page() {
        let url = std::env::var("TA_VIEWER_SEARCH_TEST_POSTGRES").unwrap();
        let db = Database::connect(&url).await.unwrap();
        let Database::Postgres(pool) = &db else {
            panic!("TA_VIEWER_SEARCH_TEST_POSTGRES must name a PostgreSQL archive");
        };
        db.migrate().await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO chats (account_id,id,ref,type,title,first_name,last_synced_message_id,is_forum) VALUES
            (1,-5,'room','group','Room',NULL,0,0),
            (1,8,'one','private',NULL,'Test',0,0);
            INSERT INTO messages (account_id,chat_id,id,date,text,is_outgoing,is_pinned,is_deleted) VALUES
            (1,-5,1,'2026-01-01 10:00:00','lantern one',0,0,0),
            (1,-5,2,'2026-01-02 10:00:00','lantern two',0,0,0),
            (1,-5,3,'2026-01-03 10:00:00','lantern three',0,0,0),
            (1,8,1,'2026-01-01 11:00:00','lantern four',0,0,0),
            (1,8,2,'2026-01-02 11:00:00','both lantern',0,0,0),
            (1,8,3,'2026-01-03 11:00:00',NULL,0,0,0),
            (1,8,4,'2026-01-04 11:00:00','unrelated',0,0,0);
            INSERT INTO media(account_id,id,message_id,chat_id,downloaded) VALUES
            (1,'both',2,8,1),(1,'voice',3,8,1);
            INSERT INTO media_transcripts(account_id,media_id,text,status,requested_at,created_at) VALUES
            (1,'both','lantern spoken','done',now(),now()),
            (1,'voice','lantern voice','done',now(),now());",
        )
        .execute(pool)
        .await
        .unwrap();
        let everything = ChatScope::from_columns([], None, None, false);
        let room = ChatScope::from_columns([], None, Some(r#"["room"]"#), false);
        let one = ChatScope::from_columns([], Some("[1]"), None, false);
        let several = ChatScope::from_columns([], Some("[1,2]"), None, false);
        let restricted = ChatScope::from_columns([], Some("[1]"), Some(r#"["room"]"#), false);
        let denied = ChatScope::from_columns([], Some("[]"), None, false);
        let other = ChatScope::from_columns([], Some("[2]"), None, false);
        for (scope, total) in [
            (&everything, 6),
            (&room, 3),
            (&one, 6),
            (&several, 6),
            (&restricted, 3),
            (&denied, 0),
            (&other, 0),
        ] {
            let query = Search {
                pg: true,
                term: "lantern".into(),
                grants: Grants::from(scope),
                transcripts: true,
                history: true,
            };
            assert_eq!(query.count(&db).await.unwrap(), total);
            let mut keys = Vec::new();
            for offset in [0, 4] {
                let page = Page { limit: 4, offset };
                let walk = query.rows(&db, &page, true).await.unwrap();
                let set = query.rows(&db, &page, false).await.unwrap();
                let key = |rows: &[Hit]| {
                    rows.iter()
                        .map(|h| (h.chat_id, h.id, h.via))
                        .collect::<Vec<_>>()
                };
                assert_eq!(key(&walk), key(&set), "offset {offset}");
                keys.extend(key(&set).into_iter().take(4));
            }
            assert_eq!(keys.len(), total as usize);
            if total == 6 {
                // Body and transcript both match: one row, labelled "message".
                assert_eq!(keys.iter().filter(|k| (k.0, k.1) == (8, 2)).count(), 1);
                assert!(keys.contains(&(8, 2, 0)));
                assert!(keys.contains(&(8, 3, 1)));
            } else {
                assert!(keys.iter().all(|k| k.0 == -5));
            }
        }
    }
}
