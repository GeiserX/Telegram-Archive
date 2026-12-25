//! Lazy Archive-TG configuration. Call [Config::from_env] at startup,
//! then [Config::validate_credentials] only for Telegram operations. Use
//! [Config::for_account] for capture decisions, including legacy account 1.
//! Diagnostics contain field names and counts, never configured secrets.
#![forbid(unsafe_code)]

mod accounts;
pub mod cron;
/// Numeric syntax shared with the command line.
pub mod decimal;
mod env;

/// Read resolved defaults after calling `Config::from_env`.
pub mod environment {
    pub use crate::env::{first_var, var, var_os};

    /// Load dotenv defaults before validating launch arguments, without opening storage.
    pub fn load() -> crate::Result<()> {
        crate::env::Env::process().map(|_| ())
    }
}
mod filters;
mod listener;
mod media;
mod services;
pub mod v10;
mod viewer;

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::{fs, io};

pub use accounts::{
    AccountConfig, AccountScopedConfig, ExactExclusion, ExactMediaSkips, TelegramProxy,
};

/// Parse a `BACKOFF_*_SECONDS` setting into a finite, non-overflowing duration.
/// Shared by v10 config validation and the Telegram retry loop so `config check`
/// and runtime agree on values like `1e300`.
pub fn parse_backoff_seconds(raw: &str) -> Option<std::time::Duration> {
    raw.trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .and_then(|v| std::time::Duration::try_from_secs_f64(v.max(0.0)).ok())
}
pub use env::dotenv_disabled;
use env::{Env, integer};
pub use filters::{
    AccountFilters, CaptureDecision, ChatKind, ChatType, FolderIncludeSnapshot, Scope, TopicSkips,
    normalize_chat_ids,
};
pub use listener::{DeletionMode, ListenerConfig};
pub use media::MediaConfig;
pub use services::{EventWebhook, Transcription};
pub use viewer::{
    PushMode, VIEWER_AUTH_UNCONFIGURED_WARNING, ViewerConfig, viewer_auth_configured,
};

pub type Ids = BTreeSet<i64>;
pub type Result<T> = std::result::Result<T, ConfigError>;

#[derive(Debug, Clone, thiserror::Error)]
pub enum ConfigError {
    #[error("{name}: {reason}")]
    Invalid { name: String, reason: &'static str },
    #[error("Configuration filesystem error ({0})")]
    Io(io::ErrorKind),
    #[error("Cannot create the folder {}: {kind}.{}", .path.display(), owner_hint(.kind))]
    Folder { path: PathBuf, kind: io::ErrorKind },
}

/// The user that needs access to the folders of the archive.
pub fn process_user() -> String {
    #[cfg(unix)]
    return format!(
        " This process runs as UID {}. The backup container expects UID 1000.",
        rustix::process::geteuid().as_raw()
    );
    #[cfg(not(unix))]
    String::new()
}

fn owner_hint(kind: &io::ErrorKind) -> String {
    if *kind != io::ErrorKind::PermissionDenied {
        return String::new();
    }
    process_user()
        + " For a folder mounted in the container, run on the host: sudo chown -R 1000:1000 <folder>"
}

impl ConfigError {
    fn invalid(name: impl Into<String>, reason: &'static str) -> Self {
        Self::Invalid {
            name: name.into(),
            reason,
        }
    }
}

impl From<io::Error> for ConfigError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd)]
pub enum LogLevel {
    NotSet,
    Debug,
    Info,
    Warning,
    Error,
    Critical,
}

#[derive(Clone)]
pub struct Config {
    pub api_id: Option<i64>,
    pub api_hash: Option<String>,
    pub phone: Option<String>,
    pub backup_path: PathBuf,
    pub media_path: PathBuf,
    /// THUMBNAIL_CACHE_DIR, read as the viewer reads it.
    pub thumbnail_cache: Option<PathBuf>,
    pub database_path: PathBuf,
    database_options: std::collections::BTreeMap<&'static str, String>,
    pub session_dir: PathBuf,
    pub session_name: String,
    pub session_path: PathBuf,
    pub accounts: Vec<AccountConfig>,
    pub indexed_accounts: bool,
    pub telegram_proxy: Option<TelegramProxy>,
    pub telegram_device_model: String,
    pub log_level: LogLevel,
    pub log_chat_titles: bool,
    pub media: MediaConfig,
    pub batch_size: i64,
    pub checkpoint_interval: i64,
    pub database_timeout: f64,
    pub filters: AccountFilters,
    pub whitelist_resolve_dialog_limit: i64,
    pub exclude_delete_existing: bool,
    pub skip_topic_ids: TopicSkips,
    pub sync_deletions_edits: bool,
    pub sync_deletions_edits_days: f64,
    pub sync_deletions_edits_older_per_run: i64,
    pub verify_media: bool,
    pub fill_gaps: bool,
    pub gap_threshold: i64,
    pub listener: ListenerConfig,
    pub event_webhook: EventWebhook,
    pub transcription: Transcription,
    pub follow_chat_migrations: bool,
    pub deduplicate_media: bool,
    pub viewer: ViewerConfig,
    /// Nonfatal startup diagnostics for the caller to emit after logging setup.
    pub warnings: Vec<&'static str>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("account_count", &self.accounts.len())
            .field("indexed_accounts", &self.indexed_accounts)
            .field("warnings", &self.warnings)
            .finish_non_exhaustive()
    }
}

