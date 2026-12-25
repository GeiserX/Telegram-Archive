// SPDX-License-Identifier: GPL-3.0-or-later
//! Telegram upgrades a basic group to a new, independently marked channel.
//! Keep both histories intact. Only the decision to follow the new peer persists.
use crate::{CaptureError, TelegramClient, transport::Source};
use serde_json::Value;
use std::collections::BTreeMap;
use ta_config::{AccountScopedConfig, ChatKind, Ids};
use ta_telegram::PeerId;

pub(crate) fn channel(id: i64) -> Option<PeerId> {
    // Metadata and service JSON can come from older or imported archives.
    let bare = id.checked_add(1_000_000_000_000)?.checked_neg()?;
    if bare <= 0 {
        return None;
    }
    PeerId::channel(bare)
}

pub(crate) fn parse_followed(raw: &str) -> Ids {
    let ids = match serde_json::from_str(raw) {
        Ok(Value::Array(ids)) => ids,
        Ok(_) => return Ids::new(),
        Err(_) => {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Malformed followed_migrations metadata; ignoring"
            );
            return Ids::new();
        }
    };
    ids.iter()
        .filter_map(Value::as_i64)
        .filter(|&id| channel(id).is_some())
        .collect()
}

pub(crate) fn marker(old: i64, raw: &str) -> Option<(i64, i64)> {
    let bare = old.checked_neg()?;
    if !(1..1_000_000_000_000).contains(&bare) || PeerId::chat(bare).is_none() {
        return None;
    }
    let data: Value = serde_json::from_str(raw).ok()?;
    let target = data["migrate_to_id"].as_i64()?;
    channel(target)?;
    (data["action_type"] == "chat_migrate_to").then_some((old, target))
}

fn excluded(config: &AccountScopedConfig<'_>, id: i64) -> bool {
    [&config.global, &config.groups, &config.channels]
        .iter()
        .any(|scope| scope.exclude_ids.contains(&id))
}

pub(crate) fn additions(config: &AccountScopedConfig<'_>, followed: &Ids) -> Ids {
    followed
        .iter()
        .copied()
        .filter(|&id| !excluded(config, id) && !config.chat_ids.contains(&id))
        .collect()
}

fn candidates(
    config: &AccountScopedConfig<'_>,
    mut live: BTreeMap<i64, i64>,
    stored: Vec<(i64, i64)>,
    completed: &[i64],
    followed: &Ids,
) -> Ids {
    for (old, target) in stored {
        live.entry(old).or_insert(target);
    }
    let group = ChatKind {
        is_group: true,
        ..Default::default()
    };
    live.into_values()
        .filter(|&id| {
            !excluded(config, id)
                && !completed.contains(&id)
                && !followed.contains(&id)
                && !config.chat_ids.contains(&id)
                && ![&config.global, &config.groups, &config.channels]
                    .iter()
                    .any(|scope| scope.include_ids.contains(&id))
                && !config.should_backup_chat(id, group)
        })
        .collect()
}

/// As in 9.x, this costs only that supergroup. It is saved as followed, so
/// the next run captures it.
pub(crate) fn not_captured(e: &CaptureError) {
    ta_say::say!(
        Warn,
        "telegram_backup",
        "Could not capture a followed supergroup: {e}"
    );
}

