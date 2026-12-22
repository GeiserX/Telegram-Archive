//! Shared SQL visibility rules for both search surfaces.

use ta_scope::ChatScope;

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
