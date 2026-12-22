use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::env::{Env, boolean, integer};
use crate::filters::FILTER_NAMES;
use crate::{AccountFilters, Config, ConfigError, Ids, Result};

/// Environment position only. Resolve the archive account by identity after login.
#[derive(Clone)]
pub struct AccountConfig {
    pub index: usize,
    pub api_id: Option<i64>,
    pub api_hash: Option<String>,
    pub phone: Option<String>,
    pub label: String,
    pub session_name: String,
    pub session_path: PathBuf,
    pub filters: AccountFilters,
}

impl fmt::Debug for AccountConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountConfig")
            .field("index", &self.index)
            .finish_non_exhaustive()
    }
}

pub struct AccountScopedConfig<'a> {
    pub base: &'a Config,
    pub account: &'a AccountConfig,
    pub filters: AccountFilters,
}

impl std::ops::Deref for AccountScopedConfig<'_> {
    type Target = AccountFilters;
    fn deref(&self) -> &Self::Target {
        &self.filters
    }
}

/// A purge must be backed by an exact entry in this account's input.
/// Resolved filters, folder memberships and previous sweeps cannot supply it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExactExclusion(i64);

impl ExactExclusion {
    pub fn id(self) -> i64 {
        self.0
    }
}

#[derive(Default)]
pub struct ExactMediaSkips(Ids);

impl ExactMediaSkips {
    pub fn contains(&self, chat: i64) -> bool {
        self.0.contains(&chat)
    }
    pub fn chats(&self) -> impl Iterator<Item = i64> + '_ {
        self.0.iter().copied()
    }
}

impl AccountConfig {
    pub fn exact_media_skips(&self, completed: &[i64]) -> ExactMediaSkips {
        ExactMediaSkips(
            completed
                .iter()
                .copied()
                .filter(|id| self.filters.skip_media_chat_ids.contains(id))
                .collect(),
        )
    }

    pub fn exact_exclusion(&self, id: i64, kind: crate::ChatKind) -> Option<ExactExclusion> {
        self.filters
            .explicitly_excluded(id, kind)
            .then_some(ExactExclusion(id))
    }
}

impl AccountScopedConfig<'_> {
    pub fn should_download_media_for_chat(&self, chat_id: i64) -> bool {
        self.base.media.download_media && !self.skip_media_chat_ids.contains(&chat_id)
    }

    pub fn normalize_filter_ids(&mut self, existing: &Ids) -> (usize, usize) {
        let (c, u) = self.filters.normalize_filter_ids(existing);
        let (tc, tu) = self.base.skip_topic_ids.normalize(existing);
        (c + tc, u + tu)
    }
}

type Fields<'a> = BTreeMap<&'a str, &'a str>;

const REQUIRED: [&str; 3] = ["API_ID", "API_HASH", "PHONE_NUMBER"];

/// Each declared account's settings and each account's filter overrides,
/// by the number as written.
type Settings<'a> = (BTreeMap<usize, Fields<'a>>, BTreeMap<usize, Fields<'a>>);

fn settings(env: &Env) -> Result<Settings<'_>> {
    let mut declared = BTreeMap::<usize, Fields>::new();
    let mut overrides = BTreeMap::<usize, Fields>::new();
    for (key, value) in &env.0 {
        let Some(rest) = key.strip_prefix("TG_ACCOUNT_") else {
            continue;
        };
        let invalid = || ConfigError::invalid(key, "unrecognized account variable");
        let (number, suffix) = rest.split_once('_').ok_or_else(invalid)?;
        if number.starts_with('0') || !number.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        let index = number.parse::<usize>().map_err(|_| invalid())?;
        let fields = if FILTER_NAMES.contains(&suffix) {
            &mut overrides
        } else if REQUIRED.contains(&suffix) || matches!(suffix, "LABEL" | "SESSION_NAME") {
            &mut declared
        } else {
            return Err(invalid());
        };
        let value = value.trim();
        if !value.is_empty() {
            fields.entry(index).or_default().insert(suffix, value);
        }
    }
    Ok((declared, overrides))
}

/// An account's SESSION_NAME, or the name 9.x gives it by default.
fn account_session_name(index: usize, fields: &Fields, legacy: &str) -> String {
    fields
        .get("SESSION_NAME")
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            if index == 1 {
                legacy.to_owned()
            } else {
                format!("telegram_backup_account{index}")
            }
        })
}

