//! All dynamic fragments are static SQL. Values, including lists of grants, are bound.
use std::collections::{HashMap, HashSet};

use chrono::NaiveDateTime;
use serde_json::{Value, json};
use sqlx::{Encode, QueryBuilder, Type};
use ta_db::{Database, SenderSource};
use ta_scope::ChatScope;

use crate::{
    Error,
    filter::{Filter, pattern},
    rows::{Chat, PageRow, Topic, iso},
};

macro_rules! with_pool {
    ($db:expr, $pool:ident, $body:block) => {
        match $db {
            Database::Sqlite($pool) => $body,
            Database::Postgres($pool) => $body,
        }
    };
}

// One bind per set also handles very large grants. An empty array selects
// nothing, whereas an omitted grant adds no predicate.
fn membership<D: sqlx::Database>(q: &mut QueryBuilder<D>, column: &'static str, values: Value)
where
    String: Encode<'static, D> + Type<D>,
{
    q.push(" AND ").push(column);
    if D::NAME == "PostgreSQL" {
        let cast = if column == "c.ref" {
            "value"
        } else {
            "CAST(value AS BIGINT)"
        };
        q.push(" IN (SELECT ")
            .push(cast)
            .push(" FROM json_array_elements_text(CAST(")
            .push_bind(values.to_string())
            .push(" AS JSON)))");
    } else {
        q.push(" IN (SELECT value FROM json_each(")
            .push_bind(values.to_string())
            .push("))");
    }
}

fn restrict<D: sqlx::Database>(q: &mut QueryBuilder<D>, scope: &ChatScope)
where
    String: Encode<'static, D> + Type<D>,
{
    if let Some(ids) = scope.display_ids() {
        membership(q, "c.id", json!(ids));
    }
    if let Some(ids) = scope.allowed_accounts() {
        membership(q, "c.account_id", json!(ids));
    }
    if let Some(refs) = scope.allowed_chat_refs() {
        membership(q, "c.ref", json!(refs));
    }
}

pub(crate) async fn accounts(db: &Database, scope: &ChatScope) -> Result<Vec<Value>, Error> {
    // The operator's display filter does not constrain the account picker.
    let rows = with_pool!(db, pool, {
        let mut q = QueryBuilder::new("SELECT a.id, a.label FROM accounts a WHERE 1=1");
        if let Some(ids) = scope.allowed_accounts() {
            membership(&mut q, "a.id", json!(ids));
        }
        if let Some(refs) = scope.allowed_chat_refs() {
            q.push(" AND a.id IN (SELECT c.account_id FROM chats c WHERE 1=1");
            membership(&mut q, "c.ref", json!(refs));
            q.push(")");
        }
        q.push(" ORDER BY a.id")
            .build_query_as::<(i32, Option<String>)>()
            .fetch_all(pool)
            .await?
    });
    Ok(rows
        .into_iter()
        .map(|(id, label)| {
            let label = label
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("account {id}"));
            json!({"id":id,"label":label})
        })
        .collect())
}

pub(crate) async fn folders(db: &Database, scope: &ChatScope) -> Result<Vec<Value>, Error> {
    // The viewer is intentionally read-only and does not migrate a Python
    // archive. A 9.x schema has no folder ref, so there is no safe opaque
    // value to return until the backup process upgrades it.
    if !has_folder_ref(db).await? {
        return Ok(Vec::new());
    }
    let rows = with_pool!(db, pool, {
        let mut q = QueryBuilder::new(
            "SELECT f.ref,f.id,f.title,f.emoticon,f.sort_order,COUNT(*)
             FROM chat_folders f JOIN chat_folder_members fm
             ON fm.account_id=f.account_id AND fm.folder_id=f.id
             JOIN chats c ON c.account_id=fm.account_id AND c.id=fm.chat_id WHERE 1=1",
        );
        restrict(&mut q, scope);
        q.push(" GROUP BY f.account_id,f.id,f.ref,f.title,f.emoticon,f.sort_order ORDER BY f.sort_order,f.title")
            .build_query_as::<(Option<String>,i32,String,Option<String>,i32,i64)>().fetch_all(pool).await?
    });
    Ok(rows
        .into_iter()
        .filter_map(|(reference, id, title, emoticon, sort_order, count)| {
            reference.map(|reference| {
                json!({
                    "ref":reference,"id":id,"title":title,"emoticon":emoticon,
                    "sort_order":sort_order,"chat_count":count
                })
            })
        })
        .collect())
}

