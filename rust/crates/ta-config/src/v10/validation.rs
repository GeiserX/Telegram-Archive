// SPDX-License-Identifier: GPL-3.0-or-later
use super::{Config, Env, Report, Role, registry};
use crate::{ConfigError, env::boolean};
use std::collections::{BTreeMap, BTreeSet};

/// Name each moved account in `name` by the number the user wrote.
fn written(name: &str, moved: &BTreeMap<usize, usize>) -> String {
    name.split(", ")
        .map(|part| {
            part.strip_prefix("TG_ACCOUNT_")
                .and_then(|rest| rest.split_once('_'))
                .and_then(|(n, field)| {
                    let index = moved.get(&n.parse::<usize>().ok()?)?;
                    Some(format!("TG_ACCOUNT_{index}_{field}"))
                })
                .unwrap_or_else(|| part.to_owned())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn similar(a: &str, b: &str) -> bool {
    if a.len().abs_diff(b.len()) > 1 || !a.is_ascii() || !b.is_ascii() {
        return false;
    }
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let common = short
        .bytes()
        .zip(long.bytes())
        .take_while(|(x, y)| x == y)
        .count();
    common == short.len()
        || short[common + usize::from(short.len() == long.len())..] == long[common + 1..]
}

/// The size 9.x uses for an invalid part size: Telegram accepts only these
/// sizes, so a value in between snaps down and anything else uses 512.
fn part_size_fallback(clean: &str) -> Option<i64> {
    if clean.is_empty() {
        return None;
    }
    match crate::env::integer("PARALLEL_DOWNLOAD_PART_SIZE_KB", clean) {
        Ok(4 | 8 | 16 | 32 | 64 | 128 | 256 | 512) => None,
        Ok(kb) => Some(1 << kb.clamp(4, 512).ilog2()),
        Err(_) => Some(512),
    }
}

impl Report {
    pub(super) fn unknown(&mut self, name: &str) {
        if !name
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_')
        {
            return;
        }
        if let Some((prefix, _)) = name.split_once('_')
            && let Some(setting) =
                registry::settings().find(|s| s.name.starts_with(prefix) && similar(name, s.name))
        {
            self.warnings.push(format!(
                "{name} is not a setting. Did you mean {}?",
                setting.name
            ));
        }
    }

    fn present(&self, key: &str) -> bool {
        self.values.get(key).is_some_and(|s| !s.is_empty())
    }

    pub(super) fn individual(&mut self) {
        for (name, value) in &mut self.values {
            let Some(spec) = registry::lookup(name) else {
                continue;
            };
            if spec.list {
                if value
                    .split(',')
                    .any(|part| part.trim().contains(['\n', '\r']))
                    && !self.from_file.contains(name)
                {
                    self.rollback.push(format!(
                        "Use commas between {name} entries before rolling back to 9.x."
                    ));
                }
                *value = value.replace(['\n', '\r'], ",");
            }
            if value.contains(" #") && !spec.secret {
                self.warnings.push(format!(
                    "{name} contains an inline comment. Put the comment on its own line."
                ));
            }
            let clean = value.trim();
            // An empty per-account value inherits CHAT_TYPES, as in 9.x.
            if name == "CHAT_TYPES" && clean.is_empty() {
                self.warnings.push(format!(
                    "{name} selects no types. Write none to make that explicit."
                ));
            }
            if name == "CHAT_TYPES" && clean.eq_ignore_ascii_case("none") {
                self.rollback
                    .push("9.x needs an empty CHAT_TYPES= to select no types.".into());
                // Config::from_map uses the original no-types spelling.
                value.clear();
                continue;
            }
            if name == "PARALLEL_DOWNLOAD_PART_SIZE_KB"
                && let Some(used) = part_size_fallback(clean)
            {
                self.warnings
                    .push(format!("{name} is invalid. Using {used}."));
                *value = used.to_string();
                continue;
            }
            let low = clean.to_ascii_lowercase();
            let fallback = match name.as_str() {
                "LOG_LEVEL"
                    if !matches!(
                        low.as_str(),
                        "notset"
                            | "debug"
                            | "info"
                            | "warn"
                            | "warning"
                            | "error"
                            | "critical"
                            | "fatal"
                    ) =>
                {
                    Some("INFO")
                }
                "PUSH_NOTIFICATIONS" if !matches!(low.as_str(), "basic" | "full" | "off") => {
                    Some("basic")
                }
                "DATABASE_TIMEOUT"
                    if !clean.is_empty()
                        && Env(std::collections::BTreeMap::from([(
                            name.clone(),
                            value.clone(),
                        )]))
                        .float(name, 60.)
                        .is_err() =>
                {
                    Some("60")
                }
                _ => None,
            };
            if let Some(default) = fallback {
                self.warnings
                    .push(format!("{name} is invalid. Using {default}."));
                *value = default.into();
                continue;
            }
            match name.as_str() {
                "ALLOW_ANONYMOUS_VIEWER" | "TRUST_PROXY_HEADERS" | "DB_ECHO" => {
                    if matches!(boolean(name, clean, false), Ok(true))
                        && !value.eq_ignore_ascii_case("true")
                    {
                        // Booleans are not secret. Quote a value with spaces.
                        let shown = if value.as_str() == clean {
                            clean.to_owned()
                        } else {
                            format!("{value:?}")
                        };
                        self.errors.push(format!(
                            "{name}={shown}: 9.x read this value as false; set true or false explicitly."
                        ));
                    }
                }
                // A blank number means unset, as for DATABASE_TIMEOUT.
                "AUTH_SESSION_DAYS"
                | "MAX_WS_CONNECTIONS"
                | "MAX_WS_SUBSCRIPTIONS_PER_CONNECTION"
                    if !clean.is_empty() && clean.parse::<u32>().is_err() =>
                {
                    self.errors
                        .push(format!("{name} must be a nonnegative integer."))
                }
                // The scheduler reads TZ as it is, with an optional leading colon.
                "TZ" if self.role == Role::Backup
                    && !value.is_empty()
                    && value
                        .trim_start_matches(':')
                        .parse::<chrono_tz::Tz>()
                        .is_err() =>
                {
                    self.errors.push(format!(
                        "TZ={value:?} is not a time zone name such as Europe/Madrid or UTC."
                    ))
                }
                // Only an empty value selects the default, as in the scheduler.
                "SCHEDULE" if !value.is_empty() => {
                    if let Err(e) = crate::cron::Fields::parse(value) {
                        self.errors.push(format!("SCHEDULE: {e}."));
                    } else if clean
                        .split_whitespace()
                        .nth(4)
                        .is_some_and(|d| d.bytes().any(|n| n.is_ascii_digit()))
                    {
                        self.warnings.push(
                            "SCHEDULE uses Monday as weekday 0. Use mon for Monday or sun for Sunday."
                                .into(),
                        )
                    }
                }
                _ => {}
            }
        }
    }

    /// Report numbering gaps as ranges and missing fields, and make the
    /// private copy parseable without inventing accounts. Accounts after a
    /// gap move down to close it. Returns the moved numbers, new to old, so
    /// errors can name the accounts as written.
    fn incomplete_accounts(&mut self, checking: &mut Env) -> BTreeMap<usize, usize> {
        let mut declared = BTreeSet::new();
        for (key, value) in &self.values {
            if !value.trim().is_empty()
                && let Some((index, field)) = key
                    .strip_prefix("TG_ACCOUNT_")
                    .and_then(|s| s.split_once('_'))
                && matches!(
                    field,
                    "API_ID" | "API_HASH" | "PHONE_NUMBER" | "SESSION_NAME" | "LABEL"
                )
                && let Ok(index) = index.parse::<usize>()
            {
                declared.insert(index);
            }
        }
        // Each gap is one error, however wide. Never expand it.
        let mut moved = BTreeMap::new();
        let mut expected = 1;
        for (dense, &index) in (1..).zip(&declared) {
            if index > expected {
                let last = index - 1;
                self.errors.push(if last == expected {
                    format!("TG_ACCOUNT_{expected}_API_ID: missing account, indexes must start at 1 with no gaps.")
                } else {
                    format!("TG_ACCOUNT_{expected}_API_ID to TG_ACCOUNT_{last}_API_ID: missing accounts, indexes must start at 1 with no gaps.")
                });
            }
            expected = index.saturating_add(1);
            if dense != index {
                moved.insert(dense, index);
            }
        }
        fn index_of(key: &str) -> Option<(usize, &str)> {
            let (n, field) = key.strip_prefix("TG_ACCOUNT_")?.split_once('_')?;
            Some((n.parse().ok()?, field))
        }
        if !moved.is_empty() {
            let back: BTreeMap<usize, usize> = moved.iter().map(|(&d, &i)| (i, d)).collect();
            let keys: Vec<String> = checking.0.keys().cloned().collect();
            let mut renamed = vec![];
            for key in keys {
                let Some((index, field)) = index_of(&key) else {
                    continue;
                };
                if let Some(dense) = back.get(&index) {
                    let value = checking.0.remove(&key).unwrap_or_default();
                    renamed.push((format!("TG_ACCOUNT_{dense}_{field}"), value));
                } else if !declared.contains(&index) && index <= declared.len() {
                    // An override for a missing account would land on a moved one.
                    checking.0.remove(&key);
                }
            }
            checking.0.extend(renamed);
            // Keep the defaults that depend on the number as written.
            for (dense, index) in &moved {
                for (field, default) in [
                    ("SESSION_NAME", format!("telegram_backup_account{index}")),
                    ("LABEL", format!("account{index}")),
                ] {
                    let key = format!("TG_ACCOUNT_{dense}_{field}");
                    if checking.0.get(&key).is_none_or(|v| v.trim().is_empty()) {
                        checking.0.insert(key, default);
                    }
                }
            }
        }
        // Fill missing fields with placeholders in the private copy, so the
        // typed parser still checks every complete account.
        let placeholder = |field: &str, index: usize| match field {
            // Any valid id: the account number may not fit one.
            "API_ID" => "1".to_owned(),
            "API_HASH" => "placeholder".to_owned(),
            _ => format!("telegram-archive-check-{index}"),
        };
        for (dense, &index) in (1..).zip(&declared) {
            for field in ["API_ID", "API_HASH", "PHONE_NUMBER"] {
                let key = format!("TG_ACCOUNT_{index}_{field}");
                let value = self.values.get(&key).map_or("", |v| v.trim());
                let problem = if value.is_empty() {
                    "missing required setting"
                } else if field == "API_ID" && crate::env::integer(&key, value).is_err() {
                    "expected an integer"
                } else {
                    continue;
                };
                self.errors.push(format!("{key}: {problem}."));
                checking.0.insert(
                    format!("TG_ACCOUNT_{dense}_{field}"),
                    placeholder(field, index),
                );
            }
        }
        moved
    }

    fn relationships(&mut self) {
        // CHAT_IDS turns off the other filters of each account that uses it.
        let accounts: BTreeSet<Option<usize>> = self
            .values
            .iter()
            .filter(|(_, v)| !v.trim().is_empty())
            .filter_map(|(k, _)| {
                let (index, field) = k.strip_prefix("TG_ACCOUNT_")?.split_once('_')?;
                matches!(
                    field,
                    "API_ID" | "API_HASH" | "PHONE_NUMBER" | "SESSION_NAME" | "LABEL"
                )
                .then(|| index.parse().ok())?
            })
            .map(Some)
            .collect();
        let accounts = if accounts.is_empty() {
            [None].into()
        } else {
            accounts
        };
        let mut nothing = vec![];
        for account in accounts {
            // The setting in effect for this account: its own value, unless
            // empty, or else the global one. `none` clears an inherited value.
            let effective = |name: &str| -> Option<String> {
                if let Some(index) = account {
                    let own = format!("TG_ACCOUNT_{index}_{name}");
                    if let Some(value) = self.values.get(&own).map(|v| v.trim())
                        && !value.is_empty()
                    {
                        return (!value.eq_ignore_ascii_case("none")).then_some(own);
                    }
                }
                let global = match name {
                    "INCLUDE_CHAT_IDS" => "GLOBAL_INCLUDE_CHAT_IDS",
                    "EXCLUDE_CHAT_IDS" => "GLOBAL_EXCLUDE_CHAT_IDS",
                    "INCLUDE_FOLDER_IDS" => "GLOBAL_INCLUDE_FOLDER_IDS",
                    _ => name,
                };
                [global, name]
                    .into_iter()
                    .find(|key| self.present(key))
                    .map(str::to_owned)
            };
            // No types and no chat or folder include: nothing is archived.
            // Only an explicit empty selection counts; unset means the default.
            let own = account.map(|index| format!("TG_ACCOUNT_{index}_CHAT_TYPES"));
            let types = match own.as_ref().and_then(|key| self.values.get(key)) {
                Some(value) if !value.trim().is_empty() => own
                    .clone()
                    .filter(|_| value.trim().eq_ignore_ascii_case("none")),
                _ => self
                    .values
                    .get("CHAT_TYPES")
                    .filter(|value| value.trim().is_empty())
                    .map(|_| "CHAT_TYPES".to_owned()),
            };
            if let Some(types) = types
                && !crate::filters::FILTER_NAMES
                    .into_iter()
                    .filter(|name| {
                        *name == "CHAT_IDS"
                            || name.contains("_INCLUDE_")
                            || name.starts_with("INCLUDE_")
                    })
                    .any(|name| effective(name).is_some())
            {
                nothing.push(format!(
                    "{types} selects no types and no chat or folder ids are included, so nothing is archived."
                ));
            }
            let Some(whitelist) = effective("CHAT_IDS") else {
                continue;
            };
            let disabled: Vec<String> = crate::filters::FILTER_NAMES
                .into_iter()
                .filter(|name| {
                    *name == "CHAT_TYPES"
                        || name.ends_with("INCLUDE_CHAT_IDS")
                        || name.ends_with("EXCLUDE_CHAT_IDS")
                        || name.ends_with("INCLUDE_FOLDER_IDS")
                })
                .filter_map(effective)
                .collect();
            let warning = format!("{whitelist} overrides {}.", disabled.join(", "));
            if !disabled.is_empty() && !self.warnings.contains(&warning) {
                self.warnings.push(warning);
            }
        }
        for warning in nothing {
            if !self.warnings.contains(&warning) {
                self.warnings.push(warning);
            }
        }
        let url = self.values.get("DATABASE_URL").filter(|v| !v.is_empty());
        let pg = matches!(
            self.values
                .get("DB_TYPE")
                .map(|v| v.to_ascii_lowercase())
                .as_deref(),
            Some("postgres" | "postgresql")
        );
        let actual_pg = url.map_or(pg, |v| v.starts_with("postgres"));
        // The connection reads the port only from these options.
        if pg
            && url.is_none()
            && self
                .values
                .get("POSTGRES_PORT")
                .is_some_and(|v| !v.trim().is_empty() && !matches!(v.parse::<u16>(), Ok(1..)))
        {
            self.errors
                .push("POSTGRES_PORT must be an integer from 1 to 65535.".into());
        }
        if self.present("DB_TYPE") && actual_pg != pg {
            self.warnings.push("DATABASE_URL overrides the conflicting DB_TYPE. Check that both containers use the same database.".into());
        }
        if !actual_pg && self.present("POSTGRES_PASSWORD") {
            self.warnings
                .push("POSTGRES_PASSWORD has no effect with SQLite.".into());
        }
        if self.role == Role::Viewer {
            if !actual_pg
                && url.is_none()
                && (self.present("DB_PATH") || self.present("BACKUP_PATH"))
            {
                let file = self
                    .values
                    .get("DB_PATH")
                    .filter(|v| !v.is_empty())
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| {
                        std::path::Path::new(
                            self.values
                                .get("BACKUP_PATH")
                                .map(String::as_str)
                                .unwrap_or("/data/backups"),
                        )
                        .join("telegram_backup.db")
                    });
                if !file.is_file() {
                    self.warnings.push("Viewer SQLite file not found. Check the backup database location and the archive mount.".into());
                }
            }
            if self.present("VIEWER_USERNAME") && !self.present("VIEWER_PASSWORD") {
                self.warnings
                    .push("Set VIEWER_PASSWORD with VIEWER_USERNAME.".into());
            }
            let oidc = [
                "OIDC_ISSUER",
                "OIDC_CLIENT_ID",
                "OIDC_CLIENT_SECRET",
                "OIDC_REDIRECT_URI",
            ];
            let set = |key: &str| self.values.get(key).is_some_and(|v| !v.trim().is_empty());
            let missing: Vec<&str> = oidc.into_iter().filter(|key| !set(key)).collect();
            // As in 9.x, an incomplete OIDC setup leaves SSO off and password login on.
            if !missing.is_empty()
                && self
                    .values
                    .iter()
                    .any(|(k, v)| k.starts_with("OIDC_") && !v.trim().is_empty())
            {
                self.warnings.push(format!(
                    "OIDC_* is set but incomplete, single sign-on is OFF; missing: {}",
                    missing.join(", ")
                ));
            }
            if missing.is_empty() && !(set("VIEWER_USERNAME") && set("VIEWER_PASSWORD")) {
                self.warnings.push(
                    "OIDC_* is set but single sign-on is OFF: it needs VIEWER_USERNAME and VIEWER_PASSWORD".into(),
                );
            }
        }
    }

    pub(super) fn validate(&mut self) -> Option<Config> {
        self.individual();
        self.relationships();
        // Reuse the typed parsers. Remove invalid inputs from a private
        // diagnostic copy only. A partial configuration is never returned.
        let mut checking = Env(self.values.clone());
        let moved = self.incomplete_accounts(&mut checking);
        let mut seen = BTreeSet::new();
        loop {
            match Config::parse(&checking, false, vec![]) {
                Ok(config) => {
                    self.warnings
                        .extend(config.warnings.iter().map(|s| (*s).to_owned()));
                    // The connection treats any other value as SQLite. Say so,
                    // and name the file, instead of refusing to start.
                    if let Some(kind) = self.values.get("DB_TYPE").filter(|v| !v.is_empty())
                        && !matches!(
                            kind.to_ascii_lowercase().as_str(),
                            "sqlite" | "postgres" | "postgresql"
                        )
                        && !self.present("DATABASE_URL")
                    {
                        let shown = if kind.trim() == kind {
                            kind.clone()
                        } else {
                            format!("{kind:?}")
                        };
                        let warning = format!(
                            "DB_TYPE={shown} is not sqlite or postgresql; using SQLite at {}.",
                            config.database_path.display()
                        );
                        self.warnings.push(warning);
                    }
                    if self.role == Role::Viewer && config.session_dir.is_dir() {
                        self.warnings.push(
                            "The viewer can see a session directory. Mount only the archive."
                                .into(),
                        );
                    }
                    if self.role == Role::Backup
                        && !config.listener.enable_listener
                        && self.values.get("EVENT_WEBHOOK_ENABLED").is_some_and(|v| {
                            matches!(boolean("EVENT_WEBHOOK_ENABLED", v, false), Ok(true))
                        })
                    {
                        self.warnings.push(
                            "EVENT_WEBHOOK_ENABLED needs ENABLE_LISTENER to deliver live events."
                                .into(),
                        );
                    }
                    return self.errors.is_empty().then_some(config);
                }
                Err(ConfigError::Invalid { name, reason }) => {
                    if !seen.insert(name.clone()) {
                        return None;
                    }
                    self.errors
                        .push(format!("{}: {reason}.", written(&name, &moved)));
                    let old = checking.0.len();
                    for key in name.split(", ") {
                        checking.0.remove(key);
                    }
                    if old == checking.0.len() {
                        if let Some(rest) = name.strip_prefix("TG_ACCOUNT_") {
                            // Missing fields or an undeclared account have no bad
                            // value to remove. Drop that account and keep checking
                            // the others, or every account if none is named.
                            let number: String =
                                rest.chars().take_while(char::is_ascii_digit).collect();
                            let prefix = format!("TG_ACCOUNT_{number}_");
                            checking
                                .0
                                .retain(|k, _| number.is_empty() || !k.starts_with(&prefix));
                            if old == checking.0.len() {
                                checking.0.retain(|k, _| !k.starts_with("TG_ACCOUNT_"));
                            }
                        } else if name.starts_with("TELEGRAM_PROXY_") {
                            // A missing companion setting has no value to remove.
                            checking.0.retain(|k, _| !k.starts_with("TELEGRAM_PROXY_"));
                        } else {
                            return None;
                        }
                    }
                }
                Err(e) => {
                    self.errors.push(e.to_string());
                    return None;
                }
            }
        }
    }
}