// Lexical abspath, including for paths that do not exist yet. Session names
// are joined later and deliberately take no part in path normalization.
// 9.x appends `.session` to the name as a string. Unless the name ends in a
// file name, that lands inside a directory (`name/`) or changes how the path
// resolves (`.`, `..`), and no store path could sit beside the file.
// An empty name is refused too: 9.x then used `<dir>/.session`, which no
// store path can sit beside.
pub(crate) const FILE_NAME: &str = "must end in a file name";

/// Join a session name to its folder as Python's `os.path.join` does. On
/// Windows, `Path::join` replaces the folder with a drive-relative name such
/// as `C:work`, while Python keeps a folder on the same drive.
pub(crate) fn session_join(dir: &Path, name: &str) -> PathBuf {
    if cfg!(windows)
        && let Some(joined) = dir.to_str().and_then(|dir| join_same_drive(dir, name))
    {
        return PathBuf::from(joined);
    }
    dir.join(name)
}

/// `ntpath.join(dir, name)` when `name` is relative to the drive of `dir`.
/// Returns `None` for every other case, where `Path::join` already agrees.
/// Pure string logic, so it is tested on every platform.
pub(crate) fn join_same_drive(dir: &str, name: &str) -> Option<String> {
    fn drive(path: &str) -> Option<&str> {
        let bytes = path.as_bytes();
        (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':').then(|| &path[..2])
    }
    let name_drive = drive(name)?;
    let rest = &name[2..];
    if rest.starts_with(['\\', '/']) || !drive(dir)?.eq_ignore_ascii_case(name_drive) {
        return None;
    }
    // Python keeps the drive letter as the name writes it.
    let mut joined = format!("{name_drive}{}", &dir[2..]);
    if joined.len() > 2 && !joined.ends_with(['\\', '/']) {
        joined.push('\\');
    }
    joined.push_str(rest);
    Some(joined)
}

/// The name as written must end in a file name too: under a verbatim
/// `\\?\` folder, `Path::join` drops a final `.` and resolves `..`.
pub(crate) fn name_shape_problem(name: &str, windows: bool) -> Option<&'static str> {
    let name = if windows {
        &name[windows_drive_len(name)..]
    } else {
        name
    };
    let last = name
        .rsplit(|c| c == '/' || (windows && c == '\\'))
        .next()
        .unwrap_or("");
    matches!(last, "" | "." | "..").then_some(FILE_NAME)
}

pub(crate) const LOCK_NAME: &str =
    "must not name a session lock file (.tg-archive.lock or .tg-archive.import.lock)";

/// Why `name` cannot name a session store in `dir`, if it cannot. Judge the
/// joined path, not the name, so a drive prefix or separator in the name
/// cannot hide what the store path really ends in.
pub(crate) fn session_name_problem(dir: &Path, name: &str) -> Option<&'static str> {
    name_shape_problem(name, cfg!(windows))
        .or_else(|| store_name_problem(&session_join(dir, name).to_string_lossy(), cfg!(windows)))
}

/// The rule on a joined store path, read with Windows rules when `windows`
/// is set. Pure string logic, so the Windows cases are tested everywhere.
pub(crate) fn store_name_problem(joined: &str, windows: bool) -> Option<&'static str> {
    let path = if windows {
        &joined[windows_drive_len(joined)..]
    } else {
        joined
    };
    let last = path
        .rsplit(|c| c == '/' || (windows && c == '\\'))
        .next()
        .unwrap_or("");
    if matches!(last, "" | "." | "..") {
        return Some(FILE_NAME);
    }
    // Windows drops trailing dots and spaces from a name when it resolves a
    // path, except in a verbatim `\\?\` path. A name that is all dots and
    // spaces then resolves to the folder itself.
    let trimmed = windows && !joined.starts_with(r"\\?\");
    if trimmed && last.trim_end_matches(['.', ' ']).is_empty() {
        return Some(FILE_NAME);
    }
    // The process lock is `.tg-archive.lock` in the session folder, and v10
    // first starts queue on `.tg-archive.import.lock` there. The store of `x`
    // and of `x.session` is `x`, so either spelling would put the store on a
    // lock file. Compare without case for case-insensitive file systems.
    let store = last.strip_suffix(".session").unwrap_or(last);
    let store = if trimmed {
        store.trim_end_matches(['.', ' '])
    } else {
        store
    };
    if store.eq_ignore_ascii_case(".tg-archive.lock")
        || store.eq_ignore_ascii_case(".tg-archive.import.lock")
    {
        return Some(LOCK_NAME);
    }
    None
}