// Fold after entitlement, before any list filters. The private discriminator
// keeps one conversation per account even when its numeric id is shared.
fn matching<D: sqlx::Database>(scope: &ChatScope, filter: &Filter) -> QueryBuilder<D>
where
    String: Encode<'static, D> + Type<D>,
    i64: Encode<'static, D> + Type<D>,
    D::Arguments: Default,
{
    let mut q = QueryBuilder::new(
        "WITH displayed AS (
            SELECT c.id, MIN(c.account_id) AS account_id FROM chats c WHERE 1=1",
    );
    restrict(&mut q, scope);
    // A folder tab lists the folder's own copies. Its membership applies
    // before a shared chat's copy is chosen, so the list shows the chats the
    // folder's count names (`folders`), not another account's copy of them.
    if let Some(reference) = filter.folder.as_deref() {
        q.push(
            " AND EXISTS (SELECT 1 FROM chat_folder_members fm
                 JOIN chat_folders f ON f.account_id=fm.account_id AND f.id=fm.folder_id
                 WHERE fm.account_id=c.account_id AND fm.chat_id=c.id AND f.ref=",
        )
        .push_bind(reference.to_owned())
        .push(")");
    } else if let Some(folder) = filter.folder_id {
        q.push(
            " AND EXISTS (SELECT 1 FROM chat_folder_members fm
                 WHERE fm.account_id=c.account_id AND fm.chat_id=c.id AND fm.folder_id=",
        )
        .push_bind(folder);
        // Legacy clients can disambiguate with folder_account_id for one release.
        if let Some(account) = filter.folder_account_id {
            q.push(" AND fm.account_id=").push_bind(account);
        }
        q.push(")");
    }
    q.push(
        " GROUP BY c.id, CASE WHEN c.type='private' THEN c.account_id END
        ), matching AS (
            SELECT c.id,c.account_id,c.ref FROM chats c JOIN displayed d
            ON d.id=c.id AND d.account_id=c.account_id WHERE 1=1",
    );
    match filter.archived {
        Some(true) => {
            q.push(" AND c.is_archived=1");
        }
        Some(false) => {
            q.push(" AND COALESCE(c.is_archived,0)=0");
        }
        None => {}
    }
    if let Some(search) = &filter.search {
        let handle = search
            .strip_prefix('@')
            .filter(|s| !s.is_empty())
            .unwrap_or(search);
        q.push(" AND (LOWER(c.title) LIKE LOWER(").push_bind(pattern(search))
            .push(r") ESCAPE '\' OR LOWER(TRIM(COALESCE(c.first_name,'') || ' ' || COALESCE(c.last_name,''))) LIKE LOWER(")
            .push_bind(pattern(search)).push(r") ESCAPE '\' OR LOWER(c.username) LIKE LOWER(")
            .push_bind(pattern(handle)).push(r") ESCAPE '\')");
    }
    q.push(") ");
    q
}

pub(crate) async fn count(db: &Database, scope: &ChatScope, filter: &Filter) -> Result<i64, Error> {
    Ok(with_pool!(db, pool, {
        count_query(scope, filter)
            .build_query_scalar()
            .fetch_one(pool)
            .await?
    }))
}

