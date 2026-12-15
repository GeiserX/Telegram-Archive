use std::collections::HashMap;

use axum::{Json, body::Bytes, extract::Path, http::StatusCode};
use chrono::{DateTime, NaiveDate, NaiveDateTime, SubsecRound};
use serde_json::{Value, json};
use ta_db::Database;

use crate::{Admin, Error, Result, Revocation, bad, grants, integer, now, timestamp};

#[derive(sqlx::FromRow)]
struct Token {
    id: i32,
    label: Option<String>,
    created_by: String,
    allowed_accounts: Option<String>,
    allowed_chat_refs: Option<String>,
    is_revoked: i32,
    no_download: i32,
    expires_at: Option<NaiveDateTime>,
    last_used_at: Option<NaiveDateTime>,
    use_count: i32,
    created_at: NaiveDateTime,
}

pub async fn list(admin: Admin) -> Result {
    let rows = with_pool!(
        admin.db,
        pool,
        sqlx::query_as::<_, Token>(
            "SELECT id, label, created_by, allowed_accounts, allowed_chat_refs, is_revoked,
            no_download, expires_at, last_used_at, use_count, created_at
            FROM viewer_tokens ORDER BY created_at DESC, id DESC"
        )
        .fetch_all(pool)
        .await?
    );
    let tokens: Vec<_> = rows.into_iter().map(|t| {
        let scope = grants::read(&t.allowed_accounts, &t.allowed_chat_refs);
        json!({"id":t.id, "label":t.label, "created_by":t.created_by,
            "allowed_accounts":scope.allowed_accounts(), "allowed_chat_refs":scope.allowed_chat_refs(),
            "is_revoked":t.is_revoked,"no_download":t.no_download,
            "expires_at":t.expires_at.map(timestamp),"last_used_at":t.last_used_at.map(timestamp),
            "use_count":t.use_count,"created_at":timestamp(t.created_at)})
    }).collect();
    Ok(Json(json!({"tokens":tokens})))
}

fn label(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn expiry(v: &Value) -> Result<Option<NaiveDateTime>> {
    if !grants::truthy(v) {
        return Ok(None);
    }
    let raw = v
        .as_str()
        .unwrap_or_default()
        .replace(' ', "T")
        .replace('Z', "+00:00");
    let instant = DateTime::parse_from_rfc3339(&raw)
        .map(|d| d.naive_utc())
        .or_else(|_| DateTime::parse_from_str(&raw, "%FT%R%:z").map(|d| d.naive_utc()))
        .or_else(|_| NaiveDateTime::parse_from_str(&raw, "%FT%T%.f"))
        .or_else(|_| NaiveDateTime::parse_from_str(&raw, "%FT%R"))
        .or_else(|_| NaiveDate::parse_from_str(&raw, "%F").map(|d| d.into()))
        .map_err(|_| bad("Invalid expires_at format. Use ISO 8601."))?;
    Ok(Some(instant.trunc_subsecs(6)))
}

fn required_refs(v: &Value, msg: &str) -> Result<String> {
    if v.as_array().is_none_or(Vec::is_empty) {
        return Err(bad(msg));
    }
    grants::refs(v)?.ok_or_else(|| bad(msg))
}

pub async fn create(admin: Admin, body: Bytes) -> Result {
    let data = grants::payload(&body)?;
    let label = label(&data["label"]);
    let no_download = grants::flag(&data["no_download"]);
    let expires_at = expiry(&data["expires_at"])?;
    let refs = required_refs(
        &data["allowed_chat_refs"],
        "allowed_chat_refs is required (list of chat refs)",
    )?;
    let secret = hex::encode(grants::random_bytes()?);
    let (digest, salt) = grants::hash(secret.clone(), true).await?;
    let created_at = now();
    // The link and its audit row commit together. A failed audit write
    // leaves no live link that nobody holds the secret for.
    let id: i32 = with_pool!(admin.db, pool, {
        let mut tx = pool.begin().await?;
        let id: i32 = sqlx::query_scalar(
            "INSERT INTO viewer_tokens (label, token_hash, token_salt, created_by, allowed_chat_ids,
              allowed_chat_refs, no_download, expires_at, created_at)
              VALUES ($1, $2, $3, $4, '[]', $5, $6, $7, $8) RETURNING id",
        )
        .bind(label)
        .bind(digest)
        .bind(salt)
        .bind(&admin.username)
        .bind(&refs)
        .bind(no_download)
        .bind(expires_at.map(ta_db::Stamp))
        .bind(ta_db::Stamp(created_at))
        .fetch_one(&mut *tx)
        .await?;
        // The link claims its name: channels left under it must not reach
        // the new link.
        if let Some(name) = ta_db::share_link_name(&mut *tx, id.into()).await? {
            ta_db::purge_channels(&mut *tx, &name).await?;
        }
        audit!(admin, &format!("token_created:{id}"), "/api/admin/tokens")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        id
    });
    let scope = grants::read(&None, &Some(refs));
    Ok(Json(
        json!({"id":id, "label":label, "token":secret, "allowed_chat_refs":scope.allowed_chat_refs(),
        "no_download":no_download,"expires_at":expires_at.map(timestamp),"created_at":timestamp(created_at)}),
    ))
}

fn missing() -> Error {
    Error(StatusCode::NOT_FOUND, json!("Token not found"))
}

const DELETE_SESSIONS: &str =
    "DELETE FROM viewer_sessions WHERE source_token_id = $1 RETURNING token, username";