/// The session folder and the single-account SESSION_NAME, as [`Config`]
/// reads them.
pub(crate) fn session_location(env: &Env) -> Result<(PathBuf, String)> {
    let dir = match env.get("SESSION_DIR") {
        Some(v) => absolute(v)?,
        None => absolute(
            backup_path(env.get("BACKUP_PATH"))?
                .parent()
                .unwrap_or(Path::new(""))
                .join("session"),
        )?,
    };
    let name = env.get("SESSION_NAME").unwrap_or("telegram_backup");
    Ok((dir, name.to_owned()))
}

/// THUMBNAIL_CACHE_DIR as the backup and the viewer both read it: trimmed,
/// and unset when empty. Both then write and read the same cache.
pub fn thumbnail_cache(value: Option<&str>) -> Option<PathBuf> {
    value
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

/// Resolve the archive root even for commands that run before full validation.
pub fn backup_path(value: Option<&str>) -> Result<PathBuf> {
    absolute(value.unwrap_or("/data/backups"))
}

fn absolute(path: impl AsRef<Path>) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for part in std::env::current_dir()?.join(path).components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => (),
            _ => out.push(part),
        }
    }
    Ok(out)
}

fn database_path(env: &Env, backup: &Path) -> Result<PathBuf> {
    const FILE: &str = "telegram_backup.db";
    if !env.raw("DATABASE_PATH").is_empty() {
        absolute(env.raw("DATABASE_PATH"))
    } else if !env.raw("DATABASE_DIR").is_empty() {
        absolute(Path::new(env.raw("DATABASE_DIR")).join(FILE))
    } else if !env.raw("DB_PATH").is_empty() {
        absolute(env.raw("DB_PATH"))
    } else {
        Ok(backup.join(FILE))
    }
}

fn create_dirs(
    backup: &Path,
    session: &Path,
    database: &Path,
    media: &Path,
    download: bool,
) -> Result<()> {
    let create = |path: &Path| {
        fs::create_dir_all(path).map_err(|e| ConfigError::Folder {
            path: path.to_owned(),
            kind: e.kind(),
        })
    };
    create(backup)?;
    create(session)?;
    if let Some(parent) = database.parent() {
        create(parent)?;
    }
    if download {
        create(media)?;
    }
    Ok(())
}

impl Config {
    /// Resolved connection fields include dotenv defaults. Do not log values.
    pub fn database_option(&self, key: &str) -> Option<&str> {
        self.database_options.get(key).map(String::as_str)
    }

    /// Read the process environment on every call. Discover the nearest .env
    /// from the working directory once and create storage directories.
    pub fn from_env() -> Result<Self> {
        if let Some(config) = Self::installed(v10::Role::Backup)? {
            config.ensure_directories()?;
            return Ok(config.clone());
        }
        let (env, warnings) = Env::process()?;
        Self::parse(&env, true, warnings)
    }

    /// Resolve process and dotenv settings without preparing capture directories.
    /// The viewer initializes only the storage its selected database needs.
    pub fn viewer_from_env() -> Result<Self> {
        if let Some(config) = Self::installed(v10::Role::Viewer)? {
            return Ok(config.clone());
        }
        let (env, warnings) = Env::process()?;
        Self::parse(&env, false, warnings)
    }