/// The page and the total of one listing, read in one transaction so both
/// describe the same snapshot: a chat deleted between two separate reads
/// could otherwise end `has_more` while a chat is still unread. PostgreSQL
/// needs REPEATABLE READ for that; a SQLite read transaction already reads
/// one snapshot. The total stands even when the offset is past the end.
pub(crate) async fn page_and_total(
    db: &Database,
    scope: &ChatScope,
    filter: &Filter,
    source: SenderSource,
) -> Result<(Vec<PageRow>, i64), Error> {
    if filter.folder.is_some() && !has_folder_ref(db).await? {
        return Ok((Vec::new(), 0));
    }
    listing(db, scope, filter, source, async || {}).await
}

async fn has_folder_ref(db: &Database) -> Result<bool, Error> {
    Ok(match db {
        Database::Sqlite(pool) => {
            sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('chat_folders') WHERE name='ref')",
            )
            .fetch_one(pool)
            .await?
        }
        Database::Postgres(pool) => sqlx::query_scalar(PG_FOLDER_REF).fetch_one(pool).await?,
    })
}

// The `chat_folders` table the unqualified viewer queries read: the first one
// on the search path, as the other viewer probes resolve it. The current
// schema alone misses an archive behind an earlier schema without the table.
const PG_FOLDER_REF: &str = "SELECT EXISTS(SELECT 1 FROM pg_attribute
    WHERE attrelid=to_regclass('chat_folders') AND attname='ref' AND NOT attisdropped)";

// `between` runs between the two reads; tests use it to commit a change there.
async fn listing(
    db: &Database,
    scope: &ChatScope,
    filter: &Filter,
    source: SenderSource,
    between: impl AsyncFnOnce(),
) -> Result<(Vec<PageRow>, i64), Error> {
    Ok(match db {
        Database::Sqlite(pool) => {
            let mut tx = pool.begin().await?;
            let page = page_query(scope, filter, source)
                .build_query_as::<PageRow>()
                .fetch_all(&mut *tx)
                .await?;
            between().await;
            let total = count_query(scope, filter)
                .build_query_scalar()
                .fetch_one(&mut *tx)
                .await?;
            tx.commit().await?;
            (page, total)
        }
        Database::Postgres(pool) => {
            let mut tx = pool.begin().await?;
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
                .execute(&mut *tx)
                .await?;
            let page = page_query(scope, filter, source)
                .build_query_as::<PageRow>()
                .fetch_all(&mut *tx)
                .await?;
            between().await;
            let total = count_query(scope, filter)
                .build_query_scalar()
                .fetch_one(&mut *tx)
                .await?;
            tx.commit().await?;
            (page, total)
        }
    })
}

fn count_query<D: sqlx::Database>(scope: &ChatScope, filter: &Filter) -> QueryBuilder<D>
where
    String: Encode<'static, D> + Type<D>,
    i64: Encode<'static, D> + Type<D>,
    D::Arguments: Default,
{
    let mut q = matching(scope, filter);
    q.push("SELECT COUNT(*) FROM matching");
    q
}

/// How many of a chat's newest rows SQLite reads before it falls back to
/// the copy's own index entries for its newest date.
const RECENT: u32 = 64;

