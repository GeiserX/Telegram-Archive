use crate::App;
use axum::http::{HeaderMap, header::COOKIE};
use sqlx::{FromRow, Result};
use std::collections::BTreeSet;
use ta_db::{Claimant, PushOwner};
use ta_scope::{ChatScope, Principal};

#[derive(FromRow, Clone, Eq, PartialEq, Hash)]
pub(crate) struct Chat {
    pub account_id: i32,
    pub id: i64,
    pub chat_ref: String,
}

impl Chat {
    pub fn allowed(&self, scope: &ChatScope) -> bool {
        scope.allows(self.account_id.into(), self.id, &self.chat_ref)
    }
}

#[derive(FromRow)]
struct Grant {
    allowed_accounts: Option<String>,
    allowed_chat_refs: Option<String>,
    allowed_chat_ids: Option<String>,
    no_download: i32,
}

impl Grant {
    fn scope(&self) -> ChatScope {
        ChatScope::from_columns(
            [],
            self.allowed_accounts.as_deref(),
            self.allowed_chat_refs.as_deref(),
            self.allowed_chat_ids.is_some(),
        )
    }
}

pub(crate) struct Access {
    scopes: Vec<ChatScope>,
    pub no_download: bool,
    // The share link that minted the session, when known.
    pub source: Option<i32>,
}

impl Access {
    // Persist the intersection at registration. A later grant expansion
    // must never expand a previously registered channel.
    pub fn snapshot(&self) -> (Option<String>, Option<String>) {
        fn intersect<'a, T: Clone + Ord + 'a>(
            mut sets: impl Iterator<Item = &'a BTreeSet<T>>,
        ) -> Option<BTreeSet<T>> {
            let mut common = sets.next()?.clone();
            for set in sets {
                common.retain(|v| set.contains(v));
            }
            Some(common)
        }
        let accounts = intersect(self.scopes.iter().filter_map(ChatScope::allowed_accounts));
        let refs = intersect(self.scopes.iter().filter_map(ChatScope::allowed_chat_refs));
        (
            accounts.map(|s| serde_json::json!(s).to_string()),
            refs.map(|s| serde_json::json!(s).to_string()),
        )
    }

    fn add(&mut self, grant: Grant) {
        self.no_download |= grant.no_download != 0;
        self.scopes.push(grant.scope());
    }

    pub fn allows(&self, chat: &Chat) -> bool {
        self.scopes.iter().all(|s| chat.allowed(s))
    }
}

pub(crate) struct Identity {
    pub user: Principal,
    session: Option<String>,
}

impl Identity {
    pub fn new(app: &App, user: Principal, headers: &HeaderMap) -> Self {
        let proxy = headers
            .get(&app.settings.proxy_header)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.trim() == user.username);
        let session = if proxy {
            None
        } else {
            ta_scope::session_cookie(
                headers
                    .get_all(COOKIE)
                    .iter()
                    .filter_map(|v| v.to_str().ok()),
            )
            .map(ta_scope::viewer_session_id)
        };
        Self { user, session }
    }

    // Keep the original scope as an upper bound, even if a persistent grant
    // expands. Session deletion, account disable and token expiry are distinct.
    pub async fn refresh(&self, app: &App) -> Result<Option<Access>> {
        // A master without a session cookie, such as the trusted proxy's,
        // has nothing stored to check. Keep its scope without a connection,
        // so a busy or failing pool never closes its socket as revoked.
        if self.user.role == "master" && self.session.is_none() {
            return Ok(Some(Access {
                scopes: vec![self.user.scope.clone()],
                no_download: self.user.no_download,
                source: None,
            }));
        }
        match &app.db {
            ta_db::Database::Sqlite(pool) => {
                let mut conn = pool.acquire().await?;
                self.refresh_sqlite(app, &mut conn).await
            }
            ta_db::Database::Postgres(pool) => {
                let mut conn = pool.acquire().await?;
                self.refresh_postgres(app, &mut conn).await
            }
        }
    }

    pub(crate) async fn refresh_sqlite(
        &self,
        app: &App,
        conn: &mut sqlx::SqliteConnection,
    ) -> Result<Option<Access>> {
        refresh_on!(self, app, conn)
    }

    pub(crate) async fn refresh_postgres(
        &self,
        app: &App,
        conn: &mut sqlx::PgConnection,
    ) -> Result<Option<Access>> {
        refresh_on!(self, app, conn)
    }
}

