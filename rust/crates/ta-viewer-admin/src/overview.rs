use std::collections::BTreeMap;

use axum::{
    Extension, Json,
    body::Bytes,
    extract::{Path, Query, State},
};
use chrono::NaiveDateTime;
use serde_json::{Value, json};
use ta_db::Database;
use ta_scope::Principal;

use crate::{Admin, Params, Result, bad, integer, now, object, timestamp};

#[derive(sqlx::FromRow)]
struct Chat {
    id: i64,
    account_id: i32,
    #[sqlx(rename = "ref")]
    chat_ref: String,
    #[sqlx(rename = "type")]
    kind: String,
    title: Option<String>,
    username: Option<String>,
    first_name: Option<String>,
    last_name: Option<String>,
    // Older archives predate migration 043.
    #[sqlx(default)]
    account_deleted_at: Option<NaiveDateTime>,
}

impl Chat {
    fn response(self) -> Value {
        let name = [self.first_name.as_deref(), self.last_name.as_deref()]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let title = [self.title.as_deref(), Some(&name), self.username.as_deref()]
            .into_iter()
            .flatten()
            .find(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| self.id.to_string());
        json!({"id":self.id, "account_id":self.account_id, "ref":self.chat_ref,
            "type":self.kind, "title":title, "username":self.username, "first_name":self.first_name,
            "last_name":self.last_name, "account_deleted_at":self.account_deleted_at.map(timestamp)})
    }
}

