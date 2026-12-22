use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use crate::env::{Env, csv, ids, integer};
use crate::{ConfigError, Ids, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatType {
    Private,
    Groups,
    Channels,
    Bots,
}

/// Telegram flags can overlap. In particular a bot can also be a user.
#[derive(Clone, Copy, Debug, Default)]
pub struct ChatKind {
    pub is_user: bool,
    pub is_group: bool,
    pub is_channel: bool,
    pub is_bot: bool,
}

impl ChatKind {
    /// Bot conversations are normally stored as private chats with a user flag.
    pub fn archived(kind: &str, bot: bool) -> Self {
        Self {
            is_user: kind == "private" && !bot,
            is_bot: kind == "bot" || (kind == "private" && bot),
            is_group: matches!(kind, "group" | "supergroup"),
            is_channel: kind == "channel",
        }
    }
}

/// Only an explicit exclusion stops live updates to an already stored chat
/// in type mode. A narrower include list or CHAT_TYPES affects discovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureDecision {
    Selected,
    Excluded,
    Unselected,
}

#[derive(Clone, Default)]
pub struct Scope {
    pub include_ids: Ids,
    pub exclude_ids: Ids,
    pub include_folder_ids: Ids,
}

#[derive(Default, Clone)]
pub struct FolderIncludeSnapshot {
    pub global_ids: Ids,
    pub private_ids: Ids,
    pub group_ids: Ids,
    pub channel_ids: Ids,
}

#[derive(Clone, Default)]
pub struct AccountFilters {
    pub chat_ids: Ids,
    pub chat_types: Vec<ChatType>,
    pub global: Scope,
    pub private: Scope,
    pub groups: Scope,
    pub channels: Scope,
    pub priority_chat_ids: Ids,
    pub skip_media_chat_ids: Ids,
    live: Arc<RwLock<Arc<FolderIncludeSnapshot>>>,
}

pub(crate) const FILTER_NAMES: [&str; 16] = [
    "CHAT_IDS",
    "CHAT_TYPES",
    "INCLUDE_CHAT_IDS",
    "EXCLUDE_CHAT_IDS",
    "PRIVATE_INCLUDE_CHAT_IDS",
    "PRIVATE_EXCLUDE_CHAT_IDS",
    "GROUPS_INCLUDE_CHAT_IDS",
    "GROUPS_EXCLUDE_CHAT_IDS",
    "CHANNELS_INCLUDE_CHAT_IDS",
    "CHANNELS_EXCLUDE_CHAT_IDS",
    "INCLUDE_FOLDER_IDS",
    "PRIVATE_INCLUDE_FOLDER_IDS",
    "GROUPS_INCLUDE_FOLDER_IDS",
    "CHANNELS_INCLUDE_FOLDER_IDS",
    "PRIORITY_CHAT_IDS",
    "SKIP_MEDIA_CHAT_IDS",
];

impl AccountFilters {
    pub(crate) fn parse(env: &Env) -> Result<Self> {
        let mut result = Self {
            chat_types: vec![ChatType::Private, ChatType::Groups, ChatType::Channels],
            ..Self::default()
        };
        for name in FILTER_NAMES {
            let primary = match name {
                "INCLUDE_CHAT_IDS" => "GLOBAL_INCLUDE_CHAT_IDS",
                "EXCLUDE_CHAT_IDS" => "GLOBAL_EXCLUDE_CHAT_IDS",
                "INCLUDE_FOLDER_IDS" => "GLOBAL_INCLUDE_FOLDER_IDS",
                _ => name,
            };
            // Only a raw empty string falls back. Whitespace masks the alias.
            let key = if env.raw(primary).is_empty() {
                name
            } else {
                primary
            };
            if let Some(value) = env.get(key) {
                result.set(name, key, value)?;
            }
        }
        Ok(result)
    }