pub async fn update(admin: Admin, Path(raw): Path<String>, body: Bytes) -> Result {
    let id = integer(&raw, "path", "token_id")?;
    let data = grants::payload(&body)?;
    let new_label = data.get("label").map(label);
    let refs = data
        .get("allowed_chat_refs")
        .map(|v| required_refs(v, "allowed_chat_refs must be a non-empty list"))
        .transpose()?;
    let revoked = data.get("is_revoked").map(grants::flag);
    let no_download = data.get("no_download").map(grants::flag);
    let invalidate = refs.is_some() || revoked.is_some() || no_download.is_some();
    if !invalidate && new_label.is_none() {
        return Err(bad("No fields to update"));
    }
    let target = Revocation::SourceToken(id);
    let cached = if invalidate {
        admin.cached(target)
    } else {
        HashMap::new()
    };
    let (token, ended) = with_pool!(admin.db, pool, {
        let mut tx = pool.begin().await?;
        let before = ta_db::share_link_name(&mut *tx, id).await?;
        let token = sqlx::query_as::<_, Token>(
            "UPDATE viewer_tokens SET
            label = CASE WHEN $1 THEN $2 ELSE label END,
            allowed_chat_refs = COALESCE($3, allowed_chat_refs),
            allowed_chat_ids = CASE WHEN $3 IS NULL THEN allowed_chat_ids ELSE '[]' END,
            is_revoked = COALESCE($4, is_revoked), no_download = COALESCE($5, no_download)
            WHERE id = $6 RETURNING id, label, created_by, allowed_accounts, allowed_chat_refs,
            is_revoked, no_download, expires_at, last_used_at, use_count, created_at",
        )
        .bind(new_label.is_some())
        .bind(new_label.flatten())
        .bind(refs)
        .bind(revoked)
        .bind(no_download)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(missing)?;
        let after = ta_db::share_link_name(&mut *tx, id).await?;
        let ended: Vec<(String, String)> = if invalidate {
            sqlx::query_as(DELETE_SESSIONS)
                .bind(id)
                .fetch_all(&mut *tx)
                .await?
        } else {
            Vec::new()
        };
        // Every link with the same label mints the same name, so a change
        // of access ends every channel with the link's name, the siblings'
        // too. A rename ends the old name's channels: a later link with the
        // old label would own them. Ended sessions may carry an older name
        // still, from before an earlier rename. A rename claims the new
        // name too, so channels left under it go as well.
        let mut names: Vec<&str> = ended.iter().map(|(_, name)| name.as_str()).collect();
        names.extend(cached.values().map(String::as_str));
        if invalidate || before != after {
            names.extend(before.as_deref());
        }
        if before != after {
            names.extend(after.as_deref());
        }
        ta_db::purge_channels_many(&mut *tx, names).await?;
        tx.commit().await?;
        (token, ended)
    });
    if invalidate {
        admin.end_cached(target, ended.into_iter().chain(cached).collect());
    }
    admin
        .record(
            &format!("token_updated:{id}"),
            &format!("/api/admin/tokens/{id}"),
        )
        .await?;
    let scope = grants::read(&token.allowed_accounts, &token.allowed_chat_refs);
    Ok(Json(
        json!({"id":id,"label":token.label,"allowed_chat_refs":scope.allowed_chat_refs(),
        "is_revoked":token.is_revoked,"no_download":token.no_download,"expires_at":token.expires_at.map(timestamp)}),
    ))
}

pub async fn delete(admin: Admin, Path(raw): Path<String>) -> Result {
    let id = integer(&raw, "path", "token_id")?;
    let target = Revocation::SourceToken(id);
    let cached = admin.cached(target);
    let (deleted, ended) = with_pool!(admin.db, pool, {
        let mut tx = pool.begin().await?;
        let before = ta_db::share_link_name(&mut *tx, id).await?;
        let ended: Vec<(String, String)> = sqlx::query_as(DELETE_SESSIONS)
            .bind(id)
            .fetch_all(&mut *tx)
            .await?;
        let deleted = sqlx::query("DELETE FROM viewer_tokens WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        let mut names: Vec<&str> = ended.iter().map(|(_, name)| name.as_str()).collect();
        names.extend(cached.values().map(String::as_str));
        names.extend(before.as_deref());
        ta_db::purge_channels_many(&mut *tx, names).await?;
        tx.commit().await?;
        (deleted, ended)
    });
    admin.end_cached(target, ended.into_iter().chain(cached).collect());
    if deleted == 0 {
        return Err(missing());
    }
    admin
        .record(
            &format!("token_deleted:{id}"),
            &format!("/api/admin/tokens/{id}"),
        )
        .await?;
    Ok(Json(json!({"success":true})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_accepts_date_naive_and_offset_inputs_as_utc() {
        for (raw, expected) in [
            ("2030-04-02", "2030-04-02T00:00:00"),
            ("2030-04-02 10:20", "2030-04-02T10:20:00"),
            ("2030-04-02T10:20Z", "2030-04-02T10:20:00"),
            ("2030-04-02T10:20:00.1234567Z", "2030-04-02T10:20:00.123456"),
            ("2030-04-02T23:20:00-02:30", "2030-04-03T01:50:00"),
        ] {
            let actual = expiry(&json!(raw)).ok().flatten().map(timestamp);
            assert_eq!(actual.as_deref(), Some(expected), "{raw}");
        }
    }
}