pub async fn chats(State(db): State<Database>, Extension(user): Extension<Principal>) -> Result {
    // The picker edits per-copy grants. Do not fold shared chats or apply
    // the operator's display preference to the admin grant editor.
    let accounts = user.scope.allowed_accounts().map(|a| json!(a).to_string());
    let refs = user.scope.allowed_chat_refs().map(|r| json!(r).to_string());
    macro_rules! picker {
        ($pool:expr, $filter:literal) => {
            sqlx::query_as::<_, Chat>(concat!(
                "SELECT c.* FROM chats c WHERE ", $filter, "
                 ORDER BY (SELECT MAX(m.date) FROM messages m
                     WHERE m.account_id = c.account_id AND m.chat_id = c.id) DESC NULLS LAST,
                     c.id DESC, c.account_id DESC"))
                .bind(accounts).bind(refs).fetch_all($pool).await?
        };
    }
    let rows = match db {
        Database::Sqlite(pool) => picker!(&pool,
            "($1 IS NULL OR c.account_id IN (SELECT value FROM json_each($1)))
             AND ($2 IS NULL OR c.ref IN (SELECT value FROM json_each($2)))"),
        Database::Postgres(pool) => picker!(&pool,
            "($1 IS NULL OR c.account_id IN (SELECT CAST(value AS BIGINT) FROM jsonb_array_elements_text(CAST($1 AS jsonb))))
             AND ($2 IS NULL OR c.ref IN (SELECT value FROM jsonb_array_elements_text(CAST($2 AS jsonb))))"),
    };
    Ok(Json(
        json!({"chats":rows.into_iter().map(Chat::response).collect::<Vec<_>>()}),
    ))
}

#[derive(sqlx::FromRow)]
struct Log {
    id: i32,
    username: String,
    role: String,
    action: String,
    endpoint: Option<String>,
    chat_id: Option<i64>,
    ip_address: Option<String>,
    user_agent: Option<String>,
    created_at: NaiveDateTime,
}

pub async fn audit(admin: Admin, Query(params): Query<Params>) -> Result {
    let limit = integer(
        params.get("limit").map_or("100", String::as_str),
        "query",
        "limit",
    )?;
    let offset = integer(
        params.get("offset").map_or("0", String::as_str),
        "query",
        "offset",
    )?;
    for (key, value, lower, upper) in [("limit", limit, 1, Some(500)), ("offset", offset, 0, None)]
    {
        let (kind, desc, constraint) = if value < lower {
            (
                "greater_than_equal",
                format!("greater than or equal to {lower}"),
                json!({"ge":lower}),
            )
        } else if let Some(max) = upper
            && value > max
        {
            (
                "less_than_equal",
                format!("less than or equal to {max}"),
                json!({"le":max}),
            )
        } else {
            continue;
        };
        return Err(crate::Error::new(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            json!([{
                "loc":["query",key],"type":kind,"msg":format!("Input should be {desc}"),
                "input":params.get(key),"ctx":constraint
            }]),
        ));
    }
    let username = params.get("username").filter(|s| !s.is_empty());
    let action = params.get("action").filter(|s| !s.is_empty());
    let logs = with_pool!(admin.db, pool, sqlx::query_as::<_, Log>(
        "SELECT id, username, role, action, endpoint, chat_id, ip_address, user_agent, created_at
         FROM viewer_audit_log WHERE ($1 IS NULL OR username = $1)
         AND ($2 IS NULL OR substr(action, 1, length($2)) = $2)
         ORDER BY created_at DESC, id DESC LIMIT $3 OFFSET $4")
        .bind(username).bind(action).bind(limit).bind(offset).fetch_all(pool).await?);
    let entries: Vec<_> = logs
        .into_iter()
        .map(|l| {
            json!({
                "id":l.id,"username":l.username,"role":l.role,"action":l.action,
                "endpoint":l.endpoint,"chat_id":l.chat_id,"ip_address":l.ip_address,
                "user_agent":l.user_agent,"created_at":timestamp(l.created_at)
            })
        })
        .collect();
    Ok(Json(json!({"logs":entries,"limit":limit,"offset":offset})))
}

pub async fn settings(admin: Admin) -> Result {
    let rows: Vec<(String, String)> = with_pool!(
        admin.db,
        pool,
        sqlx::query_as("SELECT key, value FROM app_settings")
            .fetch_all(pool)
            .await?
    );
    Ok(Json(
        json!({"settings":rows.into_iter().collect::<BTreeMap<_,_>>()}),
    ))
}

// The Python setting store uses str(value), including Python literals inside
// a list or object. Top-level strings pass through unquoted.
fn setting(value: &Value, nested: bool) -> String {
    match value {
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        Value::String(s) if nested => {
            let quote = if s.contains('\'') && !s.contains('"') {
                '"'
            } else {
                '\''
            };
            let escaped = s
                .replace('\\', "\\\\")
                .replace(quote, &format!("\\{quote}"))
                .replace('\n', "\\n")
                .replace('\r', "\\r")
                .replace('\t', "\\t");
            format!("{quote}{escaped}{quote}")
        }
        Value::String(s) => s.clone(),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(|v| setting(v, true))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(items) => format!(
            "{{{}}}",
            items
                .iter()
                .map(|(k, v)| format!("{}: {}", setting(&json!(k), true), setting(v, true)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Number(n) => n.to_string(),
    }
}

pub async fn set_setting(admin: Admin, Path(key): Path<String>, body: Bytes) -> Result {
    if !(1..=255).contains(&key.chars().count()) {
        return Err(bad("Invalid key"));
    }
    let data = object(&body)?;
    if data["value"].is_null() {
        return Err(bad("value is required"));
    }
    let value = setting(&data["value"], false);
    with_pool!(admin.db, pool, {
        sqlx::query(
            "INSERT INTO app_settings (key, value, updated_at)
            VALUES ($1, $2, $3) ON CONFLICT(key) DO UPDATE
            SET value = excluded.value, updated_at = excluded.updated_at",
        )
        .bind(&key)
        .bind(&value)
        .bind(ta_db::Stamp(now()))
        .execute(pool)
        .await?;
    });
    admin
        .record(
            &format!("setting_updated:{key}"),
            &format!("/api/admin/settings/{key}"),
        )
        .await?;
    Ok(Json(json!({"key":key, "value":value})))
}