    /// The installed snapshot. It holds one program's typed settings only,
    /// so the other program gets an error instead of the wrong values.
    fn installed(role: v10::Role) -> Result<Option<&'static Self>> {
        match v10::startup() {
            Some(loaded) if loaded.report.role != role => Err(ConfigError::invalid(
                "configuration",
                "the installed settings were loaded for the other program",
            )),
            loaded => Ok(loaded.and_then(v10::Loaded::config)),
        }
    }

    /// Parse only the supplied values. Does not read dotenv or create directories.
    pub fn from_map<K: AsRef<str>, V: AsRef<str>>(
        values: impl IntoIterator<Item = (K, V)>,
    ) -> Result<Self> {
        let env = Env(values
            .into_iter()
            .map(|(k, v)| (k.as_ref().to_owned(), v.as_ref().to_owned()))
            .collect());
        Self::parse(&env, false, vec![])
    }

    fn parse(env: &Env, create: bool, mut warnings: Vec<&'static str>) -> Result<Self> {
        let api_id = match env.trimmed("TELEGRAM_API_ID") {
            "" => None,
            v => Some(integer("TELEGRAM_API_ID", v)?),
        };
        let backup_path = backup_path(env.get("BACKUP_PATH"))?;
        let media = MediaConfig::parse(env, &mut warnings)?;
        let batch_size = env.int("BATCH_SIZE", 100)?;
        let checkpoint_interval = env.int("CHECKPOINT_INTERVAL", 1)?.max(1);
        let database_timeout = env.float("DATABASE_TIMEOUT", 60.).unwrap_or(60.);
        let filters = AccountFilters::parse(env)?;
        let whitelist_resolve_dialog_limit = env.int("WHITELIST_RESOLVE_DIALOG_LIMIT", 1000)?;
        let exclude_delete_existing = env.flag("EXCLUDE_DELETE_EXISTING", false)?;
        let skip_topic_ids = TopicSkips::parse(env.raw("SKIP_TOPIC_IDS"))?;
        let telegram_proxy = TelegramProxy::parse(env)?;
        let telegram_device_model = match env.trimmed("TELEGRAM_DEVICE_MODEL") {
            "" => "Telegram Archive",
            v => v,
        }
        .to_owned();
        let log_level = match env.raw("LOG_LEVEL").to_uppercase().as_str() {
            "NOTSET" => LogLevel::NotSet,
            "DEBUG" => LogLevel::Debug,
            "WARN" | "WARNING" => LogLevel::Warning,
            "ERROR" => LogLevel::Error,
            "CRITICAL" | "FATAL" => LogLevel::Critical,
            _ => LogLevel::Info,
        };
        let log_chat_titles = env.flag("LOG_CHAT_TITLES", false)?;
        let (session_dir, session_name) = session_location(env)?;
        let legacy = AccountConfig {
            index: 1,
            api_id,
            api_hash: env.get("TELEGRAM_API_HASH").map(str::to_owned),
            phone: env.get("TELEGRAM_PHONE").map(str::to_owned),
            label: "default".into(),
            session_path: session_join(&session_dir, &session_name),
            session_name,
            filters,
        };
        let (accounts, indexed_accounts) = accounts::parse_accounts(env, &legacy, &session_dir)?;
        let database_path = database_path(env, &backup_path)?;
        let media_path = backup_path.join("media");
        if create {
            create_dirs(
                &backup_path,
                &session_dir,
                &database_path,
                &media_path,
                media.download_media,
            )?;
        }
        Ok(Self {
            api_id,
            api_hash: legacy.api_hash,
            phone: legacy.phone,
            backup_path,
            media_path,
            thumbnail_cache: thumbnail_cache(env.get("THUMBNAIL_CACHE_DIR")),
            database_path,
            database_options: [
                "DATABASE_URL",
                "DB_TYPE",
                "POSTGRES_HOST",
                "POSTGRES_USER",
                "POSTGRES_PASSWORD",
                "POSTGRES_PORT",
                "POSTGRES_DB",
            ]
            .into_iter()
            .filter_map(|key| env.get(key).map(|v| (key, v.to_owned())))
            .collect(),
            session_dir,
            session_name: legacy.session_name,
            session_path: legacy.session_path,
            accounts,
            indexed_accounts,
            telegram_proxy,
            telegram_device_model,
            log_level,
            log_chat_titles,
            media,
            batch_size,
            checkpoint_interval,
            database_timeout,
            filters: legacy.filters,
            whitelist_resolve_dialog_limit,
            exclude_delete_existing,
            skip_topic_ids,
            sync_deletions_edits: env.flag("SYNC_DELETIONS_EDITS", false)?,
            sync_deletions_edits_days: env.float("SYNC_DELETIONS_EDITS_DAYS", 0.)?.max(0.),
            sync_deletions_edits_older_per_run: env
                .int("SYNC_DELETIONS_EDITS_OLDER_PER_RUN", 0)?
                .max(0),
            verify_media: env.flag("VERIFY_MEDIA", false)?,
            fill_gaps: env.flag("FILL_GAPS", false)?,
            gap_threshold: env.int("GAP_THRESHOLD", 50)?,
            listener: ListenerConfig::parse(env)?,
            event_webhook: EventWebhook::parse(env, &mut warnings)?,
            transcription: Transcription::parse(env, &mut warnings)?,
            follow_chat_migrations: env.flag("FOLLOW_CHAT_MIGRATIONS", false)?,
            deduplicate_media: env.flag("DEDUPLICATE_MEDIA", true)?,
            viewer: ViewerConfig::parse(env, &mut warnings)?,
            warnings,
        })
    }

    pub fn ensure_directories(&self) -> Result<()> {
        create_dirs(
            &self.backup_path,
            &self.session_dir,
            &self.database_path,
            &self.media_path,
            self.media.download_media,
        )
    }

    pub fn validate_credentials(&self) -> Result<()> {
        if self.indexed_accounts
            || (self.api_id.unwrap_or_default() != 0
                && self.api_hash.as_ref().is_some_and(|s| !s.is_empty())
                && self.phone.as_ref().is_some_and(|s| !s.is_empty()))
        {
            return Ok(());
        }
        Err(ConfigError::invalid(
            "TELEGRAM_API_ID, TELEGRAM_API_HASH, TELEGRAM_PHONE",
            "missing required Telegram credentials",
        ))
    }

    pub fn account(&self, index: usize) -> Option<&AccountConfig> {
        self.accounts.get(index.checked_sub(1)?)
    }
    pub fn filters_for(&self, index: usize) -> Option<&AccountFilters> {
        Some(&self.account(index)?.filters)
    }
    pub fn for_account(&self, index: usize) -> Option<AccountScopedConfig<'_>> {
        let account = self.account(index)?;
        Some(AccountScopedConfig {
            base: self,
            account,
            filters: account.filters.clone(),
        })
    }
    /// Global decision before account overrides. Workers should call the
    /// corresponding method on the view returned by [Self::for_account].
    pub fn should_backup_chat(&self, id: i64, kind: ChatKind) -> bool {
        self.filters.should_backup_chat(id, kind)
    }

    pub fn should_download_media_for_chat(&self, id: i64) -> bool {
        self.media.download_media && !self.filters.skip_media_chat_ids.contains(&id)
    }
    pub fn should_skip_topic(&self, chat: i64, topic: Option<i64>) -> bool {
        self.skip_topic_ids.should_skip_topic(chat, topic)
    }
    pub fn normalize_filter_ids(&mut self, existing: &Ids) -> (usize, usize) {
        let (c, u) = self.filters.normalize_filter_ids(existing);
        let (tc, tu) = self.skip_topic_ids.normalize(existing);
        (c + tc, u + tu)
    }
}

