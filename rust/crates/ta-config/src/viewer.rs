use crate::env::{Env, integer};
use crate::{Ids, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushMode {
    Off,
    Basic,
    Full,
}

#[derive(Clone)]
pub struct ViewerConfig {
    pub display_chat_ids: Ids,
    pub viewer_timezone: chrono_tz::Tz,
    pub enable_notifications: bool,
    pub push_notifications: PushMode,
    pub vapid_private_key: String,
    pub vapid_public_key: String,
    pub vapid_contact: String,
    pub stats_calculation_hour: u8,
    pub show_stats: bool,
}

impl ViewerConfig {
    pub(crate) fn parse(env: &Env, warnings: &mut Vec<&'static str>) -> Result<Self> {
        Ok(Self {
            display_chat_ids: env.ids("DISPLAY_CHAT_IDS")?,
            viewer_timezone: env
                .get("VIEWER_TIMEZONE")
                .unwrap_or("Europe/Madrid")
                .parse()
                .unwrap_or_else(|_| {
                    warnings.push("Unknown VIEWER_TIMEZONE, using UTC");
                    chrono_tz::UTC
                }),
            enable_notifications: env.flag("ENABLE_NOTIFICATIONS", false)?,
            push_notifications: match env.raw("PUSH_NOTIFICATIONS").to_lowercase().as_str() {
                "off" => PushMode::Off,
                "full" => PushMode::Full,
                _ => PushMode::Basic,
            },
            vapid_private_key: env.raw("VAPID_PRIVATE_KEY").into(),
            vapid_public_key: env.raw("VAPID_PUBLIC_KEY").into(),
            vapid_contact: env
                .get("VAPID_CONTACT")
                .unwrap_or("mailto:admin@example.com")
                .into(),
            stats_calculation_hour: match integer(
                "STATS_CALCULATION_HOUR",
                env.get("STATS_CALCULATION_HOUR").unwrap_or("3"),
            ) {
                Ok(v @ 0..=23) => v as u8,
                _ => {
                    warnings.push("STATS_CALCULATION_HOUR must be in 0-23, using 3");
                    3
                }
            },
            show_stats: env.flag("SHOW_STATS", true)?,
        })
    }
}

/// Warning emitted by `viewer config check` when no viewer authentication mode
/// is configured.
pub const VIEWER_AUTH_UNCONFIGURED_WARNING: &str = "Viewer authentication is not configured. Set VIEWER_USERNAME and VIEWER_PASSWORD, AUTH_PROXY_HEADER, or ALLOW_ANONYMOUS_VIEWER=true.";

/// Single normalized predicate shared by `viewer config check` and the running
/// viewer (`ta-viewer-access`) matching 9.15.1 `main.py:859-870` trimming.
pub fn viewer_auth_configured(
    username: &str,
    password: &str,
    proxy_header: &str,
    anonymous: &str,
) -> bool {
    let passwords = !username.trim().is_empty() && !password.trim().is_empty();
    let proxy = !proxy_header.trim().is_empty();
    let anon = anonymous.trim().eq_ignore_ascii_case("true");
    passwords || proxy || anon
}
