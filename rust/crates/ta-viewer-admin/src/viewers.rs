use std::collections::HashMap;

use axum::{Json, body::Bytes, extract::Path, http::StatusCode};
use chrono::NaiveDateTime;
use serde_json::{Value, json};
use ta_db::Database;

use crate::{Admin, Error, Result, Revocation, bad, grants, integer, now, timestamp};

#[derive(sqlx::FromRow)]
struct Viewer {
    id: i32,
    username: String,
    allowed_accounts: Option<String>,
    allowed_chat_refs: Option<String>,
    is_active: i32,
    no_download: i32,
    created_by: Option<String>,
    created_at: NaiveDateTime,
    updated_at: NaiveDateTime,
}

impl Viewer {
    fn response(&self) -> Value {
        let scope = grants::read(&self.allowed_accounts, &self.allowed_chat_refs);
        json!({"id":self.id, "username":self.username, "allowed_accounts":scope.allowed_accounts(),
            "allowed_chat_refs":scope.allowed_chat_refs(), "is_active":self.is_active})
    }
}

pub async fn list(admin: Admin) -> Result {
    let rows = with_pool!(
        admin.db,
        pool,
        sqlx::query_as::<_, Viewer>(
            "SELECT id, username, allowed_accounts, allowed_chat_refs, is_active,
         no_download, created_by, created_at, updated_at FROM viewer_accounts
         ORDER BY created_at DESC, id DESC"
        )
        .fetch_all(pool)
        .await?
    );
    let viewers: Vec<_> = rows
        .iter()
        .map(|v| {
            let mut row = v.response();
            row["no_download"] = json!(v.no_download);
            row["created_by"] = json!(v.created_by);
            row["created_at"] = json!(timestamp(v.created_at));
            row["updated_at"] = json!(timestamp(v.updated_at));
            row
        })
        .collect();
    Ok(Json(json!({"viewers":viewers})))
}

fn password(value: &Value) -> Result<String> {
    let password = value.as_str().unwrap_or_default().trim();
    if password.chars().count() < 8 {
        return Err(bad("Password must be at least 8 characters"));
    }
    Ok(password.to_owned())
}

fn missing() -> Error {
    Error::new(StatusCode::NOT_FOUND, json!("Viewer not found"))
}

pub async fn create(admin: Admin, body: Bytes) -> Result {
    let data = grants::payload(&body)?;
    let username = data["username"].as_str().unwrap_or_default().trim();
    if username.chars().count() < 3 {
        return Err(bad("Username must be at least 3 characters"));
    }
    let pwd = password(&data["password"])?;
    let master = ta_config::environment::var("VIEWER_USERNAME").unwrap_or_default();
    if username.to_lowercase() == master.trim().to_lowercase()
        && ta_config::environment::var("VIEWER_PASSWORD").is_ok_and(|s| !s.trim().is_empty())
    {
        return Err(Error::new(
            StatusCode::CONFLICT,
            json!("Username conflicts with master account"),
        ));
    }
    let duplicate = || Error::new(StatusCode::CONFLICT, json!("Username already exists"));
    let exists: bool = with_pool!(
        admin.db,
        pool,
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM viewer_accounts WHERE username = $1)")
            .bind(username)
            .fetch_one(pool)
            .await?
    );
    if exists {
        return Err(duplicate());
    }

    let accounts = grants::accounts(&data["allowed_accounts"])?;
    let refs = grants::refs(&data["allowed_chat_refs"])?;
    let legacy = (accounts.is_some() || refs.is_some()).then_some("[]");
    let active = data.get("is_active").map_or(1, grants::flag);
    let no_download = grants::flag(&data["no_download"]);
    let (digest, salt) = grants::hash(pwd, false).await?;
    // The account claims its name, so channels left under it, by a
    // configured principal removed at a restart for one, go in the same
    // transaction: they never reach the new account.
    let id: i32 = with_pool!(admin.db, pool, {
        let mut tx = pool.begin().await?;
        let id: i32 = sqlx::query_scalar(
            "INSERT INTO viewer_accounts (username, password_hash, salt,
            allowed_chat_ids, allowed_accounts, allowed_chat_refs, is_active, no_download,
            created_by, created_at, updated_at) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$10)
            ON CONFLICT(username) DO NOTHING RETURNING id",
        )
        .bind(username)
        .bind(digest)
        .bind(salt)
        .bind(legacy)
        .bind(&accounts)
        .bind(&refs)
        .bind(active)
        .bind(no_download)
        .bind(&admin.username)
        .bind(ta_db::Stamp(now()))
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(duplicate)?;
        if active != 0 {
            ta_db::purge_channels(&mut *tx, username).await?;
        }
        tx.commit().await?;
        id
    });
    admin.record("viewer_created", "/api/admin/viewers").await?;
    let scope = grants::read(&accounts, &refs);
    Ok(Json(
        json!({"id":id, "username":username, "allowed_accounts":scope.allowed_accounts(),
        "allowed_chat_refs":scope.allowed_chat_refs(), "is_active":active, "no_download":no_download}),
    ))
}