/// Client metadata without a Telegram dependency. The caller supplies the
/// running OS and application version, which can differ from this crate's.
pub struct TelegramClientSettings<'a> {
    pub device_model: &'a str,
    pub system_version: String,
    pub app_version: &'a str,
    pub lang_code: &'static str,
    pub system_lang_code: &'static str,
    pub flood_sleep_threshold: u32,
    pub proxy: Option<&'a TelegramProxy>,
}

impl Config {
    pub fn telegram_client_settings<'a>(
        &'a self,
        system: &str,
        release: &str,
        app_version: &'a str,
    ) -> TelegramClientSettings<'a> {
        let release = release.split('-').next().unwrap_or_default();
        let system_version = format!("{system} {release}");
        TelegramClientSettings {
            device_model: &self.telegram_device_model,
            system_version: match system_version.trim() {
                "" => "Unknown",
                v => v,
            }
            .to_owned(),
            app_version,
            lang_code: "en",
            system_lang_code: "en",
            flood_sleep_threshold: 0,
            proxy: self.telegram_proxy.as_ref(),
        }
    }

    /// Redacted messages for capture processes, independent of the logging backend.
    /// Each has the level 9.16.0 gives it.
    pub fn summary(&self) -> Vec<(LogLevel, String)> {
        let mut lines = vec![(LogLevel::Info, "Configuration loaded successfully".into())];
        if self.indexed_accounts {
            lines.push((
                LogLevel::Info,
                format!(
                    "Multi-account capture with {} configured accounts",
                    self.accounts.len()
                ),
            ));
        }
        if self.indexed_accounts {
            for account in &self.accounts {
                if account.filters.whitelist_mode() {
                    lines.push((
                        LogLevel::Info,
                        format!(
                            "WHITELIST restricts account {} to {} chats",
                            account.index,
                            account.filters.chat_ids.len()
                        ),
                    ));
                }
            }
        } else if self.filters.whitelist_mode() {
            lines.push((
                LogLevel::Info,
                format!(
                    "WHITELIST restricts capture to {} chats",
                    self.filters.chat_ids.len()
                ),
            ));
        }
        if self.sync_deletions_edits {
            let days = self.sync_deletions_edits_window();
            lines.push((
                LogLevel::Warning,
                if days > 0. {
                    format!("SYNC_DELETIONS_EDITS checks the last {days} days")
                } else {
                    "SYNC_DELETIONS_EDITS checks ALL messages".into()
                },
            ));
            let budget = self.sync_deletions_edits_older_budget();
            if budget > 0 {
                lines.push((
                    LogLevel::Warning,
                    format!("SYNC_DELETIONS_EDITS_OLDER_PER_RUN={budget}"),
                ));
            }
        }
        if self.log_chat_titles {
            lines.push((
                LogLevel::Warning,
                "LOG_CHAT_TITLES enabled - chat titles will appear in the backup progress log, and a channel's title and id in the listener's too-long replay warning".into(),
            ));
        }
        if self.verify_media {
            lines.push((LogLevel::Info, "VERIFY_MEDIA enabled".into()));
        }
        if self.media.parallel_download_enabled {
            lines.push((
                LogLevel::Info,
                format!(
                    "PARALLEL_DOWNLOAD enabled with {} connections",
                    self.media.parallel_download_connections
                ),
            ));
        }
        if self.transcription.enabled {
            let status = if self.transcription.url.is_empty() {
                "no server configured"
            } else {
                "server configured"
            };
            lines.push((LogLevel::Info, format!("TRANSCRIPTION enabled, {status}")));
        } else {
            lines.push((LogLevel::Info, "TRANSCRIPTION disabled".into()));
        }
        if self.follow_chat_migrations {
            lines.push((LogLevel::Info, "FOLLOW_CHAT_MIGRATIONS enabled".into()));
        }
        if !self.viewer.display_chat_ids.is_empty() {
            lines.push((
                LogLevel::Info,
                format!(
                    "Viewer restricted to {} chats",
                    self.viewer.display_chat_ids.len()
                ),
            ));
        }
        if self.exclude_delete_existing {
            lines.push((
                LogLevel::Warning,
                "EXCLUDE_DELETE_EXISTING deletes excluded archive rows and files".into(),
            ));
        }
        if self.media.skip_media_delete_existing {
            lines.push((
                LogLevel::Info,
                "SKIP_MEDIA_DELETE_EXISTING deletes existing skipped media".into(),
            ));
        }
        if self.media.youtube_videos_delete_existing {
            lines.push(if self.media.download_youtube_videos {
                (LogLevel::Warning, "YOUTUBE_VIDEOS_DELETE_EXISTING ignored while DOWNLOAD_YOUTUBE_VIDEOS is enabled".into())
            } else {
                (LogLevel::Info, "YOUTUBE_VIDEOS_DELETE_EXISTING deletes saved YouTube previews".into())
            });
        }
        if let Some(proxy) = &self.telegram_proxy {
            lines.push((LogLevel::Info, format!("Telegram proxy enabled {proxy:?}")));
        }
        lines
    }

    /// Additional diagnostics only for a scheduler or standalone listener.
    pub fn listener_summary(&self) -> Vec<(LogLevel, String)> {
        let mut lines = vec![];
        let listener = &self.listener;
        if listener.enable_listener {
            lines.push((LogLevel::Info, format!(
                "ENABLE_LISTENER enabled, LISTEN_EDITS={}, LISTEN_NEW_MESSAGES={}, LISTEN_CHAT_ACTIONS={}",
                listener.listen_edits, listener.listen_new_messages, listener.listen_chat_actions
            )));
            let (level, deletions) = if !listener.listen_deletions {
                (LogLevel::Info, "LISTEN_DELETIONS=false, archive protected")
            } else if listener.deletion_mode == DeletionMode::Hard {
                (
                    LogLevel::Warning,
                    "LISTEN_DELETIONS enabled, DELETION_MODE=hard removes messages",
                )
            } else {
                (
                    LogLevel::Warning,
                    "LISTEN_DELETIONS enabled, DELETION_MODE=soft marks messages deleted",
                )
            };
            lines.push((level, deletions.into()));
            lines.push((
                LogLevel::Info,
                format!(
                    "Mass deletion protection limits {} deletions in {}s",
                    listener.mass_operation_threshold, listener.mass_operation_window_seconds
                ),
            ));
        }
        let hook = &self.event_webhook;
        if hook.enabled {
            // Never the URL: it can be a credential.
            let events: Vec<_> = hook.events.iter().map(String::as_str).collect();
            let restriction = match hook.chat_ids.len() {
                0 => String::new(),
                n => format!(", restricted to {n} chat(s)"),
            };
            lines.push((
                LogLevel::Info,
                format!(
                    "EVENT_WEBHOOK enabled - {} on {}{restriction}",
                    hook.method,
                    events.join(", ")
                ),
            ));
            if !listener.enable_listener {
                lines.push((
                    LogLevel::Warning,
                    "EVENT_WEBHOOK_ENABLED has no effect with ENABLE_LISTENER=false".into(),
                ));
            } else {
                if hook.events.contains("message_deleted") && !listener.listen_deletions {
                    lines.push((
                        LogLevel::Warning,
                        "message_deleted webhooks cannot fire with LISTEN_DELETIONS=false".into(),
                    ));
                }
                if hook.events.contains("message_edited") && !listener.listen_edits {
                    lines.push((
                        LogLevel::Warning,
                        "message_edited webhooks cannot fire with LISTEN_EDITS=false".into(),
                    ));
                }
                if hook.events.contains("message_new") && !listener.listen_new_messages {
                    lines.push((
                        LogLevel::Warning,
                        "message_new webhooks cannot fire with LISTEN_NEW_MESSAGES=false".into(),
                    ));
                }
            }
        }
        lines
    }
}