/// Every file one account's session uses: the native store, and the 9.x
/// files beside it with their write-ahead logs.
pub(crate) struct SessionFiles {
    store: PathBuf,
    legacy: Vec<PathBuf>,
}

impl SessionFiles {
    fn new(dir: &Path, session_name: &str) -> Result<Self> {
        // Telethon reads `x` and `x.session` as one file, and the native
        // store drops the suffix the same way, so they are one session.
        // The same rule as ta-telegram's `telethon::store_dir`.
        let mut store = crate::session_join(dir, session_name);
        if let Some(name) = store.file_name().and_then(|name| name.to_str()) {
            store = match name.strip_suffix(".session") {
                Some(base) if base.chars().all(|c| c == '.') => {
                    store.with_file_name(format!("{name}.store"))
                }
                Some(base) => store.with_file_name(base),
                None => store,
            };
        }
        let store = crate::absolute(store)?;
        // 9.x keeps `<name>.session`, `.session.authenticated` and
        // `.session.bak` beside each account. Another account's store must
        // not sit on one of them.
        let configured = crate::absolute(crate::session_join(dir, session_name))?;
        let mut legacy = [".session", ".session.authenticated", ".session.bak"].map(|suffix| {
            let mut path = configured.clone().into_os_string();
            path.push(suffix);
            PathBuf::from(path)
        });
        // A name ending in `.session` is Telethon's live file itself.
        if store != configured {
            legacy[0] = configured.clone();
        }
        // The import also reads each file's write-ahead log.
        let legacy = legacy
            .iter()
            .flat_map(|path| {
                let mut wal = path.clone().into_os_string();
                wal.push("-wal");
                [path.clone(), PathBuf::from(wal)]
            })
            .collect();
        Ok(Self { store, legacy })
    }

    /// Two accounts share a session when either store is one of the
    /// other's files.
    fn clashes(&self, other: &Self) -> bool {
        self.store == other.store
            || self.legacy.contains(&other.store)
            || other.legacy.contains(&self.store)
    }
}

/// A session name for account `index` in the private diagnostic copy
/// whose files clash with no other account's.
pub(crate) fn unused_session_name(env: &Env, index: usize) -> String {
    let mut name = format!("tg-archive-check-{index}");
    if let Ok((dir, others)) = other_sessions(env, index) {
        while SessionFiles::new(&dir, &name)
            .is_ok_and(|mine| others.iter().any(|other| mine.clashes(other)))
        {
            name.push('x');
        }
    }
    name
}

fn other_sessions(env: &Env, index: usize) -> Result<(PathBuf, Vec<SessionFiles>)> {
    let (dir, legacy) = crate::session_location(env)?;
    let (declared, _) = settings(env)?;
    let others = declared
        .iter()
        .filter(|&(&other, _)| other != index)
        .map(|(&other, fields)| account_session_name(other, fields, &legacy))
        .filter(|name| crate::session_name_problem(&dir, name).is_none())
        .filter_map(|name| SessionFiles::new(&dir, &name).ok())
        .collect();
    Ok((dir, others))
}