// A deleted message still orders its chat, but is never a preview.
// Only page rows need the preview, sender and media probes.
fn page_query<D: sqlx::Database>(
    scope: &ChatScope,
    filter: &Filter,
    source: SenderSource,
) -> QueryBuilder<D>
where
    String: Encode<'static, D> + Type<D>,
    i64: Encode<'static, D> + Type<D>,
    D::Arguments: Default,
{
    {
        // SQLite: each `+` is a no-op on the value that keeps a lookup off
        // an index (#881). MAX(m.date) on (chat_id, date DESC) read a table
        // row per step to check the account, through every newer row of
        // another account's copy of the chat. MAX(date) on the covering
        // idx_messages_topic reads the copy's own entries only, but all of
        // them, because reply_to_top_id comes before date. So SQLite first
        // reads the chat's newest RECENT rows on (chat_id, date DESC): if
        // this copy has one there, the newest of them is its MAX(date). A
        // single-account chat and a current copy of a shared chat stop
        // there. Only a stale or empty copy reads its own index entries.
        // The newest kept message on the primary key sorted the whole chat;
        // (chat_id, date DESC) stops at the first kept row.
        let (last, account) = if D::NAME == "PostgreSQL" {
            (
                "(SELECT MAX(m.date) FROM messages m
                WHERE m.account_id=k.account_id AND m.chat_id=k.id)"
                    .to_owned(),
                "latest.account_id",
            )
        } else {
            (
                format!(
                    "COALESCE((SELECT MAX(w.date) FROM (SELECT recent.date,recent.account_id
                    FROM messages recent WHERE recent.chat_id=k.id
                    ORDER BY recent.date DESC LIMIT {RECENT}) w WHERE w.account_id=k.account_id),
                (SELECT MAX(+m.date) FROM messages m
                    WHERE m.account_id=k.account_id AND m.chat_id=k.id))"
                ),
                "+latest.account_id",
            )
        };
        let sender = source.lookup();
        let mut q = matching(scope, filter);
        q.push(format!(
            ", page AS (
            SELECT k.*, {last} AS last_message_date
            FROM matching k ORDER BY last_message_date DESC NULLS LAST,k.id DESC,k.account_id DESC
            LIMIT "
        ))
        .push_bind(filter.limit)
        .push(" OFFSET ")
        .push_bind(filter.offset)
        .push(format!(
            ")
            SELECT c.*,p.last_message_date,m.id AS message_id,m.date AS message_date,
                SUBSTR(m.text,1,400) AS message_text,m.raw_data,m.is_outgoing,m.sender_name,
                (SELECT first_name FROM {sender}) AS sender_first,
                (SELECT last_name FROM {sender}) AS sender_last,
                (SELECT username FROM {sender}) AS sender_username,
                (SELECT media.type FROM media WHERE media.account_id=m.account_id
                    AND media.chat_id=m.chat_id AND media.message_id=m.id LIMIT 1) AS media_type
            FROM page p JOIN chats c ON c.account_id=p.account_id AND c.id=p.id AND c.ref=p.ref
            LEFT JOIN messages m ON m.account_id=p.account_id AND m.chat_id=p.id
                AND m.id=(SELECT latest.id FROM messages latest WHERE {account}=p.account_id
                    AND latest.chat_id=p.id AND COALESCE(latest.is_deleted,0)=0
                    ORDER BY latest.date DESC,latest.id DESC LIMIT 1)
            ORDER BY p.last_message_date DESC NULLS LAST,p.id DESC,p.account_id DESC"
        ));
        q
    }
}

pub(crate) async fn resolve(
    db: &Database,
    scope: &ChatScope,
    chat_ref: &str,
) -> Result<Chat, Error> {
    let row = with_pool!(db, pool, {
        sqlx::query_as::<_, Chat>("SELECT * FROM chats WHERE ref=$1")
            .bind(chat_ref)
            .fetch_optional(pool)
            .await?
    });
    row.filter(|c| scope.allows(i64::from(c.account_id), c.id, &c.chat_ref))
        .ok_or(Error::Missing)
}

pub(crate) async fn holders(
    db: &Database,
    scope: &ChatScope,
    ids: &[i64],
) -> Result<HashMap<i64, Vec<i32>>, Error> {
    let mut holders = HashMap::<i64, Vec<i32>>::new();
    if ids.is_empty() {
        return Ok(holders);
    }
    let rows = with_pool!(db, pool, {
        let mut q =
            QueryBuilder::new("SELECT c.id,c.account_id FROM chats c WHERE c.type<>'private'");
        membership(&mut q, "c.id", json!(ids));
        restrict(&mut q, scope);
        q.push(" ORDER BY c.account_id")
            .build_query_as::<(i64, i32)>()
            .fetch_all(pool)
            .await?
    });
    for (chat, account) in rows {
        holders.entry(chat).or_default().push(account);
    }
    Ok(holders)
}