/// The length of the drive part of a Windows path, as Python's
/// `ntpath.splitdrive` finds it: `X:`, a `\\server\share` or
/// `\\?\UNC\server\share` root, or a device such as `\\?\X:` or `\\.\X:`.
/// Either slash counts. A root with a missing part is all drive.
fn windows_drive_len(path: &str) -> usize {
    let b = path.as_bytes();
    let sep = |i: usize| matches!(b.get(i), Some(b'\\' | b'/'));
    if sep(0) && sep(1) {
        let unc = b.len() >= 8
            && b[2] == b'?'
            && sep(3)
            && b[4..7].eq_ignore_ascii_case(b"UNC")
            && sep(7);
        let next = |from: usize| (from..b.len()).find(|&i| sep(i));
        let Some(first) = next(if unc { 8 } else { 2 }) else {
            return b.len();
        };
        return next(first + 1).unwrap_or(b.len());
    }
    // A rooted path such as `\:x` has no drive.
    if sep(0) {
        return 0;
    }
    // `X:`, where X is any one character, as in Python.
    let mut chars = path.chars();
    match (chars.next(), chars.next()) {
        (Some(first), Some(':')) => first.len_utf8() + 1,
        _ => 0,
    }
}

#[cfg(test)]
mod join_tests {
    use super::join_same_drive;

