use crate::Shared;
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, header},
};
use serde_json::{Value, json};
use std::path::PathBuf;

pub(crate) struct Config {
    pub timezone: String,
    pub hour: u8,
    pub show_stats: bool,
    pub mode: String,
    pub enabled: bool,
    pub attempts: i64,
    pub storage: PathBuf,
    masters: Vec<String>,
    session_seconds: f64,
}

impl Config {
    pub fn load(get: impl Fn(&str) -> Option<String>) -> Self {
        let flag = |key, default| match get(key)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "true" | "yes" | "1" | "on" => true,
            "false" | "no" | "0" | "off" => false,
            _ => default,
        };
        let present = |key| get(key).is_some_and(|v| !v.trim().is_empty());
        let number = |key, default| {
            get(key)
                .and_then(|v| v.trim().parse::<i64>().ok())
                .unwrap_or(default)
        };
        let mut masters = Vec::new();
        if present("VIEWER_USERNAME") && present("VIEWER_PASSWORD") {
            masters.push(get("VIEWER_USERNAME").unwrap_or_default().trim().to_owned());
            if [
                "OIDC_ISSUER",
                "OIDC_CLIENT_ID",
                "OIDC_CLIENT_SECRET",
                "OIDC_REDIRECT_URI",
            ]
            .into_iter()
            .all(present)
            {
                masters.extend(
                    get("OIDC_ADMIN_USERS")
                        .unwrap_or_default()
                        .split(',')
                        .map(|s| s.trim().to_lowercase())
                        .filter(|s| !s.is_empty()),
                );
            }
        }
        let mode = match get("PUSH_NOTIFICATIONS")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "off" => "off",
            "full" => "full",
            _ => "basic",
        };
        let timezone = get("VIEWER_TIMEZONE").unwrap_or_else(|| "Europe/Madrid".into());
        let hour = number("STATS_CALCULATION_HOUR", 3);
        Self {
            // Jiff also accepts "utc", but calendar clients expect the IANA spelling.
            timezone: if timezone.eq_ignore_ascii_case("utc")
                || jiff::tz::TimeZone::get(&timezone).is_err()
            {
                "UTC".into()
            } else {
                timezone
            },
            hour: if (0..24).contains(&hour) {
                hour as u8
            } else {
                3
            },
            show_stats: flag("SHOW_STATS", true),
            mode: mode.into(),
            enabled: mode != "off" || flag("ENABLE_NOTIFICATIONS", false),
            attempts: number("MEDIA_MAX_DOWNLOAD_ATTEMPTS", 5),
            storage: get("BACKUP_PATH")
                .unwrap_or_else(|| "/data/backups".into())
                .into(),
            masters,
            session_seconds: number("AUTH_SESSION_DAYS", 30) as f64 * 86400.0,
        }
    }
}

// Proxy identity alone does not establish a viewer_auth cookie session.
// The session must still be valid the way the access middleware sees it:
// an active viewer account, or a token that was not revoked.
async fn valid_cookie(state: &Shared, headers: &HeaderMap) -> bool {
    let Some(token) = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|v| v.trim().strip_prefix("viewer_auth="))
        .next_back()
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let row = with_pool!(&state.db, |pool| {
        sqlx::query_as::<_, (String, String, f64)>(
            "SELECT role, username, created_at FROM viewer_sessions s WHERE token = $1 AND
             (role='master' OR (role='viewer' AND EXISTS
               (SELECT 1 FROM viewer_accounts a WHERE a.username=s.username AND a.is_active=1))
             OR (role='token' AND EXISTS
               (SELECT 1 FROM viewer_tokens t WHERE t.id=s.source_token_id AND t.is_revoked=0)))",
        )
        .bind(token)
        .fetch_optional(pool)
        .await
    });
    let Ok(Some((role, name, created))) = row else {
        return false;
    };
    let now = ta_clock::now().timestamp_micros() as f64 / 1e6;
    created.is_finite()
        && created <= now
        && now - created <= state.config.session_seconds
        && (role != "master" || state.config.masters.contains(&name))
}

pub(crate) async fn notifications(State(state): State<Shared>, headers: HeaderMap) -> Json<Value> {
    if !state.config.masters.is_empty() && !valid_cookie(&state, &headers).await {
        return Json(json!({"enabled":false,"reason":"Not authenticated"}));
    }
    Json(
        json!({"enabled":state.config.enabled,"mode":state.config.mode,"websocket_url":"/ws/updates"}),
    )
}