impl<S: Source> TelegramClient<'_, S> {
    // Run after the writer commits the last partial batch. That makes a service
    // action first observed in this sweep as useful as a previously stored one.
    pub(crate) async fn reconcile_migrations(&mut self) -> Result<(usize, usize), CaptureError> {
        let stored = self.store.migration_markers().await.unwrap_or_else(|_| {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Could not read stored group migration markers."
            );
            Vec::new()
        });
        let new = candidates(
            &self.config,
            std::mem::take(&mut self.live_migrations),
            stored,
            &self.report.completed,
            &self.catalog.followed,
        );
        if new.is_empty() {
            return Ok((0, 0));
        }
        if !self.config.base.follow_chat_migrations {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "{} tracked group(s) migrated to a supergroup not in scope. Add the new ID to GROUPS_INCLUDE_CHAT_IDS or enable FOLLOW_CHAT_MIGRATIONS.",
                new.len()
            );
            return Ok((0, 0));
        }

        // Save before the first network request, even if no target is accessible.
        self.catalog.followed.extend(&new);
        if self.store.save_followed(&new).await.is_err() {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Could not persist followed migrations. Attempting capture this run."
            );
        }
        let admitted = self.catalog.admit_followed(&self.source, &new).await?;
        self.report.unresolved += new.len() - admitted.len();
        self.catalog.only(&admitted);
        Ok((new.len(), admitted.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ta_config::Config;

    const A: i64 = -1_000_000_000_007;
    const B: i64 = -1_000_000_000_008;

    #[test]
    fn migration_json_requires_a_forward_action_and_marked_peers() {
        let log = ta_say::capture();
        assert!(parse_followed("not json").is_empty());
        assert_eq!(
            log.take(),
            [
                "WARNING - telegram_archive.telegram_backup - Malformed followed_migrations metadata; ignoring"
            ]
        );
        assert!(parse_followed("{}").is_empty());
        assert!(log.take().is_empty());
        assert_eq!(
            parse_followed(&format!(r#"[null,true,1,-3,"{A}",{A},{A}]"#)),
            Ids::from([A])
        );
        for data in [
            "broken",
            r#"{"action_type":"chat_migrate_to"}"#,
            r#"{"action_type":"chat_migrate_to","migrate_to_id":-7}"#,
            r#"{"action_type":"chat_migrate_to","migrate_to_id":"-1000000000007"}"#,
            r#"{"action_type":"channel_migrate_from","migrate_to_id":-1000000000007}"#,
        ] {
            assert_eq!(marker(-3, data), None);
        }
        let data = r#"{"action_type":"chat_migrate_to","migrate_to_id":-1000000000007}"#;
        assert_eq!(marker(-3, data), Some((-3, A)));
        assert_eq!(marker(3, data), None);
        assert_eq!(marker(B, data), None);
    }

    #[test]
    fn migration_candidates_deduplicate_and_suppress_configured_or_captured_groups() {
        let cfg = Config::from_map([("CHAT_TYPES", "private")]).unwrap();
        let config = cfg.for_account(1).unwrap();
        let live = BTreeMap::from([(-1, A), (-2, A)]);
        let stored = vec![(-1, B), (-3, A)];
        let select = |done: &[i64], followed: &Ids| {
            candidates(&config, live.clone(), stored.clone(), done, followed)
        };
        assert_eq!(select(&[], &Ids::new()), Ids::from([A]));
        assert!(select(&[A], &Ids::new()).is_empty());
        assert!(select(&[], &Ids::from([A])).is_empty());
        for (key, value) in [
            ("CHAT_TYPES", "groups"),
            ("CHAT_IDS", "-1000000000007"),
            ("INCLUDE_CHAT_IDS", "-1000000000007"),
            ("GROUPS_INCLUDE_CHAT_IDS", "-1000000000007"),
            ("CHANNELS_INCLUDE_CHAT_IDS", "-1000000000007"),
            ("GLOBAL_EXCLUDE_CHAT_IDS", "-1000000000007"),
            ("GROUPS_EXCLUDE_CHAT_IDS", "-1000000000007"),
            ("CHANNELS_EXCLUDE_CHAT_IDS", "-1000000000007"),
        ] {
            let cfg = Config::from_map([("CHAT_TYPES", "private"), (key, value)]).unwrap();
            let config = cfg.for_account(1).unwrap();
            assert!(
                candidates(&config, live.clone(), stored.clone(), &[], &Ids::new()).is_empty(),
                "{key}"
            );
        }
    }
}