    // Expected values are Python's `ntpath.join(dir, name)`.
    #[test]
    fn a_drive_relative_session_name_stays_in_its_folder_as_in_python() {
        for (dir, name, python) in [
            (r"C:\data\session", "C:work", r"C:\data\session\work"),
            (r"C:\data\session", "c:work", r"c:\data\session\work"),
            (r"c:\data\session", "C:work", r"C:\data\session\work"),
            (r"C:\data\session\", "C:work", r"C:\data\session\work"),
            (r"C:\", "C:work", r"C:\work"),
            ("C:/data/session", "C:work", r"C:/data/session\work"),
            (
                r"C:\data\session",
                r"C:sub\work",
                r"C:\data\session\sub\work",
            ),
        ] {
            assert_eq!(
                join_same_drive(dir, name).as_deref(),
                Some(python),
                "{dir} + {name}"
            );
        }
        // Path::join already matches Python for these.
        for (dir, name) in [
            (r"C:\data\session", "D:work"),
            (r"C:\data\session", r"C:\work"),
            (r"C:\data\session", "C:/work"),
            (r"C:\data\session", "work"),
            (r"\\server\share\s", "C:work"),
            ("/data/session", "C:work"),
        ] {
            assert_eq!(join_same_drive(dir, name), None, "{dir} + {name}");
        }
    }
}

#[cfg(test)]
mod store_name_tests {
    use super::{FILE_NAME, LOCK_NAME, store_name_problem};

    #[test]
    fn the_joined_path_decides_on_every_platform() {
        // What Windows `Path::join` gives for a drive-relative name.
        for (joined, problem) in [
            ("C:.tg-archive.lock", Some(LOCK_NAME)),
            ("C:.tg-archive.lock.session", Some(LOCK_NAME)),
            ("c:.TG-Archive.LOCK", Some(LOCK_NAME)),
            (r"C:\data\session\.tg-archive.lock", Some(LOCK_NAME)),
            (r"C:\data\session\.tg-archive.import.lock", Some(LOCK_NAME)),
            ("C:.TG-Archive.Import.Lock.session", Some(LOCK_NAME)),
            ("C:", Some(FILE_NAME)),
            ("C:.", Some(FILE_NAME)),
            ("C:..", Some(FILE_NAME)),
            (r"C:\data\session\", Some(FILE_NAME)),
            (r"C:\data\session\..", Some(FILE_NAME)),
            ("C:archive", None),
            (r"\\?\C:", Some(FILE_NAME)),
            (r"\\?\C:.tg-archive.lock", Some(FILE_NAME)),
            (r"\\.\C:.tg-archive.lock", Some(FILE_NAME)),
            (r"\\server\share", Some(FILE_NAME)),
            (r"\\?\UNC\server\share", Some(FILE_NAME)),
            ("//server/share", Some(FILE_NAME)),
            (r"\\server\share\", Some(FILE_NAME)),
            (r"\\?\C:\data\.tg-archive.lock", Some(LOCK_NAME)),
            (r"\\?\UNC\server\share\.tg-archive.lock", Some(LOCK_NAME)),
            (r"\\server\share\work", None),
            (r"\\?\C:\data\work", None),
            (r"\\?\UNC\server\share\work", None),
            // Expected values are Python's ntpath.splitdrive.
            (r"\:", None),
            (r"\:.tg-archive.lock", None),
            ("/:x", None),
            ("é:", Some(FILE_NAME)),
            ("é:.tg-archive.lock", Some(LOCK_NAME)),
            (r"é:\data\work", None),
            ("α:x", None),
            (r"C:\data\session\telegram_backup", None),
            // Windows drops trailing dots and spaces, except in verbatim paths.
            (r"C:\data\session\.tg-archive.lock.", Some(LOCK_NAME)),
            (r"C:\data\session\.tg-archive.lock .", Some(LOCK_NAME)),
            (r"C:\data\session\.tg-archive.lock.session", Some(LOCK_NAME)),
            (r"C:\data\session\.TG-Archive.LOCK. ", Some(LOCK_NAME)),
            // Only the 9.x lock name is reserved.
            (r"C:\data\session\.telegram-archive.lock", None),
            (r"\\?\C:\data\.tg-archive.lock.", None),
            (r"C:\data\session\.tg-archive.locks", None),
        ] {
            assert_eq!(store_name_problem(joined, true), problem, "{joined}");
        }
        // On POSIX a colon and a backslash are ordinary file name bytes.
        for (joined, problem) in [
            ("/data/session/C:.tg-archive.lock", None),
            (r"/data/session/a\.tg-archive.lock", None),
            ("/data/session/.tg-archive.lock", Some(LOCK_NAME)),
            ("/data/session/", Some(FILE_NAME)),
            ("/data/session/.", Some(FILE_NAME)),
            ("/data/session/..", Some(FILE_NAME)),
            ("/data/session/telegram_backup", None),
            // POSIX keeps trailing dots and spaces in a file name.
            ("/data/session/.tg-archive.lock.", None),
            ("/data/session/.tg-archive.lock ", None),
            ("/data/session/.telegram-archive.lock", None),
        ] {
            assert_eq!(store_name_problem(joined, false), problem, "{joined}");
        }
    }

    // On Windows the session folder joins as Python does, so a drive-relative
    // name lands inside the folder. The joined path must still be refused.
    #[test]
    fn drive_relative_names_are_judged_after_the_same_drive_join() {
        let dir = r"C:\data\session";
        for (name, problem) in [
            ("C:.tg-archive.lock", LOCK_NAME),
            ("C:.tg-archive.lock.session", LOCK_NAME),
            ("c:.TG-Archive.LOCK", LOCK_NAME),
            ("C:", FILE_NAME),
            ("C:.", FILE_NAME),
            ("C:..", FILE_NAME),
        ] {
            let joined = super::join_same_drive(dir, name).unwrap();
            assert_eq!(
                store_name_problem(&joined, true),
                Some(problem),
                "{name} -> {joined}"
            );
        }
        let joined = super::join_same_drive(dir, "C:work").unwrap();
        assert_eq!(store_name_problem(&joined, true), None);
    }

    #[test]
    fn a_name_windows_trims_to_nothing_is_refused() {
        for (joined, problem) in [
            (r"C:\data\session\...", Some(FILE_NAME)),
            (r"C:\data\session\. .", Some(FILE_NAME)),
            ("C:...", Some(FILE_NAME)),
            // Control: these keep a name, and their store is `.store`.
            (r"C:\data\session\.session", None),
            (r"C:\data\session\..session", None),
            // A verbatim path keeps trailing dots.
            (r"\\?\C:\data\session\...", None),
        ] {
            assert_eq!(store_name_problem(joined, true), problem, "{joined}");
        }
        assert_eq!(store_name_problem("/data/session/...", false), None);
    }

    #[test]
    fn the_name_as_written_must_end_in_a_file_name() {
        for (name, windows, problem) in [
            (".", true, Some(FILE_NAME)),
            ("..", true, Some(FILE_NAME)),
            (r"sub\.", true, Some(FILE_NAME)),
            ("C:..", true, Some(FILE_NAME)),
            ("telegram_backup", true, None),
            // Trailing dots stay for the joined check, which knows the folder.
            (".tg-archive.lock.", true, None),
            (r"sub\.", false, None),
            ("sub/.", false, Some(FILE_NAME)),
            ("telegram_backup", false, None),
        ] {
            assert_eq!(super::name_shape_problem(name, windows), problem, "{name}");
        }
    }

    // A verbatim folder makes `Path::join` drop `.` and resolve `..`, so the
    // joined path alone would end in the folder's own name.
    #[cfg(windows)]
    #[test]
    fn a_verbatim_folder_still_refuses_dot_names() {
        let dir = std::path::Path::new(r"\\?\C:\data\session");
        for name in [".", ".."] {
            assert_eq!(
                super::session_name_problem(dir, name),
                Some(FILE_NAME),
                "{name}"
            );
        }
        assert_eq!(super::session_name_problem(dir, "telegram_backup"), None);
    }
}