pub async fn update(admin: Admin, Path(raw): Path<String>, body: Bytes) -> Result {
    let id = integer(&raw, "path", "viewer_id")?;
    let data = grants::payload(&body)?;
    let exists: bool = with_pool!(
        admin.db,
        pool,
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM viewer_accounts WHERE id = $1)")
            .bind(id)
            .fetch_one(pool)
            .await?
    );
    if !exists {
        return Err(missing());
    }
    let change_password = grants::truthy(&data["password"]);
    let accounts = data
        .get("allowed_accounts")
        .map(grants::accounts)
        .transpose()?;
    let refs = data
        .get("allowed_chat_refs")
        .map(grants::refs)
        .transpose()?;
    let active = data.get("is_active").map(grants::flag);
    let no_download = data.get("no_download").map(grants::flag);
    if !change_password
        && accounts.is_none()
        && refs.is_none()
        && active.is_none()
        && no_download.is_none()
    {
        return Err(bad("No fields to update"));
    }
    let (digest, salt) = if change_password {
        let (digest, salt) = grants::hash(password(&data["password"])?, false).await?;
        (Some(digest), Some(salt))
    } else {
        (None, None)
    };
    let viewer = with_pool!(admin.db, pool, {
        let mut tx = pool.begin().await?;
        // NULL clears a grant. Compute the rollback marker from both final
        // columns in this statement, including any concurrent partial edit.
        let row = sqlx::query_as::<_, Viewer>(
            "UPDATE viewer_accounts SET
            password_hash = COALESCE($1, password_hash), salt = COALESCE($2, salt),
            allowed_accounts = CASE WHEN $3 THEN $4 ELSE allowed_accounts END,
            allowed_chat_refs = CASE WHEN $5 THEN $6 ELSE allowed_chat_refs END,
            allowed_chat_ids = CASE
                WHEN NOT ($3 OR $5) THEN allowed_chat_ids
                WHEN (CASE WHEN $3 THEN $4 ELSE allowed_accounts END) IS NOT NULL
                  OR (CASE WHEN $5 THEN $6 ELSE allowed_chat_refs END) IS NOT NULL THEN '[]'
                ELSE NULL END,
            is_active = COALESCE($7, is_active), no_download = COALESCE($8, no_download),
            updated_at = $9 WHERE id = $10 RETURNING id, username, allowed_accounts,
            allowed_chat_refs, is_active, no_download, created_by, created_at, updated_at",
        )
        .bind(digest)
        .bind(salt)
        .bind(accounts.is_some())
        .bind(accounts.flatten())
        .bind(refs.is_some())
        .bind(refs.flatten())
        .bind(active)
        .bind(no_download)
        .bind(ta_db::Stamp(now()))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(missing)?;
        // Sessions and push channels end with the account change, or neither
        // does: a password reset must not leave an old device armed.
        sqlx::query("DELETE FROM viewer_sessions WHERE username = $1")
            .bind(&row.username)
            .execute(&mut *tx)
            .await?;
        ta_db::purge_channels(&mut *tx, &row.username).await?;
        tx.commit().await?;
        row
    });
    admin.end_cached(Revocation::Username(&viewer.username), HashMap::new());
    admin
        .record(
            &format!("viewer_updated:{}", viewer.username),
            &format!("/api/admin/viewers/{id}"),
        )
        .await?;
    Ok(Json(viewer.response()))
}

pub async fn delete(admin: Admin, Path(raw): Path<String>) -> Result {
    let id = integer(&raw, "path", "viewer_id")?;
    let username: String = with_pool!(admin.db, pool, {
        let mut tx = pool.begin().await?;
        let name: String =
            sqlx::query_scalar("DELETE FROM viewer_accounts WHERE id = $1 RETURNING username")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(missing)?;
        // A recreated account with the same name must not inherit channels.
        sqlx::query("DELETE FROM viewer_sessions WHERE username = $1")
            .bind(&name)
            .execute(&mut *tx)
            .await?;
        ta_db::purge_channels(&mut *tx, &name).await?;
        tx.commit().await?;
        name
    });
    admin.end_cached(Revocation::Username(&username), HashMap::new());
    admin
        .record(
            &format!("viewer_deleted:{username}"),
            &format!("/api/admin/viewers/{id}"),
        )
        .await?;
    Ok(Json(json!({"success":true})))
}