pub(crate) async fn removals(
    db: &Database,
    pairs: &[(i32, i64)],
) -> Result<HashSet<(i32, i64)>, Error> {
    if pairs.is_empty() {
        return Ok(HashSet::new());
    }
    let rows = with_pool!(db, pool, {
        let mut q = QueryBuilder::new(
            "SELECT account_id,chat_id FROM (
                SELECT account_id,chat_id,photo_id,ROW_NUMBER() OVER
                    (PARTITION BY account_id,chat_id ORDER BY seen_at DESC,id DESC) AS seq
                FROM avatar_history WHERE (account_id,chat_id) IN (",
        );
        q.push_values(pairs, |mut row, &(account, id)| {
            row.push_bind(account).push_bind(id);
        });
        q.push(")) h WHERE seq=1 AND photo_id IS NULL")
            .build_query_as::<(i32, i64)>()
            .fetch_all(pool)
            .await?
    });
    Ok(rows.into_iter().collect())
}

pub(crate) async fn topics(db: &Database, c: &Chat) -> Result<Vec<Value>, Error> {
    const SQL:&str="WITH counts AS (
        SELECT reply_to_top_id, COUNT(*) AS n, MAX(date) AS latest FROM messages
        WHERE account_id=$1 AND chat_id=$2 GROUP BY reply_to_top_id
    ), totals AS (
        SELECT COALESCE(reply_to_top_id,1) AS topic_id, CAST(SUM(n) AS BIGINT) AS n, MAX(latest) AS latest
        FROM counts GROUP BY COALESCE(reply_to_top_id,1)
    )
    SELECT t.*,COALESCE(s.n,0) AS message_count,s.latest AS last_message_date
    FROM forum_topics t LEFT JOIN totals s ON s.topic_id=t.id
    WHERE t.account_id=$1 AND t.chat_id=$2
    ORDER BY t.is_pinned DESC,s.latest DESC NULLS LAST,t.id";
    let rows = with_pool!(db, pool, {
        sqlx::query_as::<_, Topic>(SQL)
            .bind(c.account_id)
            .bind(c.id)
            .fetch_all(pool)
            .await?
    });
    Ok(rows.into_iter().map(Topic::wire).collect())
}

