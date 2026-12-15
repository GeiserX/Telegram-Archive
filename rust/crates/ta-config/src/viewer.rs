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
    /// The viewer's HTTP port, also the backup's push target without PostgreSQL.
    pub viewer_port: u16,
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
                env.get("STATS_CALCULATION_HOUR")
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or("3"),
            ) {
                Ok(v @ 0..=23) => v as u8,
                _ => {
                    warnings.push("STATS_CALCULATION_HOUR must be in 0-23, using 3");
                    3
                }
            },
            show_stats: env.flag("SHOW_STATS", true)?,
            viewer_port: match env.trimmed("VIEWER_PORT") {
                "" => 8000,
                v => v.parse().ok().filter(|&port| port > 0).ok_or_else(|| {
                    crate::ConfigError::invalid(
                        "VIEWER_PORT",
                        "expected an integer from 1 to 65535",
                    )
                })?,
            },
        })
    }
}
