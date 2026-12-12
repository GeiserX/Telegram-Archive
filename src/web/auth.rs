//! Viewer authentication: extractors, login, logout and share tokens.

use axum::extract::{FromRequestParts, Json, State};
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::http::request::Parts;
use axum::http::{Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use super::state::{self, AppState, UserContext};
use crate::db::Bind;
use crate::error::{Error, Result};

pub struct AuthUser(pub UserContext);

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = Error;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Error> {
        resolve_user(parts, state).await.map(AuthUser)
    }
}

pub struct MasterUser(pub UserContext);

impl FromRequestParts<AppState> for MasterUser {
    type Rejection = Error;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Error> {
        let user = resolve_user(parts, state).await?;
        if !user.is_master() {
            return Err(Error::Forbidden);
        }
        if parts
            .headers
            .get("x-viewer-only")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
        {
            return Err(Error::Forbidden);
        }
        Ok(MasterUser(user))
    }
}

/// Optional auth for routes that render a signed-out page.
pub struct MaybeUser(pub Option<UserContext>);

impl FromRequestParts<AppState> for MaybeUser {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> std::result::Result<Self, Self::Rejection> {
        Ok(MaybeUser(resolve_user(parts, state).await.ok()))
    }
}

pub async fn resolve_user(parts: &Parts, state: &AppState) -> Result<UserContext> {
    if let Some(header_name) = state.proxy_header() {
        if let Some(value) = parts
            .headers
            .get(header_name.as_str())
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            return resolve_proxy_user(state, value).await;
        }
    }

    if !state.auth_enabled() {
        if state.anonymous_allowed() {
            return Ok(UserContext::anonymous());
        }
        return Err(Error::Unauthorized);
    }

    let cookie =
        state::cookie_value(&parts.headers, state::AUTH_COOKIE).ok_or(Error::Unauthorized)?;
    let session = state
        .resolve_session(&cookie)
        .await
        .ok_or(Error::Unauthorized)?;
    let now = chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0;
    if now - session.created_at > state.cfg.auth_session_days as f64 * 86400.0 {
        state.delete_session(&cookie).await;
        return Err(Error::Unauthorized);
    }
    Ok(UserContext {
        username: session.username,
        role: session.role,
        allowed_accounts: session.allowed_accounts,
        allowed_chat_refs: session.allowed_chat_refs,
        no_download: session.no_download,
    })
}

async fn resolve_proxy_user(state: &AppState, username: &str) -> Result<UserContext> {
    let admin_users: std::collections::HashSet<String> = std::env::var("AUTH_PROXY_ADMIN_USERS")
        .unwrap_or_default()
        .split(',')
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .collect();
    if admin_users.contains(username) {
        return Ok(UserContext::master(username));
    }
    if let Some(row) = state
        .db
        .fetch_one(
            "SELECT * FROM viewer_accounts WHERE username = ? LIMIT 1",
            &[Bind::text(username)],
        )
        .await?
    {
        if crate::db::json_bool(&row, "is_active") {
            let (accounts, refs) = grants_from_row(&row);
            return Ok(UserContext {
                username: username.to_string(),
                role: "viewer".into(),
                allowed_accounts: accounts,
                allowed_chat_refs: refs,
                no_download: crate::db::json_bool(&row, "no_download"),
            });
        }
        return Err(Error::Forbidden);
    }

    let default_all = std::env::var("AUTH_PROXY_DEFAULT_ACCESS")
        .map(|v| v.eq_ignore_ascii_case("all"))
        .unwrap_or(false);
    let refs = if default_all {
        None
    } else {
        Some(Default::default())
    };
    state
        .db
        .execute(
            "INSERT INTO viewer_accounts (username, password_hash, salt, allowed_chat_ids, allowed_chat_refs, is_active, created_by, created_at, updated_at)
             VALUES (?, '', 'proxy-auth', ?, ?, 1, 'proxy-auth', ?, ?)",
            &[
                Bind::text(username),
                if default_all { Bind::NullText } else { Bind::text("[]") },
                if default_all { Bind::NullText } else { Bind::text("[]") },
                Bind::Date(crate::util::now_naive()),
                Bind::Date(crate::util::now_naive()),
            ],
        )
        .await?;
    Ok(UserContext {
        username: username.to_string(),
        role: "viewer".into(),
        allowed_accounts: None,
        allowed_chat_refs: refs,
        no_download: false,
    })
}