macro_rules! refresh_on {
    ($self:expr, $app:expr, $conn:expr) => {{
        let mut access = Access {
            scopes: vec![$self.user.scope.clone()],
            no_download: $self.user.no_download,
            source: None,
        };
        let mut source = None;
        if let Some(token) = &$self.session {
            #[derive(FromRow)]
            struct Session {
                source_token_id: Option<i32>,
                #[sqlx(flatten)]
                grant: Grant,
            }
            let cutoff = ta_clock::now().timestamp_millis() as f64 / 1000.
                - $app.settings.lifetime.as_secs_f64();
            let Some(row) = sqlx::query_as::<_, Session>(
                "SELECT source_token_id, allowed_accounts, allowed_chat_refs, allowed_chat_ids, no_download
                 FROM viewer_sessions WHERE token=$1 AND username=$2 AND role=$3 AND created_at>$4",
            )
            .bind(token)
            .bind(&$self.user.username)
            .bind(&$self.user.role)
            .bind(cutoff)
            .fetch_optional(&mut *$conn)
            .await?
            else {
                return Ok(None);
            };
            access.add(row.grant);
            source = row.source_token_id;
        }
        if $self.user.role != "master" {
            let live = if $self.user.role == "token" {
                // A persisted session identifies the exact token: its label may
                // change and link expiry only stops new exchanges, so only
                // revocation ends it. Never combine grants across labels.
                let rows = match source {
                    Some(id) => {
                        sqlx::query_as::<_, Grant>(
                            "SELECT allowed_accounts, allowed_chat_refs, allowed_chat_ids, no_download
                             FROM viewer_tokens WHERE id=$1 AND is_revoked=0",
                        )
                        .bind(id)
                        .fetch_all(&mut *$conn)
                        .await?
                    }
                    None => {
                        sqlx::query_as::<_, Grant>(concat!(
                            "SELECT allowed_accounts, allowed_chat_refs, allowed_chat_ids, no_download
                             FROM viewer_tokens WHERE ",
                            ta_db::share_name!(),
                            "=$1
                             AND is_revoked=0 AND (expires_at IS NULL OR expires_at>$2)"
                        ))
                        .bind(&$self.user.username)
                        .bind(ta_db::Stamp(ta_clock::now().naive_utc()))
                        .fetch_all(&mut *$conn)
                        .await?
                    }
                };
                if rows.is_empty() {
                    false
                } else {
                    for row in rows {
                        access.add(row);
                    }
                    true
                }
            } else if !$app.settings.configured.contains(&$self.user.username) {
                let row = sqlx::query_as::<_, Grant>(
                    "SELECT allowed_accounts, allowed_chat_refs, allowed_chat_ids, no_download
                     FROM viewer_accounts WHERE username=$1 AND is_active=1",
                )
                .bind(&$self.user.username)
                .fetch_optional(&mut *$conn)
                .await?;
                match row {
                    Some(row) => {
                        access.add(row);
                        true
                    }
                    None => false,
                }
            } else {
                true
            };
            if !live {
                return Ok(None);
            }
        }
        access.source = source;
        Ok(Some(access))
    }};
}
use refresh_on;

impl App {
    pub async fn resolve(&self, name: &str) -> Result<Option<Chat>> {
        query!(
            &self.db,
            fetch_optional,
            Chat,
            "SELECT account_id, id, ref AS chat_ref FROM chats WHERE ref=$1 AND ref<>''",
            name
        )
    }

    // The process-wide filter the access layer also uses. A failed
    // normalization is not cached; this call then uses the configured ids.
    pub async fn displayed(&self, id: i64) -> Result<bool> {
        let Some(configured) = &self.settings.display else {
            return Ok(true);
        };
        if configured.is_empty() {
            return Ok(false);
        }
        let ids = ta_scope::display_filter(configured, || async {
            let mut ids = configured.clone();
            for value in &mut ids {
                let raw = *value;
                if raw > 0
                    && let Some(marked) = (-1_000_000_000_000i64).checked_sub(raw)
                {
                    let rows = query!(
                        &self.db,
                        fetch_all,
                        (i64,),
                        "SELECT id FROM chats WHERE id IN ($1,$2)",
                        raw,
                        marked
                    )?;
                    if !rows.contains(&(raw,)) && rows.contains(&(marked,)) {
                        *value = marked;
                    }
                }
            }
            Ok::<_, sqlx::Error>(ids)
        })
        .await;
        Ok(ids.contains(&id))
    }

    /// Who owns the push channels stored under `name`. ta-db decides; this
    /// only passes the configured principals. Delivery asks here, and
    /// registration asks inside its transaction.
    pub async fn push_owner(&self, name: &str) -> Result<PushOwner> {
        self.db
            .push_owner(name, &self.settings.configured, ta_clock::now().naive_utc())
            .await
    }

    // Whether the owner of a push channel, named by its username, may still
    // receive this chat.
    pub async fn owner_allows(&self, name: &str, chat: &Chat) -> Result<bool> {
        let rows = match self.push_owner(name).await? {
            PushOwner::Owner(Claimant::Configured) => return Ok(true),
            PushOwner::Owner(Claimant::Viewer) => query!(
                &self.db,
                fetch_all,
                Grant,
                "SELECT allowed_accounts, allowed_chat_refs, allowed_chat_ids, no_download
                 FROM viewer_accounts WHERE username=$1 AND is_active=1",
                name
            )?,
            PushOwner::Owner(Claimant::Share(id)) => query!(
                &self.db,
                fetch_all,
                Grant,
                "SELECT allowed_accounts, allowed_chat_refs, allowed_chat_ids, no_download
                 FROM viewer_tokens WHERE id=$1 AND is_revoked=0",
                id
            )?,
            PushOwner::Collision(_) | PushOwner::Nobody => return Ok(false),
        };
        if rows.is_empty() {
            return Ok(false);
        }
        let mut access = Access {
            scopes: vec![],
            no_download: false,
            source: None,
        };
        for row in rows {
            access.add(row);
        }
        Ok(access.allows(chat))
    }
}
