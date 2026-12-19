//! All dynamic fragments are static SQL. Values, including lists of grants, are bound.
use std::collections::{HashMap, HashSet};

use chrono::NaiveDateTime;
use serde_json::{Value, json};
use sqlx::{Encode, QueryBuilder, Type};
use ta_db::Database;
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
) -> Result<(Vec<PageRow>, i64), Error> {
    if filter.folder.is_some() && !has_folder_ref(db).await? {
        return Ok((Vec::new(), 0));
    }
    listing(db, scope, filter, async || {}).await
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
        Database::Postgres(pool) => {
            sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM information_schema.columns
                 WHERE table_schema=current_schema() AND table_name='chat_folders' AND column_name='ref')",
            )
            .fetch_one(pool)
            .await?
        }
    })
}

// `between` runs between the two reads; tests use it to commit a change there.
async fn listing(
    db: &Database,
    scope: &ChatScope,
    filter: &Filter,
    between: impl AsyncFnOnce(),
) -> Result<(Vec<PageRow>, i64), Error> {
    Ok(match db {
        Database::Sqlite(pool) => {
            let mut tx = pool.begin().await?;
            let page = page_query(scope, filter)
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
            let page = page_query(scope, filter)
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

// A deleted message still orders its chat, but is never a preview.
// Only page rows need the preview, sender and media probes.
fn page_query<D: sqlx::Database>(scope: &ChatScope, filter: &Filter) -> QueryBuilder<D>
where
    String: Encode<'static, D> + Type<D>,
    i64: Encode<'static, D> + Type<D>,
    D::Arguments: Default,
{
    {
        let mut q = matching(scope, filter);
        q.push(
            ", page AS (
            SELECT k.*, (SELECT MAX(m.date) FROM messages m
                WHERE m.account_id=k.account_id AND m.chat_id=k.id) AS last_message_date
            FROM matching k ORDER BY last_message_date DESC NULLS LAST,k.id DESC,k.account_id DESC
            LIMIT ",
        )
        .push_bind(filter.limit)
        .push(" OFFSET ")
        .push_bind(filter.offset)
        .push(
            ")
            SELECT c.*,p.last_message_date,m.id AS message_id,m.date AS message_date,
                SUBSTR(m.text,1,400) AS message_text,m.raw_data,m.is_outgoing,m.sender_name,
                (SELECT first_name FROM users WHERE id=m.sender_id) AS sender_first,
                (SELECT last_name FROM users WHERE id=m.sender_id) AS sender_last,
                (SELECT username FROM users WHERE id=m.sender_id) AS sender_username,
                (SELECT media.type FROM media WHERE media.account_id=m.account_id
                    AND media.chat_id=m.chat_id AND media.message_id=m.id LIMIT 1) AS media_type
            FROM page p JOIN chats c ON c.account_id=p.account_id AND c.id=p.id AND c.ref=p.ref
            LEFT JOIN messages m ON m.account_id=p.account_id AND m.chat_id=p.id
                AND m.id=(SELECT latest.id FROM messages latest WHERE latest.account_id=p.account_id
                    AND latest.chat_id=p.id AND COALESCE(latest.is_deleted,0)=0
                    ORDER BY latest.date DESC,latest.id DESC LIMIT 1)
            ORDER BY p.last_message_date DESC NULLS LAST,p.id DESC,p.account_id DESC",
        );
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
        let (page, total) = listing(&db, &scope, &filter, async || {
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
        let (page, total) = page_and_total(&db, &scope, &filter).await.ok().unwrap();
        assert_eq!((page[0].chat.chat_ref.as_str(), total), ("older", 1));
    }
}