pub(crate) use super::state::grants_from_row;

fn cookie_header(token: &str, max_age: i64, secure: bool) -> HeaderValue {
    let mut value = format!(
        "{}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}",
        state::AUTH_COOKIE,
        token
    );
    if secure {
        value.push_str("; Secure");
    }
    HeaderValue::from_str(&value).unwrap_or_else(|_| HeaderValue::from_static(""))
}

fn clear_cookie() -> HeaderValue {
    HeaderValue::from_static("viewer_auth=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0")
}

fn client_ip(headers: &HeaderMap) -> String {
    state::client_ip(headers)
}

fn user_agent(headers: &HeaderMap) -> String {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .chars()
        .take(500)
        .collect()
}

pub async fn check(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(header_name) = state.proxy_header() {
        if let Some(proxy_user) = headers
            .get(header_name.as_str())
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            match resolve_proxy_user(&state, proxy_user).await {
                Ok(user) => {
                    return axum::Json(json!({
                        "authenticated": true,
                        "auth_required": true,
                        "role": user.role,
                        "username": user.username,
                        "no_download": user.no_download,
                        "proxy_auth": true,
                    }))
                    .into_response();
                }
                Err(_) => {
                    return axum::Json(json!({"authenticated": false, "auth_required": true}))
                        .into_response();
                }
            }
        }
    }

    if !state.auth_enabled() {
        if state.anonymous_allowed() {
            return axum::Json(json!({
                "authenticated": true,
                "auth_required": false,
                "role": "viewer",
                "username": "anonymous",
                "no_download": false,
            }))
            .into_response();
        }
        return axum::Json(json!({
            "authenticated": false,
            "auth_required": true,
            "setup_required": true,
        }))
        .into_response();
    }

    let signed_out = json!({
        "authenticated": false,
        "auth_required": true,
        "oidc_enabled": state.cfg.oidc_enabled(),
    });
    let Some(cookie) = state::cookie_value(&headers, state::AUTH_COOKIE) else {
        return axum::Json(signed_out).into_response();
    };
    let Some(session) = state.resolve_session(&cookie).await else {
        return axum::Json(signed_out).into_response();
    };
    let now = chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0;
    if now - session.created_at > state.cfg.auth_session_days as f64 * 86400.0 {
        state.delete_session(&cookie).await;
        return axum::Json(signed_out).into_response();
    }
    axum::Json(json!({
        "authenticated": true,
        "auth_required": true,
        "role": session.role,
        "username": session.username,
        "no_download": session.no_download,
    }))
    .into_response()
}

