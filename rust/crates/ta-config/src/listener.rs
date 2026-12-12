use std::time::{SystemTime, UNIX_EPOCH};

use crate::env::Env;
use crate::{ConfigError, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeletionMode {
    Soft,
    Hard,
}

#[derive(Clone)]
pub struct ListenerConfig {
    pub enable_listener: bool,
    pub schedule: String,
    pub listen_edits: bool,
    pub listen_deletions: bool,
    pub deletion_mode: DeletionMode,
    pub listen_new_messages: bool,
    pub listen_new_messages_media: bool,
    pub listen_chat_actions: bool,
    pub listen_reactions: bool,
    pub reaction_debounce_seconds: f64,
    pub reaction_resweep_days: f64,
    pub reaction_resweep_max_per_chat: i64,
    pub reaction_resweep_batch_delay_seconds: f64,
    pub mass_operation_threshold: i64,
    pub mass_operation_window_seconds: i64,
    pub mass_operation_buffer_delay: f64,
}

impl ListenerConfig {
    pub(crate) fn parse(env: &Env) -> Result<Self> {
        let enable_listener = env.flag("ENABLE_LISTENER", true)?;
        let schedule = match env.raw("SCHEDULE") {
            "" if enable_listener => "0 3 * * *",
            "" => "0 */6 * * *",
            v => v,
        }
        .to_owned();
        let positive = |key, default| {
            let value = env.int(key, default)?;
            if value < 1 {
                Err(ConfigError::invalid(key, "must be >= 1"))
            } else {
                Ok(value)
            }
        };
        Ok(Self {
            enable_listener,
            schedule,
            listen_edits: env.flag("LISTEN_EDITS", true)?,
            listen_deletions: env.flag("LISTEN_DELETIONS", false)?,
            deletion_mode: match env
                .get("DELETION_MODE")
                .unwrap_or("soft")
                .trim()
                .to_lowercase()
                .as_str()
            {
                "soft" => DeletionMode::Soft,
                "hard" => DeletionMode::Hard,
                _ => {
                    return Err(ConfigError::invalid(
                        "DELETION_MODE",
                        "expected hard or soft",
                    ));
                }
            },
            listen_new_messages: env.flag("LISTEN_NEW_MESSAGES", true)?,
            listen_new_messages_media: env.flag("LISTEN_NEW_MESSAGES_MEDIA", true)?,
            listen_chat_actions: env.flag("LISTEN_CHAT_ACTIONS", true)?,
            listen_reactions: env.flag("LISTEN_REACTIONS", true)?,
            reaction_debounce_seconds: env.float("REACTION_DEBOUNCE_SECONDS", 1.5)?.max(0.1),
            reaction_resweep_days: env.float("REACTION_RESWEEP_DAYS", 0.)?.max(0.),
            reaction_resweep_max_per_chat: env.int("REACTION_RESWEEP_MAX_PER_CHAT", 500)?.max(1),
            reaction_resweep_batch_delay_seconds: env
                .float("REACTION_RESWEEP_BATCH_DELAY_SECONDS", 2.)?
                .max(0.),
            mass_operation_threshold: positive("MASS_OPERATION_THRESHOLD", 10)?,
            mass_operation_window_seconds: positive("MASS_OPERATION_WINDOW_SECONDS", 30)?,
            mass_operation_buffer_delay: env.float("MASS_OPERATION_BUFFER_DELAY", 2.)?,
        })
    }
}

impl crate::Config {
    pub fn sync_deletions_edits_window(&self) -> f64 {
        // Whole UTC days since 0001-01-01. A window that large covers all history.
        let days = 719_162
            + SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                / 86400;
        if self.sync_deletions_edits_days >= days as f64 {
            0.
        } else {
            self.sync_deletions_edits_days
        }
    }

    pub fn sync_deletions_edits_older_budget(&self) -> i64 {
        if self.sync_deletions_edits && self.sync_deletions_edits_window() > 0. {
            self.sync_deletions_edits_older_per_run
        } else {
            0
        }
    }
}