pub(crate) async fn stats(db: &Database, c: &Chat) -> Result<Value, Error> {
    // Count unmarked edits from the smaller versions table. Multiple versions
    // and messages with both an edit mark and a version count just once.
    const SQL:&str="WITH msg AS (
        SELECT COUNT(*) AS messages, MIN(date) AS first_date, MAX(date) AS last_date,
            COUNT(CASE WHEN is_deleted=1 THEN 1 END) AS deleted,
            COUNT(CASE WHEN edit_date IS NOT NULL AND COALESCE(edit_hide,0)=0 THEN 1 END) AS marked
        FROM messages WHERE account_id=$1 AND chat_id=$2
    ), unmarked AS (
        SELECT COUNT(DISTINCT v.message_id) AS n FROM message_versions v JOIN messages m
        ON m.account_id=v.account_id AND m.chat_id=v.chat_id AND m.id=v.message_id
        WHERE v.account_id=$1 AND v.chat_id=$2 AND (m.edit_date IS NULL OR COALESCE(m.edit_hide,0)<>0)
    ), files AS (
        SELECT COUNT(*) AS n, CAST(COALESCE(SUM(file_size),0) AS BIGINT) AS bytes
        FROM media WHERE account_id=$1 AND chat_id=$2
    ) SELECT msg.messages,msg.first_date,msg.last_date,msg.deleted,msg.marked+unmarked.n,files.n,files.bytes
      FROM msg CROSS JOIN unmarked CROSS JOIN files";
    type Stats = (
        i64,
        Option<NaiveDateTime>,
        Option<NaiveDateTime>,
        i64,
        i64,
        i64,
        i64,
    );
    let (messages, first, last, deleted, edited, files, bytes) = with_pool!(db, pool, {
        sqlx::query_as::<_, Stats>(SQL)
            .bind(c.account_id)
            .bind(c.id)
            .fetch_one(pool)
            .await?
    });
    let mb = if bytes == 0 {
        json!(0)
    } else {
        json!(((bytes as f64 / 1048576.0) * 100.0).round_ties_even() / 100.0)
    };
    Ok(
        json!({"chat_id":c.id,"messages":messages,"media_files":files,"total_size_bytes":bytes,
        "total_size_mb":mb,"first_message_date":iso(first),"last_message_date":iso(last),
        "deleted_messages":deleted,"edited_messages":edited}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    async fn shared(db: &Database) -> SenderSource {
        let every = ChatScope::from_columns([], None, None, false);
        db.sender_source(every.limited()).await
    }

    // The archive can sit behind an earlier search_path schema that has no
    // `chat_folders`. The probe must see the table the viewer queries read.
    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL database"]
    async fn postgres_folder_ref_probe_follows_the_search_path() {
        let url = std::env::var("TA_VIEWER_CHATS_TEST_POSTGRES").unwrap();
        let Database::Postgres(pool) = Database::connect(&url).await.unwrap() else {
            panic!("TA_VIEWER_CHATS_TEST_POSTGRES must name PostgreSQL");
        };
        let mut c = pool.acquire().await.unwrap();
        let probe = async |c: &mut sqlx::PgConnection| -> bool {
            sqlx::query_scalar(PG_FOLDER_REF)
                .fetch_one(c)
                .await
                .unwrap()
        };
        sqlx::raw_sql(
            "DROP SCHEMA IF EXISTS probe_aux, probe_archive CASCADE;
            CREATE SCHEMA probe_archive; CREATE SCHEMA probe_aux;
            CREATE TABLE probe_archive.chat_folders (id INTEGER, ref VARCHAR(22));
            SET search_path = probe_aux, probe_archive",
        )
        .execute(&mut *c)
        .await
        .unwrap();
        assert!(
            probe(&mut c).await,
            "archive behind an empty earlier schema"
        );
        // The old probe read only current_schema(), here probe_aux.
        let current: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM information_schema.columns
             WHERE table_schema=current_schema() AND table_name='chat_folders' AND column_name='ref')",
        )
        .fetch_one(&mut *c)
        .await
        .unwrap();
        assert!(!current);
        sqlx::raw_sql("SET search_path = probe_aux")
            .execute(&mut *c)
            .await
            .unwrap();
        assert!(!probe(&mut c).await, "no visible chat_folders");
        sqlx::raw_sql(
            "SET search_path = probe_aux, probe_archive;
            ALTER TABLE probe_archive.chat_folders DROP COLUMN ref",
        )
        .execute(&mut *c)
        .await
        .unwrap();
        assert!(!probe(&mut c).await, "a 9.x table without ref");
        sqlx::raw_sql("RESET search_path; DROP SCHEMA probe_aux, probe_archive CASCADE")
            .execute(&mut *c)
            .await
            .unwrap();
    }

    // F012: a chat deleted between the page read and the count read must not
    // change the total the page is reported with.
    #[tokio::test]
    async fn page_and_total_read_one_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.db");
        let url = format!("sqlite:///{}?mode=rwc", path.display());
        let db = Database::connect(&url).await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::raw_sql(
            "PRAGMA journal_mode=WAL;
            INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
            VALUES (1,7,'newer','private',0),(1,8,'older','private',0);
            INSERT INTO messages (account_id,chat_id,id,date,is_outgoing,is_pinned)
            VALUES (1,7,1,'2024-02-01 00:00:00',0,0),(1,8,1,'2024-01-01 00:00:00',0,0);",
        )
        .execute(pool)
        .await
        .unwrap();
        let writer = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        let filter = Filter::parse(HashMap::from([("limit".into(), "1".into())]))
            .ok()
            .unwrap();
        let scope = ChatScope::from_columns([], None, None, false);
        let (page, total) = listing(&db, &scope, &filter, shared(&db).await, async || {
            sqlx::raw_sql("DELETE FROM messages WHERE chat_id=7; DELETE FROM chats WHERE id=7")
                .execute(&writer)
                .await
                .unwrap();
        })
        .await
        .ok()
        .unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].chat.chat_ref, "newer");
        // Two chats existed when the page was read, so one more is still to
        // load: has_more stays true for this response.
        assert_eq!(total, 2);
        let (page, total) = page_and_total(&db, &scope, &filter, shared(&db).await)
            .await
            .ok()
            .unwrap();
        assert_eq!((page[0].chat.chat_ref.as_str(), total), ("older", 1));
    }

    // Three accounts. A shared group lists its lowest account's copy. Chat
    // 10's listed copy is stale and chat 70's is empty, so both lookups
    // pass the other copies' newer rows. Chat 20 is one private id held by
    // two accounts, listed twice. Chat 30's newest rows are deleted, so its
    // preview is an older row; chat 40's are all deleted. Dates tie across
    // ids and spellings.
    const SHAPES: &str = "
