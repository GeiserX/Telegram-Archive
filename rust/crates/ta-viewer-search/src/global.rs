use super::{
    Error, Page, Params, Reply,
    avatars::{Avatars, Key},
    date,
    sql::{CHAT, Chats, FOLD, Grants, ORDER, SENDER, access, scoped_query},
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
            let transcripts = transcripts && !user.no_download;
            let chats = Chats::granted(&db, &user.scope, q, transcripts).await?;
            let query = Search {
                pg,
                term,
                grants: Grants::from(&user.scope),
                chats,
                transcripts,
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
    // Only a start for the PostgreSQL planner. `grants` alone decides access.
    chats: Option<Chats>,
    transcripts: bool,
    history: bool,
}

impl Search {
    // The two indexes produce independent key sets. An edit may have moved
    // the transcribed attachment into media_versions. `next` is the first
    // parameter after the caller's own, for the keys of the granted chats.
    fn sides(&self, tail: &str, next: usize) -> String {
        let words = match self.chats {
            Some(_) => "$1::text::tsquery",
            None => PG_TSQUERY_FROM_SEARCH,
        };
        let predicate = if self.pg {
            format!("m.text_search @@ {words}")
        } else {
            "m.rowid IN (SELECT rowid FROM messages_fts WHERE messages_fts MATCH $1)".into()
        };
        // A grant on chats alone lets PostgreSQL read every text hit before
        // joining the allowed chats. Give both hit sets the account key too.
        // Equality on one account also propagates through the owner joins.
        // A grant on chat refs gives the chats' own keys, which say more. On
        // the transcript side they go to the owner: on `messages` a list of
        // chats counts twice, and PostgreSQL then looks each message up by
        // its id in every chat.
        let keys = |table| match (&self.chats, self.pg, self.grants.accounts.as_deref()) {
            (Some(chats), ..) => chats.predicate(table, next),
            (None, true, Some([_])) => "m.account_id=($3::bigint[])[1] AND ".into(),
            (None, true, Some(_)) => "m.account_id=ANY($3::bigint[]) AND ".into(),
            _ => String::new(),
        };
        let (body, voice) = (keys("m"), keys("o"));
        // The transcripts of a few chats are read whole and sorted. Newest
        // first, PostgreSQL would walk every message of a large chat when the
        // word is common in the archive but not in this chat's voice notes.
        let voice_tail = if self.chats.is_some() && tail.starts_with("ORDER") {
            ""
        } else {
            tail
        };
        let mut sql = format!(
            "{}, body_hits AS (
            SELECT m.account_id, m.chat_id, m.id, m.date, 0 AS via
            FROM messages m {CHAT} WHERE {body}{predicate} AND {FOLD} {tail}
        )",
            access(self.pg)
        );
        if self.transcripts {
            let predicate = if self.pg {
                format!("t.text_search @@ {words}")
            } else {
                "t.id IN (SELECT rowid FROM media_transcripts_fts WHERE media_transcripts_fts MATCH $1)".into()
            };
            let owners = "(
                    SELECT account_id, id AS media_id, chat_id, message_id FROM media
                    UNION ALL
                    SELECT account_id, media_id, chat_id, message_id FROM media_versions
                ) o";
            let own = "o.account_id=t.account_id AND o.media_id=t.media_id";
            let message = "m.account_id=o.account_id AND m.chat_id=o.chat_id AND m.id=o.message_id";
            let spoken = format!("media_transcripts t JOIN {owners} ON {own}");
            // Of a few chats, find the transcripts first, then look up only
            // their messages. Each OFFSET 0 keeps PostgreSQL to that order:
            // otherwise it can read every message of a chat, or of the archive.
            let (found, rest) = if let Some(chats) = &self.chats {
                // For a common word PostgreSQL would unpack every transcript of all chats.
                let hits = if chats.by_media {
                    format!(
                        "{owners} CROSS JOIN LATERAL (SELECT 1 FROM media_transcripts t
                        WHERE {own} AND {predicate} OFFSET 0) t WHERE {voice}TRUE"
                    )
                } else {
                    format!("{spoken} WHERE {voice}{predicate}")
                };
                (
                    format!(
                        "(SELECT o.* FROM {hits} OFFSET 0) o
                        CROSS JOIN LATERAL (
                            SELECT account_id, chat_id, id, date FROM messages m
                            WHERE {message} OFFSET 0
                        ) m"
                    ),
                    String::new(),
                )
            } else {
                (
                    format!("{spoken}\n                JOIN messages m ON {message}"),
                    format!("{voice}{predicate} AND "),
                )
            };
            sql.push_str(&format!(
                ", voice_hits AS (
                SELECT DISTINCT m.account_id, m.chat_id, m.id, m.date, 1 AS via
                FROM {found}
                {CHAT} WHERE {rest}{FOLD} {voice_tail}
            )"
            ));
        }
        sql
    }

    // Parallel workers share their hash tables in /dev/shm: a few searches of a
    // large chat at once could fill a container's 64 MB of it. JIT takes longer
    // than the search itself. A login with a few chats searches without both.
    async fn begin(&self, pool: &sqlx::PgPool) -> sqlx::Result<sqlx::PgTransaction<'static>> {
        let mut tx = pool.begin().await?;
        if self.chats.is_some() {
            sqlx::raw_sql("SET LOCAL max_parallel_workers_per_gather=0; SET LOCAL jit=off")
                .execute(&mut *tx)
                .await?;
        }
        Ok(tx)
    }

    // The search as $1: finished for a few chats, otherwise as typed.
    fn words(&self) -> &str {
        self.chats.as_ref().map_or(&self.term, |chats| &chats.query)
    }

    fn count_sql(&self) -> String {
        let sides = self.sides(&format!("LIMIT {CAP}"), 5);
        // Once the text alone reaches the cap, PostgreSQL never starts the
        // transcript side.
        let union = match (self.transcripts, self.pg) {
            (true, true) => {
                format!(
                    "UNION SELECT account_id, chat_id, id FROM voice_hits
                     WHERE (SELECT COUNT(*) FROM body_hits) < {CAP}"
                )
            }
            (true, false) => "UNION SELECT account_id, chat_id, id FROM voice_hits".into(),
            (false, _) => String::new(),
        };
        format!(
            "{sides} SELECT COUNT(*) FROM (
            SELECT account_id, chat_id, id FROM body_hits {union} LIMIT {CAP}
        ) counted"
        )
    }

    async fn count(&self, db: &Database) -> sqlx::Result<i64> {
        let sql = self.count_sql();
        let (count,) = match db {
            Database::Sqlite(pool) => {
                scoped_query!(sqlite, (i64,), sql, &self.term, self.grants)
                    .fetch_one(pool)
                    .await?
            }
            Database::Postgres(pool) => {
                let mut query = scoped_query!(pg, (i64,), sql, self.words(), self.grants);
                if let Some(chats) = &self.chats {
                    query = query.bind(&chats.accounts).bind(&chats.ids);
                }
                let mut tx = self.begin(pool).await?;
                let count = query.fetch_one(&mut *tx).await?;
                tx.commit().await?;
                count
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
        let sides = self.sides(&tail, 7);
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
                let query = |walk| {
                    let query =
                        scoped_query!(pg, Hit, self.page_sql(walk), self.words(), self.grants)
                            .bind(limit)
                            .bind(offset);
                    match &self.chats {
                        Some(chats) => query.bind(&chats.accounts).bind(&chats.ids),
                        None => query,
                    }
                };
                let mut tx = self.begin(pool).await?;
                if dense {
                    sqlx::query("SET LOCAL statement_timeout = 2000")
                        .execute(&mut *tx)
                        .await?;
                    match query(true).fetch_all(&mut *tx).await {
                        Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("57014") => {
                            tx.rollback().await?;
                            tx = self.begin(pool).await?;
                        }
                        Err(error) => return Err(error),
                        Ok(rows) => {
                            tx.commit().await?;
                            return Ok(rows);
                        }
                    }
                }
                let rows = query(false).fetch_all(&mut *tx).await?;
                tx.commit().await?;
                Ok(rows)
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
    use crate::sql::{FEW, FEW_HITS, FEW_MEDIA};
    use ta_scope::ChatScope;

    #[test]
    fn postgres_walk_and_materialized_queries_keep_separate_indexed_sides() {
        let scope = ChatScope::from_columns([], None, Some(r#"["fixture-ref"]"#), false);
        let mut query = Search {
            pg: true,
            grants: Grants::from(&scope),
            term: "fixture-word".into(),
            chats: None,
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
                chats: None,
                transcripts: true,
                history: true,
            };
            for sql in [
                query.sides("LIMIT 10000", 5),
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

    #[test]
    fn postgres_chat_grants_bound_both_hit_sets_by_the_chats() {
        for (accounts, ids, account, chat, by_media) in [
            (
                vec![1],
                vec![-123_456_789],
                "m.account_id=($P::bigint[])[1]",
                "m.chat_id=($Q::bigint[])[1]",
                true,
            ),
            (
                vec![1, 2],
                vec![-123_456_789],
                "m.account_id=ANY($P::bigint[])",
                "m.chat_id=($Q::bigint[])[1]",
                false,
            ),
            (
                vec![],
                vec![],
                "m.account_id=ANY($P::bigint[])",
                "m.chat_id=ANY($Q::bigint[])",
                true,
            ),
        ] {
            let scope = ChatScope::from_columns([], Some("[1]"), Some(r#"["fixture"]"#), false);
            let query = Search {
                pg: true,
                grants: Grants::from(&scope),
                term: "hello".into(),
                chats: Some(Chats {
                    accounts,
                    ids,
                    query: "'hello':*".into(),
                    by_media,
                }),
                transcripts: true,
                history: true,
            };
            for (sql, [p, q]) in [
                (query.sides("LIMIT 10000", 5), ["$5", "$6"]),
                (query.page_sql(true), ["$7", "$8"]),
                (query.page_sql(false), ["$7", "$8"]),
            ] {
                let keys = format!("{account} AND {chat} AND ")
                    .replace("$P", p)
                    .replace("$Q", q);
                // `messages` for the text, the owner of the media for a transcript.
                assert_eq!(sql.matches(&keys).count(), 1, "{keys} {sql}");
                let owner = keys.replace("m.", "o.");
                assert_eq!(sql.matches(&owner).count(), 1, "{owner} {sql}");
                // PostgreSQL gets the finished query, so it knows how common
                // the words are before it picks where to start.
                assert_eq!(sql.matches("text_search @@ $1::text::tsquery").count(), 2);
                assert!(!sql.contains("to_tsquery"));
                // The transcripts are found before their messages are read.
                // With few media, each is looked up from its file.
                let steps = if by_media { 3 } else { 2 };
                assert_eq!(sql.matches("OFFSET 0").count(), steps);
                // Only the text side walks from the newest message.
                assert!(sql.matches("LIMIT ($5 + $6)").count() <= 1);
                // The access rule stays, with every grant.
                assert!(sql.matches(CHAT).count() >= 2);
                for grant in ["$2 IS NULL", "$3 IS NULL", "$4 IS NULL"] {
                    assert!(sql.contains(grant));
                }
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
                chats: None,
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
        chat_grants_keep_every_answer(&url, &db, pool).await;
    }

    // Starting from the granted chats must not change a hit, a total or the
    // order, for any kind of login. A share token carries the same scope.
    async fn chat_grants_keep_every_answer(url: &str, db: &Database, pool: &sqlx::PgPool) {
        sqlx::raw_sql(
            "INSERT INTO accounts(id) VALUES (2) ON CONFLICT DO NOTHING;
            INSERT INTO chats (account_id,id,ref,type,title,last_synced_message_id,is_forum) VALUES
            (2,-5,'room2','group','Room',0,0),
            (2,8,'one2','private','Other',0,0),
            (1,-6,'only1','channel','First',0,0),
            (2,-7,'only2','channel','Second',0,0),
            (2,-9,'forum2','supergroup','Topics',0,1),
            (1,-10,'busy','channel','Busy',0,0),
            (1,-11,'quiet','channel','Quiet',0,0),
            (1,-12,'voices','group','Voices',0,0);
            INSERT INTO forum_topics (account_id,chat_id,id,title) VALUES (2,-9,3,'Topic');
            INSERT INTO messages (account_id,chat_id,id,date,text,reply_to_top_id,is_outgoing,is_pinned,is_deleted)
            SELECT c.account_id,c.id,100+n,timestamp '2026-02-01'+(n%7)*interval '1 day',
                   'lantern '||n,CASE WHEN c.is_forum=1 AND n%2=0 THEN 3 END,0,0,n%2
            FROM chats c CROSS JOIN generate_series(1,9) n WHERE c.ref NOT IN ('busy','voices');
            INSERT INTO messages (account_id,chat_id,id,date,text,is_outgoing,is_pinned,is_deleted)
            SELECT 1,-10,n,timestamp '2025-01-01'+n*interval '1 minute','lantern busy w'||n%200,0,0,0
            FROM generate_series(1,30000) n;
            INSERT INTO messages (account_id,chat_id,id,date,is_outgoing,is_pinned,is_deleted)
            SELECT 1,-12,n,timestamp '2025-01-01'+n*interval '1 hour',0,0,n%5/4 FROM generate_series(1,3000) n;
            INSERT INTO media(account_id,id,message_id,chat_id,downloaded)
            SELECT account_id,'v'||chat_id||'_'||id,id,chat_id,1 FROM messages WHERE id%3=0 AND (id>100 OR chat_id IN (-10,-12));
            -- A second voice file of one message, and a file without a transcript.
            INSERT INTO media(account_id,id,message_id,chat_id,downloaded)
            SELECT account_id,k||chat_id,CASE k WHEN 'v' THEN 105 ELSE 107 END,chat_id,1
            FROM messages CROSS JOIN (VALUES ('v'),('none')) kinds(k) WHERE id=105 AND chat_id<>-10 AND chat_id<>-12;
            INSERT INTO media_versions(account_id,chat_id,message_id,media_id,downloaded,date,captured_at)
            SELECT account_id,chat_id,id,'old'||chat_id||'_'||id,1,now(),now() FROM messages WHERE id=104;
            INSERT INTO media_transcripts(account_id,media_id,text,status,requested_at,created_at)
            SELECT account_id,id,'lantern voice','done',now(),now() FROM media WHERE id LIKE 'v%'
            UNION ALL SELECT account_id,media_id,'lantern before','done',now(),now() FROM media_versions;
            ANALYZE;",
        )
        .execute(pool)
        .await
        .unwrap();
        let rows: Vec<(i32, i64, i64, NaiveDateTime, String, String)> = sqlx::query_as(
            "SELECT m.account_id,m.chat_id,m.id,m.date,c.ref,c.type FROM messages m
             JOIN chats c ON c.account_id=m.account_id AND c.id=m.chat_id
             WHERE m.text LIKE '%lantern%' OR EXISTS (SELECT 1 FROM media_transcripts t JOIN (
                 SELECT account_id,id AS media_id,chat_id,message_id FROM media UNION ALL
                 SELECT account_id,media_id,chat_id,message_id FROM media_versions
             ) o USING (account_id,media_id)
             WHERE t.text LIKE '%lantern%' AND o.account_id=m.account_id
               AND o.chat_id=m.chat_id AND o.message_id=m.id)
             ORDER BY m.date DESC,m.account_id DESC,m.chat_id DESC,m.id DESC",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        let refs = |refs| ChatScope::from_columns([], None, Some(refs), false);
        // Longer than a short list, so it keeps the plan of an unlimited login.
        let many: Vec<_> = (0..FEW)
            .map(|n| format!("gone{n}"))
            .chain(["quiet", "room2", "voices"].map(String::from))
            .collect();
        let many = json!(many).to_string();
        for (name, scope) in [
            ("main login", ChatScope::from_columns([], None, None, false)),
            (
                "account",
                ChatScope::from_columns([], Some("[2]"), None, false),
            ),
            ("one chat", refs(r#"["quiet"]"#)),
            ("busy chat", refs(r#"["busy"]"#)),
            ("voice chat", refs(r#"["voices"]"#)),
            ("private chat", refs(r#"["one2"]"#)),
            ("topics", refs(r#"["forum2"]"#)),
            // The upper copy shows when the lower one is not granted.
            ("upper copy", refs(r#"["room2"]"#)),
            ("both copies", refs(r#"["room","room2","one","one2"]"#)),
            // The two key lists also name copies that the refs do not.
            ("crossed", refs(r#"["one","room2"]"#)),
            ("several", refs(r#"["one","only2","quiet","forum2"]"#)),
            ("revoked", refs(r#"["gone"]"#)),
            ("one revoked", refs(r#"["gone","quiet"]"#)),
            ("many", refs(&many)),
            ("empty", refs("[]")),
            ("unreadable", refs("not json")),
            (
                "migration open",
                ChatScope::from_columns([], None, None, true),
            ),
            (
                "other account",
                ChatScope::from_columns([], Some("[2]"), Some(r#"["room","one2"]"#), false),
            ),
            (
                "no account",
                ChatScope::from_columns([], Some("[]"), Some(r#"["room"]"#), false),
            ),
            (
                "display filter",
                ChatScope::from_columns([8], None, Some(r#"["room","one2"]"#), false),
            ),
        ] {
            // The rule of ta-scope over every archived row, without this SQL.
            let all: Vec<_> = rows
                .iter()
                .map(|r| ta_scope::Chat {
                    account_id: r.0.into(),
                    chat_id: r.1,
                    chat_ref: &r.4,
                    kind: &r.5,
                })
                .collect();
            let shown: HashSet<_> = scope
                .displayed(&all)
                .iter()
                .map(|c| (c.account_id, c.chat_id))
                .collect();
            let expected: Vec<_> = rows
                .iter()
                .filter(|r| shown.contains(&(r.0.into(), r.1)))
                .map(|r| (r.0, r.1, r.2))
                .collect();
            let chats = Chats::granted(db, &scope, "lantern", true).await.unwrap();
            let refs = scope.allowed_chat_refs();
            assert_eq!(chats.is_some(), refs.is_some_and(|r| r.len() <= FEW));
            // Both ways to the transcripts, whichever the login would take.
            let mut turned = Chats::granted(db, &scope, "lantern", true).await.unwrap();
            if let Some(chats) = &mut turned {
                chats.by_media = !chats.by_media;
            }
            let mut answers = Vec::new();
            for chats in [chats, turned, None] {
                let query = Search {
                    pg: true,
                    term: "lantern".into(),
                    grants: Grants::from(&scope),
                    chats,
                    transcripts: true,
                    history: true,
                };
                let total = query.count(db).await.unwrap();
                assert_eq!(total, (expected.len() as i64).min(CAP), "{name}");
                for (dense, offset) in [(true, 0), (false, 0), (true, 13), (false, 13)] {
                    let page = Page { limit: 20, offset };
                    let hits = query.rows(db, &page, dense).await.unwrap();
                    let keys: Vec<_> = hits
                        .iter()
                        .map(|h| (h.chat_account_id, h.chat_id, h.id))
                        .collect();
                    let want: Vec<_> = expected.iter().skip(offset).take(21).copied().collect();
                    assert_eq!(keys, want, "{name} offset {offset} dense {dense}");
                    answers.push(
                        hits.into_iter()
                            .map(|h| h.json(&HashSet::new()))
                            .collect::<Vec<_>>(),
                    );
                }
            }
            for other in answers.chunks(4) {
                assert_eq!(other, &answers[..4], "{name}");
            }
        }
        // A chat is read from the chat, not from every hit of a common word:
        // its messages for the text, its media for the transcripts.
        let side = async |chat, word, hits| {
            let refs = json!([chat]).to_string();
            plan(db, pool, &refs, word, |query| {
                format!("EXPLAIN {} SELECT * FROM {hits}", query.sides("", 5))
            })
            .await
        };
        let text = side("quiet", "lantern", "body_hits").await;
        assert!(text.contains("chat_id = '-11'"), "{text}");
        assert!(!text.contains("idx_messages_text_search"), "{text}");
        // The chat has five transcripts, the archive eleven thousand hits, and
        // the busy chat ten thousand of them. Neither reads all transcripts,
        // from the table or through the text index.
        for (chat, id) in [("quiet", -11), ("busy", -10)] {
            let voice = side(chat, "lantern", "voice_hits").await;
            assert!(voice.contains(&format!("chat_id = '{id}'")), "{voice}");
            for whole in [
                "Seq Scan on media_transcripts",
                "idx_media_transcripts_text_search",
            ] {
                assert!(!voice.contains(whole), "{chat} {whole} {voice}");
            }
        }
        // Only the found transcripts look up their message.
        let common = side("voices", "lantern", "voice_hits").await;
        assert!(!common.contains("Seq Scan on messages"), "{common}");
        // PostgreSQL can only choose well when it knows that one word is
        // common and another one rare. It needs a hundred words for that.
        let common = side("busy", "lantern", "body_hits").await;
        let rare = side("busy", "before", "body_hits").await;
        let expected = |plan: &str| -> u64 {
            let (_, rows) = plan.split_once("rows=").unwrap();
            rows.split_once(' ').unwrap().0.parse().unwrap()
        };
        assert!(expected(&common) > 10 * expected(&rare), "{common}\n{rare}");
        // For a common word several chats are read from their media up to the
        // limit, one chat always. Media of other chats do not count, and no hit changes.
        let two = refs(r#"["quiet","only1"]"#);
        let page = Page {
            limit: 100,
            offset: 0,
        };
        let mut before = None;
        for (files, few) in [
            (FEW_MEDIA - 1, true),
            (FEW_MEDIA, true),
            (FEW_MEDIA + 1, false),
        ] {
            sqlx::query(
                "INSERT INTO media(account_id,id,message_id,chat_id,downloaded)
                 SELECT 1,'file'||n,101,-6,1 FROM generate_series(1+(
                     SELECT COUNT(*) FROM media WHERE account_id=1 AND chat_id IN (-11,-6)
                 ),$1) n",
            )
            .bind(files as i64)
            .execute(pool)
            .await
            .unwrap();
            let chats = Chats::granted(db, &two, "lantern", true).await.unwrap();
            assert_eq!(chats.as_ref().unwrap().by_media, few, "{files}");
            let query = Search {
                pg: true,
                term: "lantern".into(),
                grants: Grants::from(&two),
                chats,
                transcripts: true,
                history: true,
            };
            let hits = query.rows(db, &page, false).await.unwrap();
            let hits: Vec<_> = hits.into_iter().map(|h| h.json(&HashSet::new())).collect();
            let answer = (query.count(db).await.unwrap(), hits);
            assert_eq!(answer.0, answer.1.len() as i64);
            assert_eq!(before.get_or_insert_with(|| answer.clone()), &answer);
        }
        // This chat alone is now over the limit too.
        sqlx::query(
            "INSERT INTO media(account_id,id,message_id,chat_id,downloaded)
             SELECT 1,'more'||n,101,-6,1 FROM generate_series(1,$1) n",
        )
        .bind(FEW_MEDIA as i64)
        .execute(pool)
        .await
        .unwrap();
        let one = Chats::granted(db, &refs(r#"["only1"]"#), "lantern", true).await;
        assert!(one.unwrap().unwrap().by_media);
        rare_words_start_from_the_text_index(db, pool).await;
        // When the text alone reaches the cap, no transcript is read, for a
        // short list of chats and for a long one.
        let long: Vec<_> = (0..FEW)
            .map(|n| format!("gone{n}"))
            .chain(["busy".into()])
            .collect();
        for refs in [json!(["busy"]), json!(long)] {
            let count = plan(db, pool, &refs.to_string(), "lantern", |query| {
                format!("EXPLAIN ANALYZE {}", query.count_sql())
            })
            .await;
            let mut transcripts = count.lines().filter(|l| l.contains("on media_transcripts"));
            let first = transcripts.next().unwrap();
            assert!(first.contains("never executed"), "{count}");
            assert!(transcripts.all(|l| l.contains("never executed")), "{count}");
        }

        // These searches use no parallel workers and no JIT, and the pooled
        // connections keep their own settings.
        sqlx::raw_sql("DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET jit=on', current_database()); END $$")
            .execute(pool)
            .await
            .unwrap();
        let db = &Database::connect(url).await.unwrap();
        let Database::Postgres(pool) = db else {
            unreachable!()
        };
        sqlx::raw_sql(
            "CREATE FUNCTION settings_hold() RETURNS boolean LANGUAGE plpgsql VOLATILE AS $$ BEGIN
                IF current_setting('max_parallel_workers_per_gather')<>'0' THEN
                    RAISE 'parallel workers are allowed';
                END IF;
                IF current_setting('jit')<>'off' THEN
                    RAISE 'JIT is allowed';
                END IF;
                RETURN true;
            END $$;
            ALTER TABLE media_versions RENAME TO media_versions_kept;
            CREATE VIEW media_versions AS SELECT * FROM media_versions_kept WHERE settings_hold();",
        )
        .execute(pool)
        .await
        .unwrap();
        let scope = refs(r#"["forum2"]"#);
        let query = Search {
            pg: true,
            term: "lantern".into(),
            grants: Grants::from(&scope),
            chats: Chats::granted(db, &scope, "lantern", true).await.unwrap(),
            transcripts: true,
            history: true,
        };
        assert_eq!(query.count(db).await.unwrap(), 9);
        let page = Page {
            limit: 4,
            offset: 0,
        };
        for dense in [true, false] {
            assert_eq!(query.rows(db, &page, dense).await.unwrap().len(), 5);
        }
        let (workers, jit): (String, String) = sqlx::query_as(
            "SELECT current_setting('max_parallel_workers_per_gather'), current_setting('jit')",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        assert_ne!(workers, "0");
        assert_eq!(jit, "on");
        sqlx::raw_sql(
            "DROP VIEW media_versions;
            ALTER TABLE media_versions_kept RENAME TO media_versions;
            DROP FUNCTION settings_hold();",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    // A rare word is found through the text index, whatever the chats hold. A
    // common one is found through their media, also when the first transcripts
    // hold none of it.
    async fn rare_words_start_from_the_text_index(db: &Database, pool: &sqlx::PgPool) {
        // Chat "big" has more media than a login may have to skip the choice.
        sqlx::query(
            "INSERT INTO chats(account_id,id,ref,type,last_synced_message_id,is_forum)
             SELECT 1,-20-n,(ARRAY['big','small'])[n],'channel',0,0 FROM generate_series(1,2) n",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO messages(account_id,chat_id,id,date,is_outgoing,is_pinned,is_deleted)
             SELECT 1,-20-c,n,timestamp '2025-01-01'+n*interval '1 hour',0,0,0
             FROM generate_series(1,2) c, generate_series(1,20) n",
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO media(account_id,id,message_id,chat_id,downloaded)
             SELECT 1,'big'||n,1+n%20,-21,1 FROM generate_series(1,$1) n
             UNION ALL SELECT 1,'small'||n,1+n%20,-22,1 FROM generate_series(1,20) n",
        )
        .bind(FEW_MEDIA as i64 / 10 + 1)
        .execute(pool)
        .await
        .unwrap();
        let mut hits = 0;
        let mut before = None;
        for (total, rare) in [(20, true), (FEW_HITS, true), (FEW_HITS + 1, false)] {
            sqlx::query(
                "INSERT INTO media_transcripts(account_id,media_id,text,status,requested_at,created_at)
                 SELECT 1,'big'||1+n%20,'heron','done',now(),now() FROM generate_series($1,$2) n",
            )
            .bind(hits + 1)
            .bind(total as i64)
            .execute(pool)
            .await
            .unwrap();
            hits = total as i64;
            // One chat and several; a login with few media never chooses.
            for (refs, by_media) in [
                (r#"["big"]"#, !rare),
                (r#"["big","small"]"#, !rare),
                (r#"["small","quiet"]"#, true),
            ] {
                let scope = ChatScope::from_columns([], None, Some(refs), false);
                let chats = Chats::granted(db, &scope, "heron", true).await.unwrap();
                let chose = chats.as_ref().unwrap().by_media;
                assert_eq!(chose, by_media, "{refs} with {total} hits");
                if !refs.contains("big") {
                    continue;
                }
                let query = Search {
                    pg: true,
                    term: "heron".into(),
                    grants: Grants::from(&scope),
                    chats,
                    transcripts: true,
                    history: true,
                };
                let page = Page {
                    limit: 50,
                    offset: 0,
                };
                let rows = query.rows(db, &page, false).await.unwrap();
                let ids: Vec<_> = rows.iter().map(|h| (h.chat_id, h.id)).collect();
                let answer = (query.count(db).await.unwrap(), ids);
                assert_eq!(answer.0, 20);
                assert_eq!(before.get_or_insert_with(|| answer.clone()), &answer);
            }
        }
        // Without a transcript search nothing reads the transcripts.
        let scope = ChatScope::from_columns([], None, Some(r#"["big"]"#), false);
        sqlx::raw_sql("ALTER TABLE media_transcripts RENAME TO media_transcripts_kept")
            .execute(pool)
            .await
            .unwrap();
        let chats = Chats::granted(db, &scope, "heron", false).await;
        sqlx::raw_sql("ALTER TABLE media_transcripts_kept RENAME TO media_transcripts")
            .execute(pool)
            .await
            .unwrap();
        assert!(!chats.unwrap().unwrap().by_media);
        // Five of the first 200 transcripts are enough, without the count, and
        // an archive with fewer transcripts than that works too.
        for (hits, by_media) in [(0, false), (4, false), (5, true)] {
            sqlx::raw_sql("DELETE FROM media_transcripts")
                .execute(pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO media_transcripts(account_id,media_id,text,status,requested_at,created_at)
                 SELECT 1,'big'||n,'heron','done',now(),now() FROM generate_series(1,$1) n",
            )
            .bind(hits)
            .execute(pool)
            .await
            .unwrap();
            let chats = Chats::granted(db, &scope, "heron", true).await.unwrap();
            assert_eq!(chats.unwrap().by_media, by_media, "{hits} of {hits}");
        }
    }

    // The plan of one statement of a search by a login with `refs`.
    async fn plan(
        db: &Database,
        pool: &sqlx::PgPool,
        refs: &str,
        word: &str,
        sql: impl Fn(&Search) -> String,
    ) -> String {
        let scope = ChatScope::from_columns([], None, Some(refs), false);
        let query = Search {
            pg: true,
            term: word.into(),
            grants: Grants::from(&scope),
            chats: Chats::granted(db, &scope, word, true).await.unwrap(),
            transcripts: true,
            history: true,
        };
        let mut plan = scoped_query!(pg, (String,), sql(&query), query.words(), query.grants);
        if let Some(chats) = &query.chats {
            plan = plan.bind(&chats.accounts).bind(&chats.ids);
        }
        let plan = plan.fetch_all(pool).await.unwrap();
        let lines: Vec<_> = plan.into_iter().map(|line| line.0).collect();
        lines.join("\n")
    }
}
