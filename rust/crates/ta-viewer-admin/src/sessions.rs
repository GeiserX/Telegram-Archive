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
            .map(|live| live.matching(target).into_iter().collect())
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
                ended.entry(key).or_insert(username);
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
    let (deleted, purged, kept): (Vec<(String, String)>, HashSet<String>, bool) =
        with_pool!(admin.db, pool, {
            let mut tx = pool.begin().await?;
            let deleted: Vec<(String, String, String, Option<i32>)> = sqlx::query_as(
                "DELETE FROM viewer_sessions
                WHERE $1 IS NULL OR token <> $1 OR username <> $2
                RETURNING token, username, role, source_token_id",
            )
            .bind(candidate)
            .bind(&admin.username)
            .fetch_all(&mut *tx)
            .await?;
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
                        .bind(key)
                        .bind(&admin.username)
                        .fetch_one(&mut *tx)
                        .await?
                }
                None => false,
            };
            let mut owners: HashSet<String> = ended.values().cloned().collect();
            for (_, name, role, source_id) in &deleted {
                if role == "token" {
                    if let Some(id) = source_id {
                        let current: Option<String> = sqlx::query_scalar(concat!(
                            "SELECT ",
                            ta_db::share_name!(),
                            " FROM viewer_tokens WHERE id = $1"
                        ))
                        .bind(*id)
                        .fetch_optional(&mut *tx)
                        .await?;
                        owners.extend(current);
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
            let deleted = deleted
                .into_iter()
                .map(|(token, name, _, _)| (token, name))
                .collect();
            (deleted, owners, kept)
        });
    ended.extend(deleted);
    let ended = admin.end_cached(target, ended);
    // A session that lived only in memory and began after the snapshot was
    // ended too, but its owner's channels were not in the transaction.
    // Remove them now; an error here still reports the failure.
    let late: Vec<&str> = ended
        .values()
        .filter(|name| !purged.contains(*name))
        .map(String::as_str)
        .collect();
    if !late.is_empty() {
        with_pool!(admin.db, pool, {
            let mut tx = pool.begin().await?;
            ta_db::purge_channels_many(&mut *tx, late).await?;
            tx.commit().await?;
        });
    }
    let current_ended = caller.is_some_and(|key| ended.get(key) == Some(&admin.username));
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
