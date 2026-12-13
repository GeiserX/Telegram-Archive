use crate::App;
use axum::http::{HeaderMap, header::COOKIE};
use sqlx::{FromRow, Result};
use std::collections::BTreeSet;
use ta_db::PushOwner;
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
            .map(String::from)
        };
        Self { user, session }
    }

    // Keep the original scope as an upper bound, even if a persistent grant
    // expands. Session deletion, account disable and token expiry are distinct.
    pub async fn refresh(&self, app: &App) -> Result<Option<Access>> {
        let mut access = Access {
            scopes: vec![self.user.scope.clone()],
            no_download: self.user.no_download,
            source: None,
        };
        let mut source = None;
        if let Some(token) = &self.session {
            #[derive(FromRow)]
            struct Session {
                source_token_id: Option<i32>,
                #[sqlx(flatten)]
                grant: Grant,
            }
            let cutoff = ta_clock::now().timestamp_millis() as f64 / 1000.
                - app.settings.lifetime.as_secs_f64();
            let Some(row) = query!(&app.db, fetch_optional, Session,
                "SELECT source_token_id, allowed_accounts, allowed_chat_refs, allowed_chat_ids, no_download
                 FROM viewer_sessions WHERE token=$1 AND username=$2 AND role=$3 AND created_at>$4",
                 token, &self.user.username, &self.user.role, cutoff)? else { return Ok(None) };
            access.add(row.grant);
            source = row.source_token_id;
        }
        if self.user.role != "master"
            && !app
                .owner(
                    &mut access,
                    &self.user.username,
                    source,
                    self.user.role == "token",
                )
                .await?
        {
            return Ok(None);
        }
        access.source = source;
        Ok(Some(access))
    }
}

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

    async fn owner(
        &self,
        access: &mut Access,
        name: &str,
        source: Option<i32>,
        token: bool,
    ) -> Result<bool> {
        if token {
            // A persisted session identifies the exact token: its label may
            // change and link expiry only stops new exchanges, so only
            // revocation ends it. Never combine grants across labels.
            let rows = match source {
                Some(id) => query!(
                    &self.db,
                    fetch_all,
                    Grant,
                    "SELECT allowed_accounts, allowed_chat_refs, allowed_chat_ids, no_download
                     FROM viewer_tokens WHERE id=$1 AND is_revoked=0",
                    id
                )?,
                None => query!(
                    &self.db,
                    fetch_all,
                    Grant,
                    concat!(
                        "SELECT allowed_accounts, allowed_chat_refs, allowed_chat_ids, no_download
                     FROM viewer_tokens WHERE ",
                        ta_db::share_name!(),
                        "=$1
                     AND is_revoked=0 AND (expires_at IS NULL OR expires_at>$2)"
                    ),
                    name,
                    ta_clock::now().naive_utc()
                )?,
            };
            if rows.is_empty() {
                return Ok(false);
            }
            for row in rows {
                access.add(row);
            }
        } else if !self.settings.configured.contains(name) {
            let Some(row) = query!(
                &self.db,
                fetch_optional,
                Grant,
                "SELECT allowed_accounts, allowed_chat_refs, allowed_chat_ids, no_download
                 FROM viewer_accounts WHERE username=$1 AND is_active=1",
                name
            )?
            else {
                return Ok(false);
            };
            access.add(row);
        }
        Ok(true)
    }

    /// Who may receive the push channels stored under `name`. A channel
    /// records only its owner name, so the name alone decides, never the
    /// `token:` prefix. Registration and delivery both use this.
    pub async fn channel_owner(&self, name: &str) -> Result<Channel> {
        if self.settings.configured.contains(name) {
            return Ok(Channel::Configured);
        }
        Ok(Channel::Owner(
            self.db
                .push_owner(name, ta_clock::now().naive_utc())
                .await?,
        ))
    }

    // Whether the owner of a push channel, named by its username, may still
    // receive this chat.
    pub async fn owner_allows(&self, name: &str, chat: &Chat) -> Result<bool> {
        if name.is_empty() {
            return Ok(true);
        }
        let rows = match self.channel_owner(name).await? {
            Channel::Configured => return Ok(true),
            Channel::Owner(PushOwner::Viewer) => query!(
                &self.db,
                fetch_all,
                Grant,
                "SELECT allowed_accounts, allowed_chat_refs, allowed_chat_ids, no_download
                 FROM viewer_accounts WHERE username=$1 AND is_active=1",
                name
            )?,
            Channel::Owner(PushOwner::Share(id)) => query!(
                &self.db,
                fetch_all,
                Grant,
                "SELECT allowed_accounts, allowed_chat_refs, allowed_chat_ids, no_download
                 FROM viewer_tokens WHERE id=$1 AND is_revoked=0",
                id
            )?,
            Channel::Owner(_) => return Ok(false),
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

/// The owner of the push channels stored under one name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Channel {
    /// A configured master or proxy principal.
    Configured,
    Owner(PushOwner),
}