pub(crate) fn parse_accounts(
    env: &Env,
    legacy: &AccountConfig,
    dir: &Path,
) -> Result<(Vec<AccountConfig>, bool)> {
    let (declared, mut overrides) = settings(env)?;
    let indexed = !declared.is_empty();
    for (expected, actual) in (1..).zip(declared.keys()) {
        if expected != *actual {
            return Err(ConfigError::invalid(
                format!("TG_ACCOUNT_{expected}_API_ID"),
                "missing account, indexes must be contiguous starting at 1",
            ));
        }
    }
    let mut phones = BTreeMap::new();
    let mut sessions = Vec::<(SessionFiles, usize)>::new();
    let mut accounts = vec![];
    for (index, fields) in declared {
        let name = |suffix: &str| format!("TG_ACCOUNT_{index}_{suffix}");
        let missing: Vec<_> = REQUIRED
            .iter()
            .filter(|&&k| !fields.contains_key(k))
            .map(|k| name(k))
            .collect();
        if !missing.is_empty() {
            return Err(ConfigError::invalid(
                missing.join(", "),
                "missing required settings",
            ));
        }
        let id = integer(&name("API_ID"), fields["API_ID"])?;
        let phone = fields["PHONE_NUMBER"];
        if let Some(owner) = phones.insert(phone, index) {
            return Err(ConfigError::invalid(
                format!("{}, TG_ACCOUNT_{owner}_PHONE_NUMBER", name("PHONE_NUMBER")),
                "duplicate phone number",
            ));
        }
        let session_name = account_session_name(index, &fields, &legacy.session_name);
        if let Some(problem) = crate::session_name_problem(dir, &session_name) {
            return Err(ConfigError::invalid(name("SESSION_NAME"), problem));
        }
        let files = SessionFiles::new(dir, &session_name)?;
        let clash = sessions
            .iter()
            .find(|(other, _)| files.clashes(other))
            .map(|&(_, owner)| owner);
        sessions.push((files, index));
        if let Some(owner) = clash {
            return Err(ConfigError::invalid(
                format!("{}, TG_ACCOUNT_{owner}_SESSION_NAME", name("SESSION_NAME")),
                "accounts resolve to the same session file",
            ));
        }
        accounts.push(AccountConfig {
            index,
            api_id: Some(id),
            api_hash: Some(fields["API_HASH"].to_owned()),
            phone: Some(phone.to_owned()),
            label: fields
                .get("LABEL")
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    if index == 1 {
                        "default".into()
                    } else {
                        format!("account{index}")
                    }
                }),
            session_path: crate::session_join(dir, &session_name),
            session_name,
            filters: AccountFilters::default(),
        });
    }
    if !indexed {
        if let Some(problem) = crate::session_name_problem(dir, &legacy.session_name) {
            return Err(ConfigError::invalid("SESSION_NAME", problem));
        }
        accounts.push(legacy.clone());
    }
    if let Some(orphan) = overrides.keys().find(|&&idx| idx > accounts.len()) {
        return Err(ConfigError::invalid(
            format!("TG_ACCOUNT_{orphan}_*"),
            "filter override for an undeclared account",
        ));
    }
    for (name, folders) in legacy.filters.folder_settings() {
        let suffix = name.strip_prefix("GLOBAL_").unwrap_or(name);
        if !folders.is_empty()
            && accounts
                .iter()
                .filter(|a| {
                    !overrides
                        .get(&a.index)
                        .is_some_and(|v| v.contains_key(suffix))
                })
                .count()
                > 1
        {
            return Err(ConfigError::invalid(
                name,
                "folder IDs are account-specific, set indexed overrides for all but one account",
            ));
        }
    }
    for account in &mut accounts {
        account.filters = legacy.filters.scoped(
            account.index,
            &overrides.remove(&account.index).unwrap_or_default(),
        )?;
    }
    Ok((accounts, indexed))
}

#[derive(Clone)]
pub enum TelegramProxy {
    Socks5 {
        addr: String,
        port: u16,
        rdns: bool,
        auth: Option<(String, String)>,
    },
    MtProxy {
        addr: String,
        port: u16,
        secret: String,
    },
}

impl fmt::Debug for TelegramProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Socks5 { rdns, .. } => f
                .debug_struct("socks5")
                .field("rdns", rdns)
                .finish_non_exhaustive(),
            Self::MtProxy { .. } => f.debug_struct("mtproxy").finish_non_exhaustive(),
        }
    }
}

impl TelegramProxy {
    /// Randomized intermediate transport strips exactly one dd prefix.
    pub fn mtproxy_transport_secret(&self) -> Option<String> {
        match self {
            Self::MtProxy { secret, .. } => Some(format!("dd{secret}")),
            _ => None,
        }
    }