pub async fn login(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !state.auth_enabled() {
        if state.anonymous_allowed() {
            return axum::Json(
                json!({"success": true, "message": "Auth disabled by explicit opt-in"}),
            )
            .into_response();
        }
        return super::json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Viewer authentication is not configured",
        );
    }

    let ip = client_ip(&headers);
    if !state.check_rate_limit(&ip).await {
        return super::json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many login attempts. Try again later.",
        );
    }
    let username = body
        .get("username")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let password = body
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if username.is_empty() || password.is_empty() {
        return super::json_error(StatusCode::BAD_REQUEST, "Username and password required");
    }
    state.record_login_attempt(&ip).await;
    let ua = user_agent(&headers);

    // 1. Database viewer accounts.
    if let Ok(Some(viewer)) = state
        .db
        .fetch_one(
            "SELECT * FROM viewer_accounts WHERE username = ? LIMIT 1",
            &[Bind::text(&username)],
        )
        .await
    {
        if crate::db::json_bool(&viewer, "is_active") {
            let salt = viewer.get("salt").and_then(Value::as_str).unwrap_or("");
            let expected = viewer
                .get("password_hash")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !expected.is_empty()
                && crate::util::constant_time_eq(
                    &crate::util::pbkdf2_password(&password, salt, 600_000),
                    expected,
                )
            {
                let (accounts, refs) = grants_from_row(&viewer);
                let no_download = crate::db::json_bool(&viewer, "no_download");
                let token = match state
                    .create_session(&username, "viewer", accounts, refs, no_download, None)
                    .await
                {
                    Ok(token) => token,
                    Err(error) => return error.into_response(),
                };
                state
                    .audit(
                        &username,
                        "viewer",
                        "login_success",
                        "/api/login",
                        Some(&ip),
                        Some(&ua),
                    )
                    .await;
                let mut response = axum::Json(json!({
                    "success": true,
                    "role": "viewer",
                    "username": username,
                }))
                .into_response();
                response.headers_mut().append(
                    header::SET_COOKIE,
                    cookie_header(
                        &token,
                        state.cfg.auth_session_days * 86400,
                        state::secure_cookies(&headers),
                    ),
                );
                return response;
            }
        }
    }

    // 2. Environment master.
    let viewer_only = headers
        .get("x-viewer-only")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    if !viewer_only
        && crate::util::constant_time_eq(&username, &state.cfg.viewer_username)
        && crate::util::constant_time_eq(&password, &state.cfg.viewer_password)
    {
        let token = match state
            .create_session(&username, "master", None, None, false, None)
            .await
        {
            Ok(token) => token,
            Err(error) => return error.into_response(),
        };
        state
            .audit(
                &username,
                "master",
                "login_success",
                "/api/login",
                Some(&ip),
                Some(&ua),
            )
            .await;
        let mut response = axum::Json(json!({
            "success": true,
            "role": "master",
            "username": username,
        }))
        .into_response();
        response.headers_mut().append(
            header::SET_COOKIE,
            cookie_header(
                &token,
                state.cfg.auth_session_days * 86400,
                state::secure_cookies(&headers),
            ),
        );
        return response;
    }

    if crate::util::env_bool("TRUST_PROXY_HEADERS", false) && state.proxy_header().is_none() {
        // A viewer-only header never mints a master session; nothing else to do.
    }
    state
        .audit(
            if username.is_empty() {
                "(empty)"
            } else {
                &username
            },
            "unknown",
            "login_failed",
            "/api/login",
            Some(&ip),
            Some(&ua),
        )
        .await;
    super::json_error(StatusCode::UNAUTHORIZED, "Invalid credentials")
}

/// Python's `_purge_push_subscriptions`: best-effort deletion of every push
/// channel the user owns. A push subscription outlives the session that made
/// it, so logging out must end the delivery channel too, not just the cookie.
pub(crate) async fn purge_push_subscriptions(db: &crate::db::Database, username: &str) {
    let _ = db
        .execute(
            "DELETE FROM push_subscriptions WHERE username = ?",
            &[Bind::text(username)],
        )
        .await;
}

pub async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(cookie) = state::cookie_value(&headers, state::AUTH_COOKIE) {
        // Python falls back to the session row when the in-process cache has
        // already forgotten the cookie, so the username is still available to
        // purge that user's push channels.
        let mut session = state.sessions.read().await.get(&cookie).cloned();
        if session.is_none() {
            session = state
                .db
                .fetch_one(
                    "SELECT * FROM viewer_sessions WHERE token = ?",
                    &[Bind::text(&cookie)],
                )
                .await
                .ok()
                .flatten()
                .map(|row| state::session_from_db(&row));
        }
        if let Some(session) = &session {
            state
                .audit(
                    &session.username,
                    &session.role,
                    "logout",
                    "/api/logout",
                    Some(&client_ip(&headers)),
                    None,
                )
                .await;
        }
        // Only this browser's session ends. The user's other sessions stay
        // live; the push channel is purged per username, exactly as Python's
        // logout does (the server cannot tell which endpoint belongs to which
        // browser).
        state.delete_session(&cookie).await;
        if let Some(session) = session {
            purge_push_subscriptions(&state.db, &session.username).await;
        }
    }
    let mut response = axum::Json(json!({"success": true})).into_response();
    response
        .headers_mut()
        .append(header::SET_COOKIE, clear_cookie());
    response
}