    pub(crate) fn scoped(&self, index: usize, overrides: &BTreeMap<&str, &str>) -> Result<Self> {
        // Each account has its own numbering even when an override explicitly
        // chooses the same folder as another account.
        let mut result = Self {
            live: Default::default(),
            ..self.clone()
        };
        for (&name, &value) in overrides {
            let value = if value.eq_ignore_ascii_case("none") {
                ""
            } else {
                value
            };
            result.set(name, &format!("TG_ACCOUNT_{index}_{name}"), value)?;
        }
        Ok(result)
    }

    fn set(&mut self, name: &str, key: &str, value: &str) -> Result<()> {
        match name {
            "CHAT_TYPES" => {
                self.chat_types = csv(value)
                    .map(|s| match s.to_lowercase().as_str() {
                        "private" => Ok(ChatType::Private),
                        "groups" => Ok(ChatType::Groups),
                        "channels" => Ok(ChatType::Channels),
                        "bots" => Ok(ChatType::Bots),
                        _ => Err(ConfigError::invalid(
                            key,
                            "expected private, groups, channels or bots",
                        )),
                    })
                    .collect::<Result<_>>()?
            }
            "CHAT_IDS" => self.chat_ids = ids(key, value)?,
            "PRIORITY_CHAT_IDS" => self.priority_chat_ids = ids(key, value)?,
            "SKIP_MEDIA_CHAT_IDS" => self.skip_media_chat_ids = ids(key, value)?,
            _ => {
                let (scope, suffix) = if let Some(k) = name.strip_prefix("PRIVATE_") {
                    (&mut self.private, k)
                } else if let Some(k) = name.strip_prefix("GROUPS_") {
                    (&mut self.groups, k)
                } else if let Some(k) = name.strip_prefix("CHANNELS_") {
                    (&mut self.channels, k)
                } else {
                    (&mut self.global, name)
                };
                match suffix {
                    "INCLUDE_CHAT_IDS" => scope.include_ids = ids(key, value)?,
                    "EXCLUDE_CHAT_IDS" => scope.exclude_ids = ids(key, value)?,
                    "INCLUDE_FOLDER_IDS" => scope.include_folder_ids = ids(key, value)?,
                    _ => unreachable!("validated filter name"),
                }
            }
        }
        Ok(())
    }