    pub(crate) fn parse(env: &Env) -> Result<Option<Self>> {
        let kind = env.trimmed("TELEGRAM_PROXY_TYPE").to_lowercase();
        let addr = env.trimmed("TELEGRAM_PROXY_ADDR").to_owned();
        let raw_port = env.trimmed("TELEGRAM_PROXY_PORT");
        let user = env.trimmed("TELEGRAM_PROXY_USERNAME");
        let password = env.trimmed("TELEGRAM_PROXY_PASSWORD");
        let secret = env.trimmed("TELEGRAM_PROXY_SECRET").to_lowercase();
        if [kind.as_str(), &addr, raw_port, user, password, &secret]
            .iter()
            .all(|v| v.is_empty())
        {
            return Ok(None);
        }
        let missing: Vec<_> = [
            "TELEGRAM_PROXY_TYPE",
            "TELEGRAM_PROXY_ADDR",
            "TELEGRAM_PROXY_PORT",
        ]
        .into_iter()
        .filter(|k| env.trimmed(k).is_empty())
        .collect();
        if !missing.is_empty() {
            return Err(ConfigError::invalid(
                missing.join(", "),
                "missing required proxy settings",
            ));
        }
        if !matches!(kind.as_str(), "socks5" | "mtproxy") {
            return Err(ConfigError::invalid(
                "TELEGRAM_PROXY_TYPE",
                "expected socks5 or mtproxy",
            ));
        }
        let port = integer("TELEGRAM_PROXY_PORT", raw_port)?;
        if !(1..=65535).contains(&port) {
            return Err(ConfigError::invalid(
                "TELEGRAM_PROXY_PORT",
                "expected port 1 through 65535",
            ));
        }
        let port = port as u16;
        let rdns = boolean(
            "TELEGRAM_PROXY_RDNS",
            env.trimmed("TELEGRAM_PROXY_RDNS"),
            false,
        )?;
        let auth = "TELEGRAM_PROXY_USERNAME, TELEGRAM_PROXY_PASSWORD";
        let key = "TELEGRAM_PROXY_SECRET";
        if kind == "mtproxy" {
            if secret.is_empty() {
                return Err(ConfigError::invalid(key, "required for MTProxy"));
            }
            if !user.is_empty() || !password.is_empty() {
                return Err(ConfigError::invalid(auth, "invalid for MTProxy"));
            }
            if rdns {
                return Err(ConfigError::invalid(
                    "TELEGRAM_PROXY_RDNS",
                    "must be false for MTProxy",
                ));
            }
            if secret.len() > 32 && secret.starts_with("ee") {
                return Err(ConfigError::invalid(key, "FakeTLS secrets are unsupported"));
            }
            let bare = if secret.len() == 34 {
                secret.strip_prefix("dd").unwrap_or(&secret)
            } else {
                &secret
            };
            if bare.len() != 32 || !bare.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(ConfigError::invalid(
                    key,
                    "expected 32 hexadecimal characters optionally prefixed by dd",
                ));
            }
            Ok(Some(Self::MtProxy {
                addr,
                port,
                secret: bare.to_owned(),
            }))
        } else {
            if !secret.is_empty() {
                return Err(ConfigError::invalid(key, "invalid for SOCKS5"));
            }
            if user.is_empty() != password.is_empty() {
                return Err(ConfigError::invalid(auth, "must both be set together"));
            }
            Ok(Some(Self::Socks5 {
                addr,
                port,
                rdns,
                auth: (!user.is_empty()).then(|| (user.into(), password.into())),
            }))
        }
    }
}

#[cfg(test)]
mod session_tests {
    use super::*;

    // Every file the conflict check knows for one name, as a sibling name.
    fn kinds(dir: &Path, name: &str) -> Vec<String> {
        let files = SessionFiles::new(dir, name).unwrap();
        std::iter::once(&files.store)
            .chain(&files.legacy)
            .map(|path| path.file_name().unwrap().to_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn a_stand_in_session_avoids_every_file_another_account_uses() {
        let dir = Path::new("/sessions");
        let kinds = kinds(dir, "tg-archive-check-1");
        assert!(kinds.len() > 4, "{kinds:?}");
        for kind in kinds {
            let env = Env(BTreeMap::from(
                [
                    ("SESSION_DIR", "/sessions"),
                    ("TG_ACCOUNT_1_API_ID", "1"),
                    ("TG_ACCOUNT_1_SESSION_NAME", ".."),
                    ("TG_ACCOUNT_2_API_ID", "2"),
                    ("TG_ACCOUNT_2_SESSION_NAME", &kind),
                ]
                .map(|(k, v)| (k.to_owned(), v.to_owned())),
            ));
            let other = SessionFiles::new(dir, &kind).unwrap();
            // The blind stand-in does clash, so this check can fail.
            let blind = SessionFiles::new(dir, "tg-archive-check-1").unwrap();
            assert!(blind.clashes(&other), "{kind}");
            let chosen = unused_session_name(&env, 1);
            let mine = SessionFiles::new(dir, &chosen).unwrap();
            assert!(!mine.clashes(&other), "{kind} -> {chosen}");
        }
    }
}
