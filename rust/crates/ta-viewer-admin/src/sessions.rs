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
    /// End matching cached sessions and remove the push channels of every
    /// owner that lost a session. A channel records only its owner name, so
    /// cleanup goes by name. The channels go first, in one transaction, and
    /// the cache only after that succeeds: on an error the cached sessions
    /// stay, so a retry finds their owners again.
    pub(super) async fn purge(
        &self,
        target: Revocation<'_>,
        mut ended: HashMap<String, String>,
    ) -> Result<HashMap<String, String>> {
        if let Some(live) = &self.live {
            for (key, username) in live.matching(target) {
                ended.entry(key).or_insert(username);
            }
        }
        self.delete_channels(target, ended.values()).await?;
        if let Some(live) = &self.live {
            // A session cached between the two calls still loses its channels.
            let mut late = Vec::new();
            for (key, username) in live.revoke(target) {
                if !ended.contains_key(&key) {
                    late.push(username.clone());
                }
                ended.entry(key).or_insert(username);
            }
            if !late.is_empty() {
                self.delete_channels(target, late.iter()).await?;
            }
        }
        Ok(ended)
    }

    async fn delete_channels(
        &self,
        target: Revocation<'_>,
        owners: impl Iterator<Item = &String>,
    ) -> Result<()> {
        let mut owners: HashSet<&str> = owners.map(String::as_str).collect();
        if let Revocation::Username(name) = target {
            owners.insert(name);
        }
        with_pool!(self.db, pool, {
            let mut tx = pool.begin().await?;
            for owner in owners {
                sqlx::query("DELETE FROM push_subscriptions WHERE username = $1")
                    .bind(owner)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
        });
        Ok(())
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
    let deleted: Vec<(String, String)> = with_pool!(admin.db, pool, {
        let mut tx = pool.begin().await?;
        let deleted: Vec<(String, String)> = sqlx::query_as(
            "DELETE FROM viewer_sessions
            WHERE $1 IS NULL OR token <> $1 OR username <> $2 RETURNING token, username",
        )
        .bind(candidate)
        .bind(&admin.username)
        .fetch_all(&mut *tx)
        .await?;
        for owner in deleted.iter().map(|(_, name)| name).collect::<HashSet<_>>() {
            sqlx::query("DELETE FROM push_subscriptions WHERE username = $1")
                .bind(owner)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        deleted
    });
    let target = Revocation::All {
        keep: candidate.map(|key| (key, admin.username.as_str())),
    };
    let ended = admin.purge(target, deleted.into_iter().collect()).await?;
    let current_ended = caller.is_some_and(|key| ended.get(key) == Some(&admin.username));
    let kept = if let Some(key) = candidate {
        admin
            .live
            .as_ref()
            .is_some_and(|live| live.contains(key, &admin.username))
            || with_pool!(
                admin.db,
                pool,
                sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM viewer_sessions
                WHERE token = $1 AND username = $2)"
                )
                .bind(key)
                .bind(&admin.username)
                .fetch_one(pool)
                .await
                .unwrap_or(false)
            )
    } else {
        false
    };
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