INSERT INTO accounts(id,label) VALUES(2,'two'),(3,'three');
INSERT INTO chats(account_id,id,ref,type,last_synced_message_id) VALUES
 (1,10,'a10','group',0),(2,10,'b10','group',0),(3,10,'c10','group',0),
 (1,20,'a20','private',0),(2,20,'b20','private',0),
 (1,30,'a30','group',0),(1,40,'a40','group',0),(2,50,'b50','channel',0),(3,60,'c60','group',0),
 (1,70,'a70','group',0),(2,70,'b70','group',0);
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<200)
INSERT INTO messages(account_id,chat_id,id,date,text,is_outgoing,is_pinned,is_deleted)
SELECT a, c, i, '2025-01-' || printf('%02d', 1 + i/10) || ' 00:00:0' || (i%3) ||
         CASE i%4 WHEN 0 THEN '' WHEN 1 THEN '.000000' WHEN 2 THEN '.5' ELSE '.500000' END,
       't' || i, 0, 0, CASE WHEN c IN (30,40) AND i>150 THEN 1 ELSE 0 END
FROM n, (SELECT 1 AS a, 10 AS c UNION ALL SELECT 2,10 UNION ALL SELECT 1,20 UNION ALL SELECT 2,20
         UNION ALL SELECT 1,30 UNION ALL SELECT 1,40 UNION ALL SELECT 2,50 UNION ALL SELECT 2,70)