pub async fn auth_token(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let ip = client_ip(&headers);
    if !state.check_rate_limit(&ip).await {
        return super::json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many attempts. Try again later.",
        );
    }
    let plaintext = body
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if plaintext.is_empty() {
        return super::json_error(StatusCode::BAD_REQUEST, "Token required");
    }
    state.record_login_attempt(&ip).await;

    let Ok(rows) = state
        .db
        .fetch_all("SELECT * FROM viewer_tokens WHERE is_revoked = 0", &[])
        .await
    else {
        return super::json_error(StatusCode::INTERNAL_SERVER_ERROR, "Database not available");
    };

    let now = crate::util::now_naive();
    let candidates: std::sync::Arc<Vec<Value>> = std::sync::Arc::new(
        rows.into_iter()
            .filter(|row| {
                row.get("expires_at")
                    .and_then(Value::as_str)
                    .and_then(crate::util::parse_naive)
                    .map(|expires| expires >= now)
                    .unwrap_or(true)
            })
            .collect(),
    );
    let plaintext_for_scan = plaintext.clone();
    let candidates_for_scan = candidates.clone();
    let matched = tokio::task::spawn_blocking(move || {
        for (index, row) in candidates_for_scan.iter().enumerate() {
            let salt = row.get("token_salt").and_then(Value::as_str).unwrap_or("");
            let expected = row.get("token_hash").and_then(Value::as_str).unwrap_or("");
            if salt.is_empty() || expected.is_empty() {
                continue;
            }
            let derived = crate::util::pbkdf2_password_bytes(
                &plaintext_for_scan,
                &hex::decode(salt).unwrap_or_default(),
                600_000,
            );
            if crate::util::constant_time_eq(&derived, expected) {
                return Some(index);
            }
        }
        None
    })
    .await
    .ok()
    .flatten();

    let Some(index) = matched else {
        state
            .audit(
                "(token)",
                "token",
                "token_auth_failed",
                "/auth/token",
                Some(&ip),
                None,
            )
            .await;
        return super::json_error(StatusCode::UNAUTHORIZED, "Invalid or expired token");
    };
    let row = &candidates[index];
    let token_id = row.get("id").and_then(Value::as_i64).unwrap_or(0);
    let (accounts, refs) = grants_from_row(row);
    let no_download = crate::db::json_bool(row, "no_download");
    let label = row
        .get("label")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("token:{token_id}"));
    let username = format!("token:{label}");

    let token = match state
        .create_session(
            &username,
            "token",
            accounts,
            refs,
            no_download,
            Some(token_id),
        )
        .await
    {
        Ok(token) => token,
        Err(error) => return error.into_response(),
    };
    let _ = state
        .db
        .execute(
            "UPDATE viewer_tokens SET use_count = use_count + 1, last_used_at = ? WHERE id = ?",
            &[Bind::Date(crate::util::now_naive()), Bind::I64(token_id)],
        )
        .await;
    state
        .audit(
            &username,
            "token",
            "token_auth_success",
            "/auth/token",
            Some(&ip),
            None,
        )
        .await;

    let mut response = axum::Json(json!({
        "success": true,
        "role": "token",
        "username": username,
        "no_download": no_download,
    }))
    .into_response();
    response.headers_mut().append(
        header::SET_COOKIE,
        cookie_header(
            &token,
            state.cfg.auth_session_days * 86400,
            state::secure_cookies(&headers),
        ),
    );
    response
}