    pub(crate) fn folder_settings(&self) -> [(&'static str, &Ids); 4] {
        [
            ("GLOBAL_INCLUDE_FOLDER_IDS", &self.global.include_folder_ids),
            (
                "PRIVATE_INCLUDE_FOLDER_IDS",
                &self.private.include_folder_ids,
            ),
            ("GROUPS_INCLUDE_FOLDER_IDS", &self.groups.include_folder_ids),
            (
                "CHANNELS_INCLUDE_FOLDER_IDS",
                &self.channels.include_folder_ids,
            ),
        ]
    }

    pub fn has_folder_include_filters(&self) -> bool {
        self.folder_settings()
            .iter()
            .any(|(_, ids)| !ids.is_empty())
    }
    pub fn whitelist_mode(&self) -> bool {
        !self.chat_ids.is_empty()
    }

    /// Publish one complete refresh. On a failed lookup leave the last snapshot intact.
    pub fn update_folder_resolved_chat_ids(&self, next: FolderIncludeSnapshot) {
        *self.live.write().unwrap() = Arc::new(next);
    }
    pub fn folder_snapshot(&self) -> Arc<FolderIncludeSnapshot> {
        self.live.read().unwrap().clone()
    }

    pub fn should_backup_chat_type(&self, kind: ChatKind) -> bool {
        self.chat_types.iter().any(|t| match t {
            ChatType::Private => kind.is_user,
            ChatType::Groups => kind.is_group,
            ChatType::Channels => kind.is_channel,
            ChatType::Bots => kind.is_bot,
        })
    }

    pub fn explicitly_excluded(&self, id: i64, kind: ChatKind) -> bool {
        self.global.exclude_ids.contains(&id)
            || ((kind.is_user || kind.is_bot) && self.private.exclude_ids.contains(&id))
            || (kind.is_group && self.groups.exclude_ids.contains(&id))
            || (kind.is_channel && self.channels.exclude_ids.contains(&id))
    }

    pub fn should_backup_chat(&self, id: i64, kind: ChatKind) -> bool {
        self.capture_decision(id, kind) == CaptureDecision::Selected
    }

    /// Apply this account's filters after correcting ids against its archive.
    pub fn capture_decision(&self, id: i64, kind: ChatKind) -> CaptureDecision {
        let selected = if self.whitelist_mode() {
            self.chat_ids.contains(&id)
        } else if self.explicitly_excluded(id, kind) {
            return CaptureDecision::Excluded;
        } else {
            self.matches_includes_or_type(id, kind)
        };
        if selected {
            CaptureDecision::Selected
        } else {
            CaptureDecision::Unselected
        }
    }

    fn matches_includes_or_type(&self, id: i64, kind: ChatKind) -> bool {
        let live = self.live.read().unwrap();
        for (applies, scope, resolved) in [
            (true, &self.global, &live.global_ids),
            (
                kind.is_user || kind.is_bot,
                &self.private,
                &live.private_ids,
            ),
            (kind.is_group, &self.groups, &live.group_ids),
            (kind.is_channel, &self.channels, &live.channel_ids),
        ] {
            if applies && (!scope.include_ids.is_empty() || !scope.include_folder_ids.is_empty()) {
                return scope.include_ids.contains(&id) || resolved.contains(&id);
            }
        }
        self.should_backup_chat_type(kind)
    }

    pub fn include_ids(&self) -> Ids {
        [&self.global, &self.private, &self.groups, &self.channels]
            .into_iter()
            .flat_map(|scope| scope.include_ids.iter().copied())
            .collect()
    }

    fn requested_ids(&self) -> Ids {
        let mut requested = self.include_ids();
        requested.extend(&self.chat_ids);
        requested
    }

    pub fn exclude_ids(&self) -> Ids {
        [&self.global, &self.private, &self.groups, &self.channels]
            .into_iter()
            .flat_map(|scope| scope.exclude_ids.iter().copied())
            .collect()
    }

    /// Count conflicts in the original lists. A chat already excluded by a
    /// matching rule is not a missed skip or priority request.
    pub fn conflicting_entries(&self, existing: &Ids, excluded: &Ids) -> (usize, usize, usize) {
        let requested = self.requested_ids();
        let exclusions = self.exclude_ids();
        let mut all = requested.clone();
        all.extend(&exclusions);
        all.extend(&self.priority_chat_ids);
        all.extend(&self.skip_media_chat_ids);
        let count = |set: &Ids, reserved: &Ids| {
            set.iter()
                .filter(|&&id| {
                    // The spelling that blocks correction need not be the
                    // one actually archived. All three forms can differ.
                    !existing.contains(&id)
                        && reserved_form(id, set, reserved)
                        && unique_match(id, existing).is_some_and(|found| {
                            !set.contains(&found) && !excluded.contains(&found)
                        })
                })
                .count()
        };
        let excludes = [&self.global, &self.private, &self.groups, &self.channels]
            .into_iter()
            .map(|scope| count(&scope.exclude_ids, &requested))
            .sum();
        (
            count(&self.skip_media_chat_ids, &all),
            excludes,
            count(&self.priority_chat_ids, &all),
        )
    }

    pub fn normalize_filter_ids(&mut self, existing: &Ids) -> (usize, usize) {
        // Freeze reservations before editing any list. The same spelling
        // repeated across lists never competes with itself.
        let requested = self.requested_ids();
        let mut selection = requested.clone();
        selection.extend(self.exclude_ids());
        let mut all = selection.clone();
        all.extend(&self.priority_chat_ids);
        all.extend(&self.skip_media_chat_ids);
        let mut counts = normalize_list(&mut self.chat_ids, existing, &selection, true);
        let mut normalize = |set: &mut Ids, reserved: &Ids| {
            let (corrected, unresolved) = normalize_list(set, existing, reserved, false);
            counts.0 += corrected;
            counts.1 += unresolved;
        };
        for scope in [
            &mut self.global,
            &mut self.private,
            &mut self.groups,
            &mut self.channels,
        ] {
            normalize(&mut scope.include_ids, &selection);
            // An exclusion still protects the peer as written if it appears
            // in today's dialogs before it has a row in the archive.
            let mut aliases = scope.exclude_ids.clone();
            normalize(&mut aliases, &requested);
            scope.exclude_ids.extend(aliases);
        }
        normalize(&mut self.priority_chat_ids, &all);
        normalize(&mut self.skip_media_chat_ids, &all);
        counts
    }
}

const MARK: i64 = 1_000_000_000_000;

/// Only correct a unique alternative that is not separately configured.
/// A user, group and channel can share the same bare number.
pub fn normalize_chat_ids(set: &mut Ids, existing: &Ids) -> (usize, usize) {
    normalize_list(set, existing, &Ids::new(), false)
}

fn forms(id: i64) -> impl Iterator<Item = i64> {
    let bare = if id < -MARK { -(id + MARK) } else { id.abs() };
    [Some(bare), Some(-bare), (-MARK).checked_sub(bare)]
        .into_iter()
        .flatten()
        .filter(move |_| bare > 0)
}

fn reserved_form(id: i64, set: &Ids, configured: &Ids) -> bool {
    forms(id).any(|other| other != id && (set.contains(&other) || configured.contains(&other)))
}

fn unique_match(id: i64, existing: &Ids) -> Option<i64> {
    let mut matches = forms(id).filter(|other| existing.contains(other));
    let found = matches.next()?;
    matches.next().is_none().then_some(found)
}

fn normalize_list(
    set: &mut Ids,
    existing: &Ids,
    configured: &Ids,
    whitelist: bool,
) -> (usize, usize) {
    let mut counts = (0, 0);
    *set = set
        .iter()
        .copied()
        .map(|id| {
            if existing.contains(&id) {
                return id;
            }
            if reserved_form(id, set, configured) {
                // A blocked entry with an archived match has its own warning.
                // Whitelist discovery still looks for each exact peer.
                if whitelist || unique_match(id, existing).is_none() {
                    counts.1 += 1;
                }
                return id;
            }
            if let Some(found) = unique_match(id, existing) {
                counts.0 += 1;
                return found;
            }
            counts.1 += 1;
            id
        })
        .collect();
    counts
}

#[derive(Clone, Default)]
pub struct TopicSkips(Arc<RwLock<BTreeMap<i64, Ids>>>);

impl TopicSkips {
    pub(crate) fn parse(raw: &str) -> Result<Self> {
        const KEY: &str = "SKIP_TOPIC_IDS";
        let mut result = BTreeMap::<i64, Ids>::new();
        for token in csv(raw) {
            let (chat, topic) = token
                .split_once(':')
                .ok_or_else(|| ConfigError::invalid(KEY, "expected chat_id:topic_id"))?;
            result
                .entry(integer(KEY, chat)?)
                .or_default()
                .insert(integer(KEY, topic)?);
        }
        Ok(Self(Arc::new(RwLock::new(result))))
    }

    pub fn should_skip_topic(&self, chat: i64, topic: Option<i64>) -> bool {
        self.0
            .read()
            .unwrap()
            .get(&chat)
            .is_some_and(|ids| ids.contains(&topic.unwrap_or(1)))
    }

    pub fn snapshot(&self) -> BTreeMap<i64, Ids> {
        self.0.read().unwrap().clone()
    }

    pub(crate) fn normalize(&self, existing: &Ids) -> (usize, usize) {
        let mut map = self.0.write().unwrap();
        let mut counts = (0, 0);
        for (mut id, topics) in std::mem::take(&mut *map) {
            if !existing.contains(&id) {
                if id > 0
                    && let Some(marked) = (-MARK).checked_sub(id).filter(|x| existing.contains(x))
                {
                    counts.0 += 1;
                    id = marked;
                } else {
                    counts.1 += 1;
                }
            }
            map.entry(id).or_default().extend(topics);
        }
        counts
    }
}
