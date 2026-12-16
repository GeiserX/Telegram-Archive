use std::collections::{HashMap, HashSet};

use axum::{
    Json,
    body::Bytes,
    extract::Query,
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use ta_db::Database;

use crate::{Admin, Params, Result, bad, invalid};

/// Optional bridge to a process-local session cache and WebSocket registry.
/// Install as `Extension<Arc<dyn LiveSessions>>`. `matching` reports cached
/// sessions without changing them. `revoke` removes matching cached sessions,
/// signals their sockets to close, and returns the removed (session key,
/// username) pairs, including any that were never persisted.
pub trait LiveSessions: Send + Sync {
    /// The cached (session key, username) pairs `revoke` would remove now.
    /// Push cleanup reads their owners first, so a failed cleanup leaves the
    /// cache intact and a retry finds them again.
    fn matching(&self, target: Revocation<'_>) -> Vec<(String, String)>;

    fn revoke(&self, target: Revocation<'_>) -> Vec<(String, String)>;

    /// Hosts that can retain unpersisted sessions can report a kept cookie
    /// here so the audit event also reflects cache-only sessions.
    fn contains(&self, _key: &str, _username: &str) -> bool {
        false
    }
}

#[derive(Clone, Copy)]
pub enum Revocation<'a> {
    Username(&'a str),
    SourceToken(i64),
    /// Preserve a session only if both its key and its username match.
    All {
        keep: Option<(&'a str, &'a str)>,
    },
}

impl Admin {
    /// The cached sessions `revoke` would end now, as (session key,
    /// username). Read before the transaction, so their owners' channels go
    /// in it: a session that lives only in memory has no row to return.
    /// Reading changes nothing, so a failed transaction leaves them cached.
    pub(super) fn cached(&self, target: Revocation<'_>) -> HashMap<String, String> {
        self.live
            .as_ref()
            .map(|live| {
                live.matching(target)
                    .into_iter()
                    .map(|(key, username)| (ta_scope::viewer_session_id(&key), username))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// After the commit, end the matching cached sessions and close their
    /// sockets. Their channels went in the transaction. This touches memory
    /// only and cannot fail, so a committed change always ends them, even
    /// if a later step such as the audit record fails.
    pub(super) fn end_cached(
        &self,
        target: Revocation<'_>,
        mut ended: HashMap<String, String>,
    ) -> HashMap<String, String> {
        if let Some(live) = &self.live {
            for (key, username) in live.revoke(target) {
                ended
                    .entry(ta_scope::viewer_session_id(&key))
                    .or_insert(username);
            }
        }
        ended
    }
}

fn keep_current(params: &Params, body: &[u8]) -> Result<bool> {
    if let Some(value) = params.get("keep_current") {
        return match value.to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "y" | "on" | "t" => Ok(true),
            "0" | "false" | "no" | "n" | "off" | "f" => Ok(false),
            _ => Err(invalid(
                "query",
                "keep_current",
                "bool_parsing",
                "Input should be a valid boolean",
            )),
        };
    }
    if body.trim_ascii().is_empty() {
        return Ok(false);
    }
    let data: Value = serde_json::from_slice(body).map_err(|_| bad("Body must be JSON"))?;
    let obj = data
        .as_object()
        .ok_or_else(|| bad("Body must be a JSON object"))?;
    match obj.get("keep_current") {
        None => Ok(false),
        Some(Value::Bool(keep)) => Ok(*keep),
        _ => Err(bad("keep_current must be true or false")),
    }
}

fn cookie(headers: &HeaderMap) -> Option<&str> {
    ta_scope::session_cookie(
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|h| h.to_str().ok()),
    )
}

pub async fn end_all(
    admin: Admin,
    Query(params): Query<Params>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response> {
    let keep = keep_current(&params, &body)?;
    let caller = cookie(&headers);
    let candidate = caller.filter(|_| keep);
    // The username predicate prevents a proxy master from keeping a different
    // user's session by presenting an unrelated cookie. Stored sessions and
    // their owners' push channels end together. A failed cleanup is an error,
    // never a success that leaves logged-out devices receiving alerts.
    let target = Revocation::All {
        keep: candidate.map(|key| (key, admin.username.as_str())),
    };
    let mut ended = admin.cached(target);
    // viewer_sessions stores the hashed session id; the live cache keeps
    // the cookie.
    let candidate_id = candidate.map(ta_scope::viewer_session_id);
    macro_rules! run_end_all {
        ($tx:expr) => {{
            let mut tx = $tx;
            // Lock matching share links in ascending id order before deleting
            // viewer_sessions so concurrent token updates/deletes take locks
            // in the same order, and so stale pre-rename sessions purge only
            // their link's current name.
            let token_ids: Vec<i32> = sqlx::query_scalar(
                "SELECT DISTINCT source_token_id FROM viewer_sessions
                 WHERE ($1 IS NULL OR token <> $1 OR username <> $2)
                   AND role = 'token' AND source_token_id IS NOT NULL
                 ORDER BY source_token_id",
            )
            .bind(candidate_id.as_deref())
            .bind(&admin.username)
            .fetch_all(&mut *tx)
            .await?;
            let mut link_names: HashMap<i32, Option<String>> = HashMap::new();
            for id in token_ids {
                let current = ta_db::share_link_name(&mut *tx, id.into()).await?;
                link_names.insert(id, current);
            }
            let deleted: Vec<(String, String, String, Option<i32>)> = sqlx::query_as(
                "DELETE FROM viewer_sessions
                WHERE $1 IS NULL OR token <> $1 OR username <> $2
                RETURNING token, username, role, source_token_id",
            )
            .bind(candidate_id.as_deref())
            .bind(&admin.username)
            .fetch_all(&mut *tx)
            .await?;
            // A share login can commit between the scan and the DELETE. Its
            // link is not locked, and locking it now would take the link
            // after its session, the reverse of token updates and deletes,
            // which can deadlock: roll back and start again.
            let unlocked = deleted.iter().any(|(_, _, role, id)| {
                role == "token" && id.is_some_and(|id| !link_names.contains_key(&id))
            });
            if unlocked {
                tx.rollback().await?;
                None
            } else {
                let kept = match candidate {
                    Some(key) => {
                        admin
                            .live
                            .as_ref()
                            .is_some_and(|live| live.contains(key, &admin.username))
                            || sqlx::query_scalar::<_, bool>(
                                "SELECT EXISTS(SELECT 1 FROM viewer_sessions
                             WHERE token = $1 AND username = $2)",
                            )
                            .bind(candidate_id.as_deref())
                            .bind(&admin.username)
                            .fetch_one(&mut *tx)
                            .await?
                    }
                    None => false,
                };
                let deleted_keys: HashSet<String> = deleted
                    .iter()
                    .map(|(token, _, _, _)| token.clone())
                    .collect();
                // Include only cache-only sessions from the pre-tx snapshot; any
                // persisted session is resolved from viewer_sessions/viewer_tokens
                // below so a stale cached username never purges another owner.
                let mut owners: HashSet<String> = ended
                    .iter()
                    .filter(|(key, _)| !deleted_keys.contains(*key))
                    .map(|(_, name)| name.clone())
                    .collect();
                for (_, name, role, source_id) in &deleted {
                    if role == "token" {
                        if let Some(id) = source_id {
                            owners.extend(link_names.get(id).cloned().flatten());
                        }
                    } else {
                        owners.insert(name.clone());
                    }
                }
                // Only purge legacy unnamed 9.x channels (owned by the configured
                // master) when no master session is kept.
                if !kept {
                    owners.insert(String::new());
                }
                ta_db::purge_channels_many(&mut *tx, &owners).await?;
                tx.commit().await?;
                let deleted: Vec<(String, String)> = deleted
                    .into_iter()
                    .map(|(token, name, _, _)| (token, name))
                    .collect();
                Some((deleted, deleted_keys, owners, kept))
            }
        }};
    }
    let mut attempts = 0;
    let (deleted, deleted_keys, purged, kept) = loop {
        let done = match &admin.db {
            Database::Sqlite(pool) => run_end_all!(pool.begin_with("BEGIN IMMEDIATE").await?),
            Database::Postgres(pool) => run_end_all!(pool.begin().await?),
        };
        if let Some(done) = done {
            break done;
        }
        attempts += 1;
        if attempts == END_ALL_ATTEMPTS {
            return Err(sqlx::Error::Protocol(
                "new sessions kept starting while every session was ended; try again".into(),
            )
            .into());
        }
    };
    ended.extend(deleted);
    // Keyed by the stored id, like `ended` and `deleted_keys`.
    let revoked_cache: Vec<(String, String)> = admin
        .live
        .as_ref()
        .map(|live| {
            live.revoke(target)
                .into_iter()
                .map(|(key, username)| (ta_scope::viewer_session_id(&key), username))
                .collect()
        })
        .unwrap_or_default();
    // A session that lived only in memory and began after the snapshot was
    // ended too, but its owner's channels were not in the transaction.
    // Never include persisted sessions here: their owners were already
    // resolved and purged inside the transaction above.
    let late: Vec<String> = revoked_cache
        .iter()
        .filter(|(key, name)| !deleted_keys.contains(key) && !purged.contains(name))
        .map(|(_, name)| name.clone())
        .collect();
    for (key, username) in revoked_cache {
        ended.entry(key).or_insert(username);
    }
    if !late.is_empty() {
        with_pool!(admin.db, pool, {
            let mut tx = pool.begin().await?;
            ta_db::purge_channels_many(&mut *tx, &late).await?;
            tx.commit().await?;
        });
    }
    let current_ended = caller
        .is_some_and(|key| ended.get(&ta_scope::viewer_session_id(key)) == Some(&admin.username));
    let action = if kept {
        "sessions_ended_all:kept_current"
    } else {
        "sessions_ended_all"
    };
    let _ = admin.record(action, "/api/admin/sessions/end-all").await;
    let mut response =
        Json(json!({"success":true,"ended":ended.len(),"current_session_ended":current_ended}))
            .into_response();
    if current_ended {
        response.headers_mut().insert(
            header::SET_COOKIE,
            HeaderValue::from_static("viewer_auth=; Max-Age=0; Path=/; SameSite=lax"),
        );
        response
            .headers_mut()
            .insert("clear-site-data", HeaderValue::from_static("\"cache\""));
    }
    Ok(response)
}

/// Each attempt fails only when a share login commits inside it.
const END_ALL_ATTEMPTS: usize = 8;