/// Middleware that closes websockets when a session is revoked.
pub async fn require_viewer_only_master(
    State(_state): State<AppState>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    if request
        .headers()
        .get("x-viewer-only")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return super::json_error(StatusCode::FORBIDDEN, "Admin access required");
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};

    use super::*;

    async fn logout_test_state() -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let db_path = dir.path().join("auth-test.db");
        std::fs::File::create(&db_path).expect("database file");
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!("sqlite://{}", db_path.display()))
            .await
            .expect("sqlite pool");
        for statement in [
            "CREATE TABLE viewer_sessions (
                token TEXT PRIMARY KEY,
                username TEXT NOT NULL,
                role TEXT NOT NULL,
                allowed_chat_ids TEXT,
                allowed_accounts TEXT,
                allowed_chat_refs TEXT,
                no_download INTEGER NOT NULL DEFAULT 0,
                source_token_id INTEGER,
                created_at REAL NOT NULL,
                last_accessed REAL NOT NULL
            )",
            "CREATE TABLE push_subscriptions (
                endpoint TEXT PRIMARY KEY,
                p256dh TEXT,
                auth TEXT,
                chat_id INTEGER,
                username TEXT,
                allowed_chat_ids TEXT,
                allowed_accounts TEXT,
                allowed_chat_refs TEXT,
                user_agent TEXT,
                created_at TEXT,
                last_used_at TEXT
            )",
            "CREATE TABLE viewer_audit_log (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                username TEXT,
                role TEXT,
                action TEXT,
                endpoint TEXT,
                ip_address TEXT,
                user_agent TEXT,
                created_at TEXT
            )",
        ] {
            sqlx::query(statement)
                .execute(&pool)
                .await
                .expect("schema statement");
        }
        let db = crate::db::Database {
            sqlite: Some(pool),
            postgres: None,
            backend: crate::db::Backend::Sqlite,
        };
        let cfg = crate::config::Config::from_env().expect("config");
        (AppState::new(cfg, db), dir)
    }

    #[tokio::test]
    async fn logout_purges_only_that_users_push_subscriptions() {
        let (state, _dir) = logout_test_state().await;
        let owner_token = state
            .create_session("logout-owner", "viewer", None, None, false, None)
            .await
            .expect("owner session");
        let other_owner_token = state
            .create_session("logout-owner", "viewer", None, None, false, None)
            .await
            .expect("second owner session");
        let bystander_token = state
            .create_session("logout-bystander", "viewer", None, None, false, None)
            .await
            .expect("bystander session");
        for (endpoint, username) in [
            ("https://push.example.com/logout-owner", "logout-owner"),
            ("https://push.example.com/bystander", "logout-bystander"),
        ] {
            state
                .db
                .execute(
                    "INSERT INTO push_subscriptions (endpoint, username) VALUES (?, ?)",
                    &[Bind::text(endpoint), Bind::text(username)],
                )
                .await
                .expect("push row");
        }
        // Force the handler down the database fallback Python uses when the
        // in-process session cache no longer holds the cookie.
        state.sessions.write().await.clear();

        let mut headers = HeaderMap::new();
        headers.insert(
            header::COOKIE,
            HeaderValue::from_str(&format!("{}={owner_token}", state::AUTH_COOKIE))
                .expect("cookie header"),
        );
        let response = logout(axum::extract::State(state.clone()), headers).await;
        assert_eq!(response.status(), StatusCode::OK);

        let push_rows = state
            .db
            .fetch_all(
                "SELECT endpoint FROM push_subscriptions ORDER BY endpoint",
                &[],
            )
            .await
            .expect("push rows");
        let endpoints: Vec<&str> = push_rows
            .iter()
            .filter_map(|row| row.get("endpoint").and_then(Value::as_str))
            .collect();
        assert_eq!(
            endpoints,
            vec!["https://push.example.com/bystander"],
            "logout must purge the owner's push channels and leave the bystander's"
        );

        let session_rows = state
            .db
            .fetch_all("SELECT token FROM viewer_sessions", &[])
            .await
            .expect("session rows");
        let tokens: Vec<&str> = session_rows
            .iter()
            .filter_map(|row| row.get("token").and_then(Value::as_str))
            .collect();
        assert!(
            !tokens.contains(&owner_token.as_str()),
            "the logged-out session must be deleted"
        );
        assert!(
            tokens.contains(&other_owner_token.as_str()),
            "the user's other sessions must stay live"
        );
        assert!(
            tokens.contains(&bystander_token.as_str()),
            "the bystander's session must stay live"
        );
    }
}
