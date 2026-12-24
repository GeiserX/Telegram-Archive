//! Shared SQL visibility rules for both search surfaces.

use ta_db::Database;
use ta_scope::ChatScope;
use ta_search::PG_TSQUERY_FROM_SEARCH;

pub(super) struct Grants {
    pub display: Option<String>,
    pub accounts: Option<Vec<i64>>,
    pub refs: Option<String>,
}

impl From<&ChatScope> for Grants {
    fn from(scope: &ChatScope) -> Self {
        Self {
            display: scope
                .display_ids()
                .map(|ids| serde_json::json!(ids).to_string()),
            accounts: scope
                .allowed_accounts()
                .map(|ids| ids.iter().copied().collect()),
            refs: scope
                .allowed_chat_refs()
                .map(|refs| serde_json::json!(refs).to_string()),
        }
    }
}

/// The keys of the few chats a login's refs name, so PostgreSQL can start from
/// those chats instead of every text hit in the archive. The two lists are
/// matched apart, so together they can name more chats than the refs do.
/// They never replace [access], which still decides what the login sees.
///
/// `query` is the search as a finished tsquery. With its value PostgreSQL knows
/// how common the words are, and starts from the chats' own messages or the
/// text index, whichever has less to read. A subquery hides that from it.
pub(super) struct Chats {
    pub accounts: Vec<i64>,
    pub ids: Vec<i64>,
    pub query: String,
    pub few_media: bool,
}

/// A login with more chats than this starts from the text hits, as an
/// unlimited login does. The change feed has the same limit.
pub(super) const FEW: usize = 100;

/// Several chats with at most this many media files look up each file's
/// transcript, as one chat does. For more, a rare word would take too long.
pub(super) const FEW_MEDIA: usize = 10_000;

impl Chats {
    pub async fn granted(
        db: &Database,
        scope: &ChatScope,
        search: &str,
    ) -> sqlx::Result<Option<Self>> {
        let (Database::Postgres(pool), Some(refs)) = (db, scope.allowed_chat_refs()) else {
            return Ok(None);
        };
        if refs.len() > FEW {
            return Ok(None);
        }
        let refs: Vec<&str> = refs.iter().map(String::as_str).collect();
        let (accounts, ids, query, few_media) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT COALESCE(array_agg(DISTINCT account_id::bigint), '{{}}'),
                    COALESCE(array_agg(DISTINCT id), '{{}}'),
                    COALESCE({PG_TSQUERY_FROM_SEARCH}::text, ''),
                    cardinality($2)=1 OR (SELECT COUNT(*) FROM (SELECT FROM chats c CROSS JOIN LATERAL (
                        SELECT FROM media m WHERE m.account_id+0=c.account_id AND m.chat_id=c.id LIMIT {FEW_MEDIA}+1 -- +0: use the chat's index
                    ) m WHERE c.ref=ANY($2) LIMIT {FEW_MEDIA}+1) n)<={FEW_MEDIA}
             FROM chats WHERE ref=ANY($2)"
        )))
        .bind(search)
        .bind(refs)
        .fetch_one(pool)
        .await?;
        Ok(Some(Self {
            accounts,
            ids,
            query,
            few_media,
        }))
    }

    /// The condition on `table`. One key as an equality also reaches the
    /// joined tables.
    pub fn predicate(&self, table: &str, next: usize) -> String {
        let key = |column: &str, param: usize, keys: &[i64]| match keys {
            [_] => format!("{table}.{column}=(${param}::bigint[])[1] AND "),
            _ => format!("{table}.{column}=ANY(${param}::bigint[]) AND "),
        };
        key("account_id", next, &self.accounts) + &key("chat_id", next + 1, &self.ids)
    }
}

// Only internal SQL fragments and numeric bounds enter the statement. Search
// text and all grant sets are parameters. A NULL grant differs from an empty
// array, which gives an empty IN set even for large lists of refs.
macro_rules! scoped_query {
    (sqlite, $grants:expr) => {
        $grants
            .accounts
            .as_ref()
            .map(|ids| serde_json::json!(ids).to_string())
    };
    (pg, $grants:expr) => {
        $grants.accounts.as_deref()
    };
    ($backend:ident, $row:ty, $sql:expr, $term:expr, $grants:expr) => {
        sqlx::query_as::<_, $row>(sqlx::AssertSqlSafe($sql))
            .bind($term)
            .bind($grants.display.as_deref())
            .bind(scoped_query!($backend, $grants))
            .bind($grants.refs.as_deref())
    };
}
pub(super) use scoped_query;

pub(super) fn access(postgres: bool) -> String {
    let sets = if postgres {
        "display_ids AS (SELECT CAST(value AS BIGINT) FROM jsonb_array_elements_text(CAST($2 AS jsonb))),
         accounts_allowed AS (SELECT unnest($3::bigint[])),
         refs_allowed AS (SELECT value FROM jsonb_array_elements_text(CAST($4 AS jsonb)))"
    } else {
        "display_ids AS (SELECT value FROM json_each($2)),
         accounts_allowed AS (SELECT value FROM json_each($3)),
         refs_allowed AS (SELECT value FROM json_each($4))"
    };
    // Sender badges follow the account picker. A direct account grant wins,
    // otherwise only ref holders are visible. Display preferences do not apply.
    // Match the timeline: 9.x kept the last owner (normally the highest id
    // on SQLite), then masked it without falling back to another account.
    format!(
        "WITH {sets},
        entitled AS NOT MATERIALIZED (
            SELECT * FROM chats
            WHERE ($2 IS NULL OR id IN (SELECT * FROM display_ids))
              AND ($3 IS NULL OR account_id IN (SELECT * FROM accounts_allowed))
              AND ($4 IS NULL OR ref IN (SELECT * FROM refs_allowed))
        ),
        owners AS (
            SELECT MAX(id) AS id, telegram_user_id FROM accounts
            WHERE telegram_user_id IS NOT NULL GROUP BY telegram_user_id
        ),
        senders AS (
            SELECT id, telegram_user_id FROM owners
            WHERE id IN (SELECT * FROM accounts_allowed)
               OR ($3 IS NULL AND ($4 IS NULL OR id IN (
                   SELECT account_id FROM chats WHERE ref IN (SELECT * FROM refs_allowed)
               )))
        )"
    )
}

pub(super) const CHAT: &str = "JOIN entitled c ON c.account_id=m.account_id AND c.id=m.chat_id";
pub(super) const SENDER: &str = "LEFT JOIN senders s ON s.telegram_user_id=m.sender_id";

// Fold before selecting any page, even when the lower copy has no matches.
pub(super) const FOLD: &str = "(c.type='private' OR NOT EXISTS (
    SELECT 1 FROM entitled other WHERE other.id=c.id
    AND other.type <> 'private' AND other.account_id < c.account_id
))";

pub(super) const ORDER: &str = "m.date DESC, m.account_id DESC, m.chat_id DESC, m.id DESC";