WHERE NOT (a=1 AND c=10 AND i>40) AND NOT (c=40 AND i<=150) AND NOT (c=50 AND i%2=0);";

    fn shapes_filter(limit: i64, offset: i64) -> Filter {
        Filter::parse(HashMap::from([
            ("limit".into(), limit.to_string()),
            ("offset".into(), offset.to_string()),
        ]))
        .ok()
        .unwrap()
    }

    async fn shapes() -> Database {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::raw_sql(SHAPES).execute(pool).await.unwrap();
        db
    }

    type Listed = (String, Option<String>, Option<i64>, Option<String>);

    async fn listed(pool: &sqlx::SqlitePool, sql: String, filter: &Filter) -> Vec<Listed> {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(filter.limit)
            .bind(filter.offset)
            .fetch_all(pool)
            .await
            .unwrap()
            .iter()
            .map(|row| {
                use sqlx::Row;
                // Dates as stored, unparsed, so a spelling change shows.
                (
                    row.get("ref"),
                    row.try_get_unchecked("last_message_date").unwrap(),
                    row.get("message_id"),
                    row.try_get_unchecked("message_date").unwrap(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn sqlite_page_matches_the_lookups_it_replaced() {
        let db = shapes().await;
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let scope = ChatScope::from_columns([], None, None, false);
        for (limit, offset) in [(50, 0), (1, 0), (2, 1), (3, 3), (4, 6), (2, 8), (5, 20)] {
            let filter = shapes_filter(limit, offset);
            let sql = page_query::<sqlx::Sqlite>(&scope, &filter, shared(&db).await)
                .sql()
                .as_str()
                .to_owned();
            // PostgreSQL still gets the query as it was before #881, and
            // without a scope its text is the same for both databases.
            let legacy = page_query::<sqlx::Postgres>(&scope, &filter, shared(&db).await)
                .sql()
                .as_str()
                .to_owned();
            assert_ne!(legacy, sql);
            let expected = listed(pool, legacy, &filter).await;
            assert_eq!(
                listed(pool, sql, &filter).await,
                expected,
                "{limit} {offset}"
            );
            if offset == 0 && limit == 50 {
                // Stale and empty listed copies keep their own date, and a
                // deleted tail never becomes the preview.
                assert_eq!(expected.len(), 8);
                let get = |r: &str| expected.iter().find(|row| row.0 == r).unwrap().clone();
                assert_eq!(get("a10").1.as_deref(), Some("2025-01-05 00:00:01"));
                assert_eq!(get("a70").1, None);
                assert!(get("b20").1.is_some());
                assert_eq!(get("a30").2, Some(150));
                assert_eq!(get("a40").2, None);
            }
        }
    }

    #[tokio::test]
    async fn sqlite_page_lookups_use_the_bounded_indexes() {
        let db = shapes().await;
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        let scope = ChatScope::from_columns([], None, None, false);
        let filter = shapes_filter(50, 0);
        let sql = page_query::<sqlx::Sqlite>(&scope, &filter, shared(&db).await)
            .sql()
            .as_str()
            .to_owned();
        let plan = listed_plan(pool, format!("EXPLAIN QUERY PLAN {sql}"), &filter).await;
        // The newest rows of the chat come from (chat_id, date DESC) in
        // index order, with no sort, so the LIMIT stops the walk early.
        let walk = plan
            .iter()
            .position(|line| {
                line == "SEARCH recent USING INDEX idx_messages_chat_date_desc (chat_id=?)"
            })
            .unwrap_or_else(|| panic!("{plan:?}"));
        assert!(!plan[walk + 1].starts_with("USE TEMP B-TREE"), "{plan:?}");
        assert!(
            page_query::<sqlx::Sqlite>(&scope, &filter, shared(&db).await)
                .sql()
                .as_str()
                .contains(&format!("ORDER BY recent.date DESC LIMIT {RECENT})"))
        );
        // A stale copy's MAX(date) reads its own entries of a covering
        // index; the preview walks (chat_id, date DESC) from the newest row.
        // Neither reads table rows of other copies or sorts a whole chat.
        assert!(
            plan.iter().any(|line| line
                == "SEARCH m USING COVERING INDEX idx_messages_topic (chat_id=? AND account_id=?)"),
            "{plan:?}"
        );
        assert!(
            plan.iter()
                .any(|line| line
                    == "SEARCH latest USING INDEX idx_messages_chat_date_desc (chat_id=?)"),
            "{plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|line| line.starts_with("SEARCH latest USING INDEX sqlite_autoindex")),
            "{plan:?}"
        );
    }

    async fn listed_plan(pool: &sqlx::SqlitePool, sql: String, filter: &Filter) -> Vec<String> {
        use sqlx::Row;
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(filter.limit)
            .bind(filter.offset)
            .fetch_all(pool)
            .await
            .unwrap()
            .iter()
            .map(|row| row.get::<String, _>("detail"))
            .collect()
    }
}
