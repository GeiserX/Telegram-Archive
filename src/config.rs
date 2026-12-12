//! Environment configuration, mirroring `telegram_archive/config.py`.
//!
//! Every flag keeps the documented Python vocabulary (`1/true/yes/on` and
//! `0/false/no/off`), and invalid numeric values fall back to the default for
//! viewer-facing knobs while backup credentials fail loudly.

use anyhow::{Result, bail};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use crate::util;

#[derive(Debug, Clone)]
pub struct TelegramProxy {
    pub kind: String,
    pub addr: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub secret: Option<String>,
    pub rdns: bool,
}

#[derive(Debug, Clone)]
pub struct AccountConfig {
    pub index: usize,
    pub api_id: Option<i32>,
    pub api_hash: Option<String>,
    pub phone: Option<String>,
    pub label: String,
    pub session_name: String,
    pub session_path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub api_id: Option<i32>,
    pub api_hash: Option<String>,
    pub phone: Option<String>,

    pub backup_path: PathBuf,
    pub media_path: PathBuf,
    pub database_path: PathBuf,
    pub database_timeout: f64,
    pub session_name: String,
    pub session_dir: PathBuf,
    pub session_path: PathBuf,

    pub download_media: bool,
    pub max_media_size_mb: i64,
    pub download_media_types: BTreeSet<String>,
    pub download_document_mime_types: BTreeSet<String>,
    pub download_document_mime_extensions: BTreeSet<String>,
    pub download_chat_description: bool,
    pub download_timeout_seconds: i64,
    pub media_flood_sleep_threshold: i64,
    pub dialog_flood_sleep_threshold: i64,
    /// Bounded FloodWait retries for one call/iterator without progress.
    /// Python reads `MAX_FLOOD_RETRIES` at import time (default 5).
    pub max_flood_retries: i64,
    /// A required wait longer than this aborts instead of sleeping.
    /// Python reads `MAX_FLOOD_WAIT_SECONDS` at import time (default 3600).
    pub max_flood_wait_seconds: i64,
    /// Exponential backoff floor: `min * 2^(retries-1)`. Python reads
    /// `BACKOFF_MIN_SECONDS` at import time (default 2.0).
    pub backoff_min_seconds: f64,
    /// Ceiling on the exponential backoff. Python reads
    /// `BACKOFF_MAX_SECONDS` at import time (default 300.0).
    pub backoff_max_seconds: f64,
    /// Short routine waits are only logged by iterators when the server wait
    /// reaches this many seconds (or retries > 1). Python reads
    /// `FLOOD_WAIT_LOG_THRESHOLD` at import time (default 10).
    pub flood_wait_log_threshold: i64,
    pub max_filename_bytes: usize,
    pub max_media_download_attempts: i64,
    /// Attempts per file per run before a refresh gives up. Python reads
    /// `MEDIA_REFRESH_MAX_ATTEMPTS` at import time, default 3, without a clamp.
    pub media_refresh_max_attempts: i64,
    /// Bound on one media-refresh round trip. Python reads
    /// `MEDIA_REFRESH_TIMEOUT_SECONDS` at import time, default 120, no clamp.
    pub media_refresh_timeout_seconds: i64,
    pub deduplicate_media: bool,
    pub download_youtube_videos: bool,
    pub youtube_videos_delete_existing: bool,

    pub parallel_download_enabled: bool,
    pub parallel_download_min_size_mb: i64,
    pub parallel_download_connections: i64,
    pub parallel_download_part_size_kb: i64,

    pub batch_size: usize,
    pub checkpoint_interval: usize,
    /// Force a partial-batch commit after this many seconds even when fewer
    /// than `BATCH_SIZE` messages accumulated. `0` disables the time bound.
    pub checkpoint_max_seconds: i64,
    /// Force a partial-batch commit after this many media bytes completed in
    /// the current batch. `0` disables the byte bound.
    pub checkpoint_max_media_mb: i64,
    /// Run one bounded pending-media drain before the dialog sweep and at
    /// batch/album boundaries, instead of only after the whole sweep.
    pub pending_media_drain_before_sweep: bool,
    /// Minimum seconds between two automatic pending drains. `0` keeps the
    /// drain at the end of the sweep only.
    pub pending_media_drain_interval_seconds: i64,
    /// Maximum rows one automatic (in-sweep) pending drain may touch.
    pub pending_media_drain_batch_limit: usize,
    /// Wall-clock budget for one pending drain. `0` means unbounded.
    pub pending_media_drain_max_seconds: i64,
    /// Before the message sweep, drain the whole eligible pending-media
    /// backlog oldest first. While it is non-empty the round does not sweep
    /// new messages. Off by default, preserving the historical flow until an
    /// operator explicitly enables it.
    pub media_backfill_first: bool,
    /// Wall-clock bound for one media-first backlog pass. `0` means the pass
    /// is bounded only by the capacity guard, run budget and queue itself.
    pub media_backfill_max_seconds: i64,
    /// Pause media downloads when the media filesystem has less than this
    /// many MiB available. `0` disables the reserve check. Default 512 MiB.
    pub media_disk_reserve_mb: i64,
    /// Stop media downloads after this many GiB in one backup run. `0`
    /// means no per-run cap. Default 64 GiB.
    pub media_run_budget_gb: i64,
    /// Allow `reconcile_media_skip_reasons` to clear historical `oversize`
    /// reasons when the size cap no longer explains them. Off by default:
    /// 4,400 such rows are ~863 GB and the audit asks for an explicit
    /// capacity decision before they become pending again.
    pub media_allow_oversize: bool,

    pub chat_ids: HashSet<i64>,
    pub whitelist_mode: bool,
    pub whitelist_resolve_dialog_limit: i64,
    pub chat_types: Vec<String>,
    pub global_include_ids: HashSet<i64>,
    pub global_exclude_ids: HashSet<i64>,
    pub private_include_ids: HashSet<i64>,
    pub private_exclude_ids: HashSet<i64>,
    pub groups_include_ids: HashSet<i64>,
    pub groups_exclude_ids: HashSet<i64>,
    pub channels_include_ids: HashSet<i64>,
    pub channels_exclude_ids: HashSet<i64>,
    pub global_include_folder_ids: HashSet<i64>,
    pub private_include_folder_ids: HashSet<i64>,
    pub groups_include_folder_ids: HashSet<i64>,
    pub channels_include_folder_ids: HashSet<i64>,
    pub priority_chat_ids: Vec<i64>,
    pub skip_media_chat_ids: HashSet<i64>,
    pub skip_media_delete_existing: bool,
    pub exclude_delete_existing: bool,
    pub skip_topic_ids: HashMap<i64, HashSet<i64>>,
    pub display_chat_ids: HashSet<i64>,

    pub deletion_mode: String,
    pub enable_listener: bool,
    pub listen_new_messages: bool,
    pub listen_new_messages_media: bool,
    pub listen_edits: bool,
    pub listen_deletions: bool,
    pub listen_reactions: bool,
    pub listen_chat_actions: bool,
    pub listen_albums: bool,
    pub reaction_debounce_seconds: f64,
    pub reaction_resweep_days: i64,
    pub reaction_resweep_max_per_chat: i64,
    pub reaction_resweep_batch_delay_seconds: f64,
    pub mass_operation_threshold: i64,
    pub mass_operation_window_seconds: i64,
    pub mass_operation_buffer_delay: f64,
    pub follow_chat_migrations: bool,

    pub sync_deletions_edits: bool,
    pub sync_deletions_edits_days: f64,
    pub sync_deletions_edits_older_per_run: i64,
    pub verify_media: bool,
    pub fill_gaps: bool,
    pub gap_threshold: i64,

    pub schedule: String,
    pub log_level: String,
    pub log_chat_titles: bool,
    /// Liveness file the scheduler rewrites every 30 s for
    /// `scripts/healthcheck_backup.py`. Python defaults to
    /// `/tmp/telegram-archive.heartbeat`.
    pub heartbeat_file: String,

    pub telegram_proxy: Option<TelegramProxy>,
    pub telegram_device_model: String,
    pub accounts: Vec<AccountConfig>,

    pub event_webhook_enabled: bool,
    pub event_webhook_url: String,
    pub event_webhook_method: String,
    pub event_webhook_headers: HashMap<String, String>,
    pub event_webhook_events: BTreeSet<String>,
    pub event_webhook_chat_ids: HashSet<i64>,
    pub event_webhook_body_template: String,

    pub transcription_enabled: bool,
    pub transcription_url: String,
    pub transcription_api_key: String,
    pub transcription_preset: String,
    pub transcription_provider: String,
    pub transcription_model: String,
    pub transcription_hotwords: String,
    pub transcription_language: String,
    pub transcription_callback_url: String,
    pub transcription_webhook_secret: String,
    pub transcription_max_upload_mb: i64,
    pub transcription_types: BTreeSet<String>,
    pub transcription_priority_chat_ids: Vec<i64>,
    pub transcription_backfill_per_run: i64,
    pub transcription_drain_interval_minutes: i64,
    pub transcription_ask_rate_limit: i64,
    pub transcription_ask_max_open: i64,
    pub transcription_max_seconds: i64,
    pub transcription_diarize: bool,

    pub viewer_username: String,
    pub viewer_password: String,
    pub auth_session_days: i64,
    pub viewer_timezone: String,
    pub show_stats: bool,
    pub stats_calculation_hour: u32,
    pub push_notifications: String,
    pub vapid_private_key: String,
    pub vapid_public_key: String,
    pub vapid_contact: String,
    pub enable_notifications: bool,

    pub display_port: u16,
    pub trust_proxy_headers: bool,
    pub secure_cookies: bool,
    pub viewer_default_theme: String,
    pub viewer_chat_background: String,
    pub media_open_cmd: String,
    pub media_open_path_cmd: String,

    pub oidc_issuer: String,
    pub oidc_client_id: String,
    pub oidc_client_secret: String,
    pub oidc_redirect_url: String,
    pub oidc_scopes: String,
    pub oidc_username_claim: String,
    pub oidc_admin_users: HashSet<String>,
    pub oidc_user_map: HashMap<String, String>,
    pub oidc_default_access: String,
    pub oidc_auto_create: bool,
}

/// The include-filter scope one `*_INCLUDE_FOLDER_IDS` variable drives.
///
/// Mirrors Python's four `AccountFilters` folder buckets: a folder configured
/// for one scope only widens that scope's allow-list, never another's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderScope {
    Global,
    Private,
    Groups,
    Channels,
}

impl FolderScope {
    pub const ALL: [FolderScope; 4] = [
        FolderScope::Global,
        FolderScope::Private,
        FolderScope::Groups,
        FolderScope::Channels,
    ];
}

/// One dialog filter's explicit peer lists, resolved to marked chat ids.
///
/// `exclude_ids` is carried only so the admission rules can state explicitly
/// that it is never applied: the folder ids are allow-lists, and Telegram's
/// `exclude_peers` only prunes the folder's own category matches. Python's
/// `folder_utils.FolderPeers` likewise stores just the pinned∪include union.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderPeers {
    pub folder_id: i64,
    pub pinned_ids: HashSet<i64>,
    pub include_ids: HashSet<i64>,
    pub exclude_ids: HashSet<i64>,
}

/// The four `*_INCLUDE_FOLDER_IDS` values, parsed from the environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderIncludeRequests {
    pub global: HashSet<i64>,
    pub private: HashSet<i64>,
    pub groups: HashSet<i64>,
    pub channels: HashSet<i64>,
}

impl FolderIncludeRequests {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            global: cfg.global_include_folder_ids.clone(),
            private: cfg.private_include_folder_ids.clone(),
            groups: cfg.groups_include_folder_ids.clone(),
            channels: cfg.channels_include_folder_ids.clone(),
        }
    }

    pub fn ids(&self, scope: FolderScope) -> &HashSet<i64> {
        match scope {
            FolderScope::Global => &self.global,
            FolderScope::Private => &self.private,
            FolderScope::Groups => &self.groups,
            FolderScope::Channels => &self.channels,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.global.is_empty()
            && self.private.is_empty()
            && self.groups.is_empty()
            && self.channels.is_empty()
    }

    /// Every configured folder id, for the "not among this account's folders"
    /// count. Counts duplicates once, matching Python's set union.
    pub fn all_ids(&self) -> HashSet<i64> {
        self.global
            .iter()
            .chain(self.private.iter())
            .chain(self.groups.iter())
            .chain(self.channels.iter())
            .copied()
            .collect()
    }
}

/// The marked chat ids admitted through `*_INCLUDE_FOLDER_IDS`, per scope.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderIncludeChatIds {
    pub global: HashSet<i64>,
    pub private: HashSet<i64>,
    pub groups: HashSet<i64>,
    pub channels: HashSet<i64>,
}

impl FolderIncludeChatIds {
    pub fn resolve(folders: &[FolderPeers], requests: &FolderIncludeRequests) -> Self {
        Self {
            global: resolve_include_folder_chat_ids(folders, requests, FolderScope::Global),
            private: resolve_include_folder_chat_ids(folders, requests, FolderScope::Private),
            groups: resolve_include_folder_chat_ids(folders, requests, FolderScope::Groups),
            channels: resolve_include_folder_chat_ids(folders, requests, FolderScope::Channels),
        }
    }

    pub fn ids(&self, scope: FolderScope) -> &HashSet<i64> {
        match scope {
            FolderScope::Global => &self.global,
            FolderScope::Private => &self.private,
            FolderScope::Groups => &self.groups,
            FolderScope::Channels => &self.channels,
        }
    }

    pub fn admits(&self, scope: FolderScope, chat_id: i64) -> bool {
        self.ids(scope).contains(&chat_id)
    }
}

/// Union the explicit peers of every configured folder into the ids admitted
/// for one scope.
///
/// Only `pinned_peers` + `include_peers` count (Telegram category flags cannot
/// be evaluated for a chat that is not archived yet). `exclude_peers` are
/// deliberately not subtracted: the folder id is an allow-list for admission,
/// so an excluded peer is simply not added by that folder. Unknown folder ids
/// contribute nothing.
pub fn resolve_include_folder_chat_ids(
    folders: &[FolderPeers],
    requests: &FolderIncludeRequests,
    scope: FolderScope,
) -> HashSet<i64> {
    let requested = requests.ids(scope);
    if requested.is_empty() {
        return HashSet::new();
    }
    let mut admitted = HashSet::new();
    for folder in folders {
        if requested.contains(&folder.folder_id) {
            admitted.extend(folder.pinned_ids.iter().copied());
            admitted.extend(folder.include_ids.iter().copied());
        }
    }
    admitted
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let backup_path = util::backup_path();
        let media_path = backup_path.join("media");
        let database_path = util::database_path();

        let api_id = match util::env_opt("TELEGRAM_API_ID") {
            Some(raw) => match raw.trim().parse::<i32>() {
                Ok(id) => Some(id),
                Err(_) => bail!(
                    "TELEGRAM_API_ID must be the numeric API ID from https://my.telegram.org/apps"
                ),
            },
            None => None,
        };

        let session_name = util::env_str("SESSION_NAME", "telegram_backup");
        let session_dir = util::session_dir();
        let session_path = session_dir.join(&session_name);

        let chat_ids = util::parse_id_list(&util::env_str("CHAT_IDS", ""))
            .into_iter()
            .collect::<HashSet<_>>();
        let whitelist_mode = !chat_ids.is_empty();
        let chat_types_raw =
            std::env::var("CHAT_TYPES").unwrap_or_else(|_| "private,groups,channels".into());
        let mut chat_types = Vec::new();
        for part in chat_types_raw.split(',') {
            let part = part.trim().to_lowercase();
            if !part.is_empty() {
                chat_types.push(part);
            }
        }

        let accounts = parse_accounts(&session_name, &session_dir);

        let log_level = util::env_str("LOG_LEVEL", "INFO")
            .to_uppercase()
            .replace("WARN", "WARNING");
        let viewer_timezone = {
            let raw = util::env_str("VIEWER_TIMEZONE", "Europe/Madrid");
            if raw.parse::<chrono_tz::Tz>().is_ok() {
                raw
            } else {
                "UTC".to_string()
            }
        };
        let stats_hour = util::env_int("STATS_CALCULATION_HOUR", 3);
        let stats_calculation_hour = if (0..=23).contains(&stats_hour) {
            stats_hour as u32
        } else {
            3
        };

        let event_webhook_url = util::env_str("EVENT_WEBHOOK_URL", "").trim().to_string();
        let event_webhook_requested = util::env_bool("EVENT_WEBHOOK_ENABLED", false);
        let event_webhook_method = util::env_str("EVENT_WEBHOOK_METHOD", "POST")
            .trim()
            .to_uppercase();
        let headers_raw = std::env::var("EVENT_WEBHOOK_HEADERS").unwrap_or_default();
        let events_raw = util::env_str("EVENT_WEBHOOK_EVENTS", "");
        let chat_ids_raw = util::env_str("EVENT_WEBHOOK_CHAT_IDS", "");

        let parsed_headers = crate::telegram::event_webhook::parse_headers(&headers_raw);
        let mut parsed_events = BTreeSet::new();
        for event in events_raw.split(',') {
            let event = event.trim().to_lowercase();
            if !event.is_empty() {
                parsed_events.insert(event);
            }
        }
        let events_valid = if events_raw.trim().is_empty() {
            true
        } else {
            !parsed_events.is_empty()
                && parsed_events.iter().all(|event| {
                    crate::telegram::event_webhook::VALID_EVENTS.contains(&event.as_str())
                })
        };
        let parsed_chat_ids = parse_strict_id_set(&chat_ids_raw);

        let mut webhook_error = None;
        let parsed_url = url::Url::parse(&event_webhook_url).ok();
        if event_webhook_requested {
            if !parsed_url.as_ref().is_some_and(|url| {
                matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
            }) {
                webhook_error =
                    Some("EVENT_WEBHOOK_URL must be an http:// or https:// URL with a hostname");
            } else if !matches!(event_webhook_method.as_str(), "POST" | "PUT") {
                webhook_error = Some("EVENT_WEBHOOK_METHOD must be POST or PUT");
            } else if parsed_headers.is_none() {
                webhook_error = Some(
                    "EVENT_WEBHOOK_HEADERS must be a JSON object of string values or KEY=VALUE lines",
                );
            } else if !events_valid {
                webhook_error = Some(
                    "EVENT_WEBHOOK_EVENTS entries must be message_edited and/or message_deleted",
                );
            } else if parsed_chat_ids.is_none() {
                webhook_error =
                    Some("EVENT_WEBHOOK_CHAT_IDS must be comma-separated integer chat ids");
            }
        }
        if let Some(message) = webhook_error {
            // Name the variable and format; never the value (URLs and headers
            // may be capability secrets).
            tracing::warn!("{message} - event webhook disabled");
        }
        let event_webhook_enabled = event_webhook_requested && webhook_error.is_none();

        // Python leaves the sub-options at their defaults unless the master
        // flag is on; only then does it parse and validate them.
        let mut event_webhook_headers = HashMap::new();
        if event_webhook_enabled {
            event_webhook_headers = parsed_headers.unwrap_or_default();
            if !event_webhook_headers
                .keys()
                .any(|key| key.eq_ignore_ascii_case("content-type"))
            {
                event_webhook_headers.insert(
                    "Content-Type".to_string(),
                    "application/json; charset=utf-8".to_string(),
                );
            }
        }
        let mut event_webhook_events = BTreeSet::new();
        if event_webhook_enabled && !parsed_events.is_empty() {
            event_webhook_events = parsed_events;
        } else {
            event_webhook_events.extend(
                crate::telegram::event_webhook::VALID_EVENTS
                    .iter()
                    .map(|event| (*event).to_string()),
            );
        }
        let event_webhook_chat_ids = if event_webhook_enabled {
            parsed_chat_ids.unwrap_or_default()
        } else {
            HashSet::new()
        };

        let transcription_url = util::env_str("TRANSCRIPTION_URL", "").trim().to_string();
        let transcription_enabled = util::env_bool("TRANSCRIPTION_ENABLED", true)
            && (transcription_url.is_empty()
                || transcription_url.starts_with("http://")
                || transcription_url.starts_with("https://"));
        let transcription_preset = {
            let raw = util::env_str("TRANSCRIPTION_PRESET", "auto");
            if ["lite", "fast", "best", "fusion", "auto"].contains(&raw.as_str()) {
                raw
            } else {
                "auto".to_string()
            }
        };
        let transcription_provider = {
            let raw = util::env_str("TRANSCRIPTION_PROVIDER", "auto").to_lowercase();
            if [
                "auto",
                "akou",
                "openai",
                "deepgram",
                "assemblyai",
                "elevenlabs",
            ]
            .contains(&raw.as_str())
            {
                raw
            } else {
                "auto".to_string()
            }
        };
        let transcription_types = {
            let raw = util::env_str("TRANSCRIPTION_TYPES", "");
            let mut out = BTreeSet::new();
            for part in raw.split(',') {
                let part = part.trim().to_lowercase();
                if !part.is_empty() {
                    out.insert(part);
                }
            }
            if out.is_empty() {
                out.insert("voice".to_string());
            }
            out
        };

        let push_raw = util::env_str("PUSH_NOTIFICATIONS", "basic").to_lowercase();
        let push_notifications = if ["off", "basic", "full"].contains(&push_raw.as_str()) {
            push_raw
        } else {
            "basic".to_string()
        };

        let proxy = parse_proxy()?;

        let enable_listener = util::env_bool("ENABLE_LISTENER", true);
        // Python: `os.getenv("SCHEDULE") or ("0 3 * * *" if enable_listener
        // else "0 */6 * * *")` — empty means "use the default" too.
        let schedule = {
            let raw = util::env_str("SCHEDULE", "");
            if raw.is_empty() {
                if enable_listener {
                    "0 3 * * *".to_string()
                } else {
                    "0 */6 * * *".to_string()
                }
            } else {
                raw
            }
        };
        let download_document_mime_types: BTreeSet<String> =
            util::env_str("DOWNLOAD_DOCUMENT_MIME_TYPES", "")
                .split(',')
                .map(normalize_configured_mime)
                .filter(|mime| !mime.is_empty())
                .collect();
        // Python derives the filename fallback from `mimetypes
        // .guess_all_extensions` over the configured MIME types; this build
        // carries the fixed table instead of the host MIME database.
        let download_document_mime_extensions: BTreeSet<String> = download_document_mime_types
            .iter()
            .flat_map(|mime| {
                document_mime_extensions(mime)
                    .iter()
                    .map(|extension| (*extension).to_string())
            })
            .collect();

        let config = Self {
            api_id,
            api_hash: util::env_opt("TELEGRAM_API_HASH"),
            phone: util::env_opt("TELEGRAM_PHONE"),

            backup_path: backup_path.clone(),
            media_path,
            database_path,
            database_timeout: util::env_float("DATABASE_TIMEOUT", 60.0),
            session_name,
            session_dir,
            session_path,

            download_media: util::env_bool("DOWNLOAD_MEDIA", true),
            max_media_size_mb: util::env_int("MAX_MEDIA_SIZE_MB", 100),
            download_media_types: util::env_str("DOWNLOAD_MEDIA_TYPES", "")
                .split(',')
                .map(|s| s.trim().to_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            download_document_mime_types,
            download_document_mime_extensions,
            download_chat_description: util::env_bool("DOWNLOAD_CHAT_DESCRIPTION", false),
            download_timeout_seconds: util::env_int("DOWNLOAD_TIMEOUT_SECONDS", 3600),
            media_flood_sleep_threshold: util::env_int("MEDIA_FLOOD_SLEEP_THRESHOLD", 60),
            dialog_flood_sleep_threshold: util::env_int("DIALOG_FLOOD_SLEEP_THRESHOLD", 60),
            max_flood_retries: util::env_int("MAX_FLOOD_RETRIES", 5),
            max_flood_wait_seconds: util::env_int("MAX_FLOOD_WAIT_SECONDS", 3600),
            backoff_min_seconds: util::env_float("BACKOFF_MIN_SECONDS", 2.0),
            backoff_max_seconds: util::env_float("BACKOFF_MAX_SECONDS", 300.0),
            flood_wait_log_threshold: util::env_int("FLOOD_WAIT_LOG_THRESHOLD", 10),
            max_filename_bytes: util::env_int("MEDIA_MAX_FILENAME_BYTES", 143).max(16) as usize,
            max_media_download_attempts: util::env_int("MEDIA_MAX_DOWNLOAD_ATTEMPTS", 5),
            media_refresh_max_attempts: util::env_int("MEDIA_REFRESH_MAX_ATTEMPTS", 3),
            media_refresh_timeout_seconds: util::env_int("MEDIA_REFRESH_TIMEOUT_SECONDS", 120),
            deduplicate_media: util::env_bool("DEDUPLICATE_MEDIA", true),
            download_youtube_videos: util::env_bool("DOWNLOAD_YOUTUBE_VIDEOS", false),
            youtube_videos_delete_existing: util::env_bool("YOUTUBE_VIDEOS_DELETE_EXISTING", false),

            parallel_download_enabled: util::env_bool("PARALLEL_DOWNLOAD_ENABLED", false),
            parallel_download_min_size_mb: util::env_int("PARALLEL_DOWNLOAD_MIN_SIZE_MB", 20)
                .max(1),
            parallel_download_connections: (util::env_int("PARALLEL_DOWNLOAD_CONNECTIONS", 4)
                .clamp(2, 8)),
            parallel_download_part_size_kb: parse_part_size_kb(),

            batch_size: util::env_int("BATCH_SIZE", 100).max(1) as usize,
            checkpoint_interval: util::env_int("CHECKPOINT_INTERVAL", 1).max(1) as usize,
            checkpoint_max_seconds: util::env_int("CHECKPOINT_MAX_SECONDS", 300).max(0),
            checkpoint_max_media_mb: util::env_int("CHECKPOINT_MAX_MEDIA_MB", 512).max(0),
            pending_media_drain_before_sweep: util::env_bool(
                "PENDING_MEDIA_DRAIN_BEFORE_SWEEP",
                true,
            ),
            pending_media_drain_interval_seconds: util::env_int(
                "PENDING_MEDIA_DRAIN_INTERVAL_SECONDS",
                3600,
            )
            .max(0),
            pending_media_drain_batch_limit: util::env_int("PENDING_MEDIA_DRAIN_BATCH_LIMIT", 10)
                .clamp(1, 1000) as usize,
            pending_media_drain_max_seconds: util::env_int("PENDING_MEDIA_DRAIN_MAX_SECONDS", 300)
                .max(0),
            media_backfill_first: util::env_bool("MEDIA_BACKFILL_FIRST", false),
            media_backfill_max_seconds: util::env_int("MEDIA_BACKFILL_MAX_SECONDS", 0).max(0),
            media_disk_reserve_mb: util::env_int("MEDIA_DISK_RESERVE_MB", 512).max(0),
            media_run_budget_gb: util::env_int("MEDIA_RUN_BUDGET_GB", 64).max(0),
            media_allow_oversize: util::env_bool("MEDIA_ALLOW_OVERSIZE", false),

            chat_ids,
            whitelist_mode,
            whitelist_resolve_dialog_limit: util::env_int("WHITELIST_RESOLVE_DIALOG_LIMIT", 1000),
            chat_types,
            global_include_ids: id_set("GLOBAL_INCLUDE_CHAT_IDS", "INCLUDE_CHAT_IDS"),
            global_exclude_ids: id_set("GLOBAL_EXCLUDE_CHAT_IDS", "EXCLUDE_CHAT_IDS"),
            private_include_ids: id_set("PRIVATE_INCLUDE_CHAT_IDS", ""),
            private_exclude_ids: id_set("PRIVATE_EXCLUDE_CHAT_IDS", ""),
            groups_include_ids: id_set("GROUPS_INCLUDE_CHAT_IDS", ""),
            groups_exclude_ids: id_set("GROUPS_EXCLUDE_CHAT_IDS", ""),
            channels_include_ids: id_set("CHANNELS_INCLUDE_CHAT_IDS", ""),
            channels_exclude_ids: id_set("CHANNELS_EXCLUDE_CHAT_IDS", ""),
            global_include_folder_ids: id_set("GLOBAL_INCLUDE_FOLDER_IDS", "INCLUDE_FOLDER_IDS"),
            private_include_folder_ids: id_set("PRIVATE_INCLUDE_FOLDER_IDS", ""),
            groups_include_folder_ids: id_set("GROUPS_INCLUDE_FOLDER_IDS", ""),
            channels_include_folder_ids: id_set("CHANNELS_INCLUDE_FOLDER_IDS", ""),
            priority_chat_ids: util::parse_id_list(&util::env_str("PRIORITY_CHAT_IDS", "")),
            skip_media_chat_ids: id_set("SKIP_MEDIA_CHAT_IDS", ""),
            skip_media_delete_existing: util::env_bool("SKIP_MEDIA_DELETE_EXISTING", false),
            exclude_delete_existing: util::env_bool("EXCLUDE_DELETE_EXISTING", false),
            skip_topic_ids: util::parse_topic_skip_list(&util::env_str("SKIP_TOPIC_IDS", "")),
            display_chat_ids: id_set("DISPLAY_CHAT_IDS", ""),

            deletion_mode: {
                let raw = util::env_str("DELETION_MODE", "soft").to_lowercase();
                if ["soft", "hard"].contains(&raw.as_str()) {
                    raw
                } else {
                    "soft".to_string()
                }
            },
            enable_listener,
            listen_new_messages: util::env_bool("LISTEN_NEW_MESSAGES", true),
            listen_new_messages_media: util::env_bool("LISTEN_NEW_MESSAGES_MEDIA", true),
            listen_edits: util::env_bool("LISTEN_EDITS", true),
            listen_deletions: util::env_bool("LISTEN_DELETIONS", false),
            listen_reactions: util::env_bool("LISTEN_REACTIONS", true),
            listen_chat_actions: util::env_bool("LISTEN_CHAT_ACTIONS", true),
            listen_albums: true,
            reaction_debounce_seconds: util::env_float("REACTION_DEBOUNCE_SECONDS", 2.0),
            reaction_resweep_days: util::env_int("REACTION_RESWEEP_DAYS", 0),
            reaction_resweep_max_per_chat: util::env_int("REACTION_RESWEEP_MAX_PER_CHAT", 500),
            reaction_resweep_batch_delay_seconds: util::env_float(
                "REACTION_RESWEEP_BATCH_DELAY_SECONDS",
                2.0,
            ),
            mass_operation_threshold: util::env_int("MASS_OPERATION_THRESHOLD", 10).max(1),
            mass_operation_window_seconds: util::env_int("MASS_OPERATION_WINDOW_SECONDS", 30)
                .max(1),
            mass_operation_buffer_delay: util::env_float("MASS_OPERATION_BUFFER_DELAY", 2.0),
            follow_chat_migrations: util::env_bool("FOLLOW_CHAT_MIGRATIONS", false),

            sync_deletions_edits: util::env_bool("SYNC_DELETIONS_EDITS", false),
            sync_deletions_edits_days: util::env_float("SYNC_DELETIONS_EDITS_DAYS", 0.0).max(0.0),
            sync_deletions_edits_older_per_run: util::env_int(
                "SYNC_DELETIONS_EDITS_OLDER_PER_RUN",
                0,
            )
            .max(0),
            verify_media: util::env_bool("VERIFY_MEDIA", false),
            fill_gaps: util::env_bool("FILL_GAPS", false),
            gap_threshold: util::env_int("GAP_THRESHOLD", 50),

            schedule,
            log_level,
            log_chat_titles: util::env_bool("LOG_CHAT_TITLES", false),
            heartbeat_file: util::env_str("HEARTBEAT_FILE", "/tmp/telegram-archive.heartbeat"),

            telegram_proxy: proxy,
            telegram_device_model: util::env_str("TELEGRAM_DEVICE_MODEL", "Telegram Archive"),
            accounts,

            event_webhook_enabled,
            event_webhook_url,
            event_webhook_method,
            event_webhook_headers,
            event_webhook_events,
            event_webhook_chat_ids,
            event_webhook_body_template: util::env_str("EVENT_WEBHOOK_BODY_TEMPLATE", ""),

            transcription_enabled,
            transcription_url,
            transcription_api_key: util::env_str("TRANSCRIPTION_API_KEY", ""),
            transcription_preset,
            transcription_provider,
            transcription_model: util::env_str("TRANSCRIPTION_MODEL", ""),
            transcription_hotwords: util::env_str("TRANSCRIPTION_HOTWORDS", ""),
            transcription_language: util::env_str("TRANSCRIPTION_LANGUAGE", ""),
            transcription_callback_url: util::env_str("TRANSCRIPTION_CALLBACK_URL", ""),
            transcription_webhook_secret: util::env_str("TRANSCRIPTION_WEBHOOK_SECRET", ""),
            transcription_max_upload_mb: util::env_int("TRANSCRIPTION_MAX_UPLOAD_MB", 0),
            transcription_types,
            transcription_priority_chat_ids: util::parse_id_list(&util::env_str(
                "TRANSCRIPTION_PRIORITY_CHAT_IDS",
                "",
            )),
            transcription_backfill_per_run: util::env_int("TRANSCRIPTION_BACKFILL_PER_RUN", 50)
                .max(1),
            transcription_drain_interval_minutes: util::env_int(
                "TRANSCRIPTION_DRAIN_INTERVAL_MINUTES",
                15,
            )
            .max(0),
            transcription_ask_rate_limit: util::env_int("TRANSCRIPTION_ASK_RATE_LIMIT", 30).max(0),
            transcription_ask_max_open: util::env_int("TRANSCRIPTION_ASK_MAX_OPEN", 50).max(0),
            transcription_max_seconds: util::env_int("TRANSCRIPTION_MAX_SECONDS", 1800),
            transcription_diarize: util::env_bool("TRANSCRIPTION_DIARIZE", false),

            viewer_username: util::env_str("VIEWER_USERNAME", ""),
            viewer_password: util::env_str("VIEWER_PASSWORD", ""),
            auth_session_days: util::env_int("AUTH_SESSION_DAYS", 30).max(1),
            viewer_timezone,
            show_stats: util::env_bool("SHOW_STATS", true),
            stats_calculation_hour,
            push_notifications,
            vapid_private_key: util::env_str("VAPID_PRIVATE_KEY", ""),
            vapid_public_key: util::env_str("VAPID_PUBLIC_KEY", ""),
            vapid_contact: util::env_str("VAPID_CONTACT", "mailto:admin@example.com"),
            enable_notifications: util::env_bool("ENABLE_NOTIFICATIONS", false),

            display_port: util::env_int("VIEWER_PORT", 8000).max(1) as u16,
            trust_proxy_headers: util::env_bool("TRUST_PROXY_HEADERS", false),
            secure_cookies: util::env_bool("SECURE_COOKIES", false),
            viewer_default_theme: util::env_str("VIEWER_DEFAULT_THEME", ""),
            viewer_chat_background: util::env_str("VIEWER_CHAT_BACKGROUND", ""),
            media_open_cmd: util::env_str("MEDIA_OPEN_CMD", ""),
            media_open_path_cmd: util::env_str("MEDIA_OPEN_PATH_CMD", ""),

            oidc_issuer: util::env_str("OIDC_ISSUER", "")
                .trim_end_matches('/')
                .to_string(),
            oidc_client_id: util::env_str("OIDC_CLIENT_ID", ""),
            oidc_client_secret: util::env_str("OIDC_CLIENT_SECRET", ""),
            oidc_redirect_url: util::env_opt("OIDC_REDIRECT_URI")
                .or_else(|| util::env_opt("OIDC_REDIRECT_URL"))
                .unwrap_or_default(),
            oidc_scopes: {
                let raw = util::env_str("OIDC_SCOPES", "openid email profile");
                if raw.trim().is_empty() {
                    "openid email profile".to_string()
                } else {
                    raw
                }
            },
            oidc_username_claim: {
                let raw = util::env_str("OIDC_USERNAME_CLAIM", "email");
                if raw.trim().is_empty() {
                    "email".to_string()
                } else {
                    raw
                }
            },
            oidc_admin_users: util::env_str("OIDC_ADMIN_USERS", "")
                .split(',')
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .collect(),
            oidc_user_map: {
                let mut map = HashMap::new();
                for pair in util::env_str("OIDC_USER_MAP", "").split(',') {
                    if let Some((from, to)) = pair.split_once('=') {
                        map.insert(from.trim().to_string(), to.trim().to_string());
                    }
                }
                map
            },
            oidc_default_access: util::env_str("OIDC_DEFAULT_ACCESS", "none")
                .trim()
                .to_lowercase(),
            oidc_auto_create: util::env_bool("OIDC_AUTO_CREATE", false),
        };
        // Startup warning for Python knobs this build accepts but cannot
        // honour, so no command silently runs with a dead setting.
        config.log_unsupported_warnings();
        Ok(config)
    }

    pub fn validate_credentials(&self) -> Result<()> {
        // Python's `Config.validate_credentials`: indexed TG_ACCOUNT_<N>_*
        // accounts were validated when parsed, and the legacy account needs
        // all three values, with this exact message.
        if self
            .accounts
            .iter()
            .any(|account| account.api_id.is_some() && account.index > 0)
        {
            return Ok(());
        }
        let complete = self.api_id.is_some()
            && self
                .api_hash
                .as_deref()
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false)
            && self
                .phone
                .as_deref()
                .map(|v| !v.trim().is_empty())
                .unwrap_or(false);
        if !complete {
            bail!(
                "Missing required Telegram credentials (TELEGRAM_API_ID, TELEGRAM_API_HASH, TELEGRAM_PHONE). \
                 Please set them in your .env file."
            );
        }
        Ok(())
    }

    pub fn max_media_size_bytes(&self) -> i64 {
        if self.max_media_size_mb <= 0 {
            i64::MAX
        } else {
            self.max_media_size_mb * 1024 * 1024
        }
    }

    /// The disk reserve the media path must keep, in bytes.
    pub fn media_disk_reserve_bytes(&self) -> u64 {
        if self.media_disk_reserve_mb <= 0 {
            0
        } else {
            u64::try_from(self.media_disk_reserve_mb)
                .unwrap_or(0)
                .saturating_mul(1024 * 1024)
        }
    }

    /// The per-run media byte budget; `0` means no cap.
    pub fn media_run_budget_bytes(&self) -> u64 {
        if self.media_run_budget_gb <= 0 {
            0
        } else {
            u64::try_from(self.media_run_budget_gb)
                .unwrap_or(0)
                .saturating_mul(1024 * 1024 * 1024)
        }
    }

    pub fn max_media_upload_bytes(&self) -> i64 {
        if self.transcription_max_upload_mb <= 0 {
            25 * 1024 * 1024
        } else {
            self.transcription_max_upload_mb * 1024 * 1024
        }
    }

    pub fn auth_enabled(&self) -> bool {
        !self.viewer_username.is_empty() && !self.viewer_password.is_empty()
    }

    pub fn oidc_enabled(&self) -> bool {
        !self.oidc_issuer.is_empty()
            && !self.oidc_client_id.is_empty()
            && !self.oidc_client_secret.is_empty()
            && !self.oidc_redirect_url.is_empty()
    }

    pub fn active_accounts(&self) -> &[AccountConfig] {
        &self.accounts
    }

    /// Whether any `*_INCLUDE_FOLDER_IDS` variable is configured.
    pub fn has_folder_include_filters(&self) -> bool {
        !self.global_include_folder_ids.is_empty()
            || !self.private_include_folder_ids.is_empty()
            || !self.groups_include_folder_ids.is_empty()
            || !self.channels_include_folder_ids.is_empty()
    }

    pub fn log_summary(&self) {
        tracing::info!("Configuration loaded successfully");
        tracing::debug!("Backup path: {}", self.backup_path.display());
        if self.transcription_enabled {
            let server = if !self.transcription_url.is_empty() {
                url::Url::parse(&self.transcription_url)
                    .ok()
                    .and_then(|url| {
                        let host = url.host_str()?;
                        Some(format!("{}://{}", url.scheme(), host))
                    })
                    .unwrap_or_else(|| "no server configured (set TRANSCRIPTION_URL)".to_string())
            } else {
                "no server configured (set TRANSCRIPTION_URL)".to_string()
            };
            tracing::info!(
                "TRANSCRIPTION enabled - server: {}, provider: {}, preset: {}, types: {}",
                server,
                self.transcription_provider,
                self.transcription_preset,
                self.transcription_types
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        } else {
            tracing::info!("TRANSCRIPTION disabled");
        }
        if !self.download_youtube_videos {
            // Keep Python's default-false wording byte-for-byte; when the
            // deletion flag is on, say it is ignored instead of claiming an
            // unsupported deletion is active.
            let cleanup_status = if self.youtube_videos_delete_existing {
                "existing ones are kept (YOUTUBE_VIDEOS_DELETE_EXISTING is ignored by this build)"
            } else {
                "existing ones are kept (YOUTUBE_VIDEOS_DELETE_EXISTING=true deletes them)"
            };
            tracing::info!("YouTube link-preview videos are not downloaded ({cleanup_status})");
        }
        if !self.display_chat_ids.is_empty() {
            tracing::info!(
                "Display mode: Viewer restricted to {} chat(s)",
                self.display_chat_ids.len()
            );
        }
        if !self.skip_media_chat_ids.is_empty() {
            let cleanup_status = if self.skip_media_delete_existing {
                "existing media is kept (SKIP_MEDIA_DELETE_EXISTING is ignored by this build)"
            } else {
                "keeps existing media"
            };
            tracing::info!(
                "Media downloads skipped for {} chat(s) ({cleanup_status})",
                self.skip_media_chat_ids.len()
            );
        }
        if let Some(proxy) = &self.telegram_proxy {
            // parse_proxy rejects mtproxy before Config exists; only SOCKS5
            // reaches this point.
            tracing::info!("Telegram proxy enabled (type=socks5, rdns={})", proxy.rdns);
        }
    }

    pub fn log_listener_summary(&self) {
        if self.enable_listener {
            tracing::info!(
                "ENABLE_LISTENER enabled - new messages, edits and chat changes are saved as they happen"
            );
            tracing::info!("  LISTEN_EDITS: {}", self.listen_edits);
            if self.listen_deletions {
                if self.deletion_mode == "soft" {
                    tracing::warn!(
                        "  LISTEN_DELETIONS: true, DELETION_MODE=soft (default) - Messages will be marked deleted"
                    );
                } else {
                    tracing::warn!(
                        "  LISTEN_DELETIONS: true, DELETION_MODE=hard - Messages will be DELETED from backup!"
                    );
                }
            } else {
                tracing::info!("  LISTEN_DELETIONS: false (backup protected)");
            }
            if self.listen_new_messages {
                tracing::info!("  LISTEN_NEW_MESSAGES: true - New messages saved in real-time!");
            } else {
                tracing::info!("  LISTEN_NEW_MESSAGES: false (messages saved on scheduled backup)");
            }
            if self.listen_chat_actions {
                tracing::info!("  LISTEN_CHAT_ACTIONS: true - Chat metadata changes tracked!");
            }
            tracing::info!(
                "  Mass deletion protection: block if >{} deletions in {}s",
                self.mass_operation_threshold,
                self.mass_operation_window_seconds
            );
        }
        if self.event_webhook_enabled {
            let restriction = if self.event_webhook_chat_ids.is_empty() {
                String::new()
            } else {
                format!(
                    ", restricted to {} chat(s)",
                    self.event_webhook_chat_ids.len()
                )
            };
            tracing::info!(
                "EVENT_WEBHOOK enabled - {} on {}{}",
                self.event_webhook_method,
                self.event_webhook_events
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", "),
                restriction
            );
            if !self.enable_listener {
                tracing::warn!("  EVENT_WEBHOOK_ENABLED has no effect: ENABLE_LISTENER=false");
            } else {
                if self.event_webhook_events.contains("message_deleted") && !self.listen_deletions {
                    tracing::warn!(
                        "  message_deleted webhooks will never fire: LISTEN_DELETIONS=false"
                    );
                }
                if self.event_webhook_events.contains("message_edited") && !self.listen_edits {
                    tracing::warn!("  message_edited webhooks will never fire: LISTEN_EDITS=false");
                }
            }
        }
    }

    /// One warning per Python-only behaviour this build cannot honour.
    ///
    /// Called from `from_env`, so every command that loads config shows them:
    /// an operator upgrading from Python must not believe a dead knob is
    /// still doing something.
    fn log_unsupported_warnings(&self) {
        if self.parallel_download_enabled {
            tracing::info!(
                "PARALLEL_DOWNLOAD enabled - files >= {}MB use {} independent sender \
                 connection(s), {}KB chunks, one request per connection (peak mem ~{}KB/file)",
                self.parallel_download_min_size_mb,
                self.parallel_download_connections,
                self.parallel_download_part_size_kb,
                self.parallel_download_connections
                    .saturating_sub(1)
                    .saturating_mul(self.parallel_download_part_size_kb),
            );
        }
        if self.follow_chat_migrations {
            tracing::warn!(
                "FOLLOW_CHAT_MIGRATIONS is not supported in the Rust build; \
                 a migrated chat keeps its old id and the setting is ignored"
            );
        }
        if self.exclude_delete_existing {
            tracing::warn!(
                "EXCLUDE_DELETE_EXISTING is not supported in the Rust build; \
                 data of excluded chats is kept and the setting is ignored"
            );
        }
        if self.reaction_resweep_days > 0 {
            tracing::warn!(
                "REACTION_RESWEEP_DAYS is not supported in the Rust build; \
                 reactions are not re-swept and the setting is ignored"
            );
        }
        if self.reaction_resweep_max_per_chat != 500 {
            tracing::warn!(
                "REACTION_RESWEEP_MAX_PER_CHAT is not supported in the Rust build; \
                 reactions are not re-swept and the setting is ignored"
            );
        }
        if self.reaction_resweep_batch_delay_seconds != 2.0 {
            tracing::warn!(
                "REACTION_RESWEEP_BATCH_DELAY_SECONDS is not supported in the Rust build; \
                 reactions are not re-swept and the setting is ignored"
            );
        }
        if self.download_chat_description {
            tracing::warn!(
                "DOWNLOAD_CHAT_DESCRIPTION is not supported in the Rust build; \
                 chat descriptions and member counts are not fetched and the setting is ignored"
            );
        }
        if self.youtube_videos_delete_existing {
            tracing::warn!(
                "YOUTUBE_VIDEOS_DELETE_EXISTING is not supported in the Rust build; \
                 existing YouTube link-preview videos are kept and the setting is ignored"
            );
        }
        if self.skip_media_delete_existing {
            tracing::warn!(
                "SKIP_MEDIA_DELETE_EXISTING is not supported in the Rust build; \
                 existing media of skipped chats is kept and the setting is ignored"
            );
        }
        if self.sync_deletions_edits_older_per_run > 0 {
            tracing::warn!(
                "SYNC_DELETIONS_EDITS_OLDER_PER_RUN is not supported in the Rust build; \
                 older messages are not re-checked and the setting is ignored"
            );
        }
        if !self.transcription_webhook_secret.is_empty() {
            tracing::warn!(
                "TRANSCRIPTION_WEBHOOK_SECRET is not supported in the Rust build; \
                 the viewer has no signed callback route and the setting is ignored"
            );
        }
        if has_account_filter_overrides() {
            tracing::warn!(
                "TG_ACCOUNT_<N>_<FILTER> per-account filter overrides are not supported \
                 in the Rust build; the global filters apply and the overrides are ignored"
            );
        }
    }
}

/// True when an environment variable sets one of Python's 16 per-account
/// filter suffixes (`TG_ACCOUNT_<N>_CHAT_IDS`, `_CHANNEL_INCLUDE_CHAT_IDS`, …)
/// to a non-empty value. Empty values are the compose `${VAR:-}` idiom and
/// mean "unset", exactly as in Python.
fn has_account_filter_overrides() -> bool {
    const FILTER_SUFFIXES: [&str; 16] = [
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
        "PRIORITY_CHAT_IDS",
        "SKIP_MEDIA_CHAT_IDS",
        "INCLUDE_FOLDER_IDS",
        "PRIVATE_INCLUDE_FOLDER_IDS",
        "GROUPS_INCLUDE_FOLDER_IDS",
        "CHANNELS_INCLUDE_FOLDER_IDS",
    ];
    std::env::vars().any(|(key, value)| {
        let Some(rest) = key.strip_prefix("TG_ACCOUNT_") else {
            return false;
        };
        let Some((index, suffix)) = rest.split_once('_') else {
            return false;
        };
        !index.is_empty()
            && index.bytes().all(|byte| byte.is_ascii_digit())
            && FILTER_SUFFIXES.contains(&suffix)
            && !value.trim().is_empty()
    })
}

/// `type/subtype`, lowercased, with `; charset=...` parameters removed —
/// Python's `_normalize_mime_type`.
fn normalize_configured_mime(value: &str) -> String {
    value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// Filename extensions for the MIME types Python's `mimetypes.guess_all_extensions`
/// would map, kept as a fixed table because the host MIME database is not
/// available on every deployment. Unknown types contribute nothing.
fn document_mime_extensions(mime: &str) -> &'static [&'static str] {
    match mime {
        "application/pdf" => &[".pdf"],
        "application/zip" | "application/x-zip-compressed" => &[".zip"],
        "text/plain" => &[".txt", ".text"],
        "text/csv" => &[".csv"],
        "application/json" | "text/json" => &[".json"],
        "application/msword" => &[".doc"],
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => &[".docx"],
        "application/vnd.ms-excel" => &[".xls"],
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => &[".xlsx"],
        "application/vnd.ms-powerpoint" => &[".ppt"],
        "application/vnd.openxmlformats-officedocument.presentationml.presentation" => &[".pptx"],
        "audio/mpeg" => &[".mp3", ".mpga", ".mp2", ".mp2a", ".m2a", ".m3a"],
        "audio/ogg" => &[".oga", ".ogg", ".spx", ".opus"],
        "application/ogg" => &[".ogx", ".ogg"],
        "audio/mp4" => &[".m4a", ".mp4a"],
        "audio/x-m4a" => &[".m4a"],
        "audio/wav" | "audio/x-wav" | "audio/wave" => &[".wav"],
        "audio/flac" | "audio/x-flac" => &[".flac"],
        "video/mp4" => &[".mp4", ".mp4v", ".mpg4"],
        "video/x-matroska" => &[".mkv", ".mk3d", ".mka", ".mks"],
        "video/quicktime" => &[".mov", ".qt"],
        "video/webm" => &[".webm"],
        "application/epub+zip" => &[".epub"],
        "application/vnd.android.package-archive" => &[".apk"],
        "application/x-7z-compressed" => &[".7z"],
        "application/vnd.rar" | "application/x-rar-compressed" => &[".rar"],
        "application/x-tar" => &[".tar"],
        "application/gzip" | "application/x-gzip" => &[".gz"],
        "image/jpeg" => &[".jpg", ".jpeg", ".jpe"],
        "image/png" => &[".png"],
        "image/gif" => &[".gif"],
        "image/webp" => &[".webp"],
        "image/bmp" => &[".bmp"],
        "image/tiff" => &[".tif", ".tiff"],
        "text/html" => &[".html", ".htm"],
        "text/markdown" => &[".md", ".markdown"],
        "application/rtf" => &[".rtf"],
        "application/xml" | "text/xml" => &[".xml"],
        _ => &[],
    }
}

fn parse_part_size_kb() -> i64 {
    let raw = util::env_int("PARALLEL_DOWNLOAD_PART_SIZE_KB", 512);
    if raw % 4 == 0 && raw > 0 && raw <= 512 && (1024 % raw == 0 || raw % 1024 == 0) {
        raw
    } else {
        512
    }
}

/// Strict version for `EVENT_WEBHOOK_CHAT_IDS`: Python disables the webhook on
/// any non-integer entry instead of silently dropping it.
fn parse_strict_id_set(raw: &str) -> Option<HashSet<i64>> {
    let mut ids = HashSet::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        ids.insert(part.parse::<i64>().ok()?);
    }
    Some(ids)
}

fn id_set(primary: &str, fallback: &str) -> HashSet<i64> {
    let raw = if !primary.is_empty() {
        util::env_str(primary, "")
    } else {
        String::new()
    };
    let raw = if raw.is_empty() && !fallback.is_empty() {
        util::env_str(fallback, "")
    } else {
        raw
    };
    util::parse_id_list(&raw).into_iter().collect()
}

fn parse_proxy() -> Result<Option<TelegramProxy>> {
    let kind = util::env_str("TELEGRAM_PROXY_TYPE", "")
        .trim()
        .to_lowercase();
    let addr = util::env_str("TELEGRAM_PROXY_ADDR", "").trim().to_string();
    let port_raw = util::env_str("TELEGRAM_PROXY_PORT", "").trim().to_string();
    let username = util::env_opt("TELEGRAM_PROXY_USERNAME");
    let password = util::env_opt("TELEGRAM_PROXY_PASSWORD");
    let secret = util::env_opt("TELEGRAM_PROXY_SECRET");
    let rdns = util::env_bool("TELEGRAM_PROXY_RDNS", false);

    if kind.is_empty()
        && addr.is_empty()
        && port_raw.is_empty()
        && username.is_none()
        && password.is_none()
        && secret.is_none()
    {
        return Ok(None);
    }
    let mut missing = Vec::new();
    if kind.is_empty() {
        missing.push("TELEGRAM_PROXY_TYPE");
    }
    if addr.is_empty() {
        missing.push("TELEGRAM_PROXY_ADDR");
    }
    if port_raw.is_empty() {
        missing.push("TELEGRAM_PROXY_PORT");
    }
    if !missing.is_empty() {
        bail!(
            "Telegram proxy configuration is incomplete. Missing required settings: {}",
            missing.join(", ")
        );
    }
    if kind != "socks5" && kind != "mtproxy" {
        bail!("TELEGRAM_PROXY_TYPE must be 'socks5' or 'mtproxy'");
    }
    if kind == "mtproxy" {
        // Same refusal the connection layer used to raise, moved to config
        // parse time so a Python MTProxy deployment fails before any login.
        bail!(
            "TELEGRAM_PROXY_TYPE=mtproxy is not supported by this client; only 'socks5' is. \
             Unset the proxy or provide a SOCKS5 one"
        );
    }
    let port: u16 = port_raw
        .parse()
        .map_err(|_| anyhow::anyhow!("TELEGRAM_PROXY_PORT must be a valid integer"))?;
    if port == 0 {
        bail!("TELEGRAM_PROXY_PORT must be between 1 and 65535");
    }
    Ok(Some(TelegramProxy {
        kind,
        addr,
        port,
        username,
        password,
        secret,
        rdns,
    }))
}

fn parse_accounts(session_name: &str, session_dir: &std::path::Path) -> Vec<AccountConfig> {
    let mut indexes: Vec<usize> = Vec::new();
    for (key, _) in std::env::vars() {
        if let Some(rest) = key.strip_prefix("TG_ACCOUNT_") {
            if let Some((idx, suffix)) = rest.split_once('_') {
                if suffix == "API_ID" {
                    if let Ok(idx) = idx.parse::<usize>() {
                        indexes.push(idx);
                    }
                }
            }
        }
    }
    indexes.sort_unstable();
    indexes.dedup();

    if indexes.is_empty() {
        return vec![AccountConfig {
            index: 0,
            api_id: util::env_opt("TELEGRAM_API_ID").and_then(|v| v.parse().ok()),
            api_hash: util::env_opt("TELEGRAM_API_HASH"),
            phone: util::env_opt("TELEGRAM_PHONE"),
            label: util::env_str("SESSION_NAME", session_name),
            session_name: session_name.to_string(),
            session_path: session_dir.join(session_name),
        }];
    }

    indexes
        .into_iter()
        .map(|index| {
            let prefix = format!("TG_ACCOUNT_{index}");
            // Python: account 1 keeps the legacy SESSION_NAME chain so an
            // existing single-account deployment reuses its session file;
            // accounts 2+ default to telegram_backup_account<N>.
            let default_session = if index == 1 {
                session_name.to_string()
            } else {
                format!("telegram_backup_account{index}")
            };
            let account_session =
                util::env_str(&format!("{prefix}_SESSION_NAME"), &default_session);
            let default_label = if index == 1 {
                "default".to_string()
            } else {
                format!("account{index}")
            };
            AccountConfig {
                index,
                api_id: util::env_opt(&format!("{prefix}_API_ID")).and_then(|v| v.parse().ok()),
                api_hash: util::env_opt(&format!("{prefix}_API_HASH")),
                // Python reads the credential as TG_ACCOUNT_<N>_PHONE_NUMBER;
                // `_PHONE` stays as an alias for env files that already use
                // the Rust-era spelling.
                phone: util::env_opt(&format!("{prefix}_PHONE_NUMBER"))
                    .or_else(|| util::env_opt(&format!("{prefix}_PHONE"))),
                label: util::env_str(&format!("{prefix}_LABEL"), &default_label),
                session_path: session_dir.join(&account_session),
                session_name: account_session,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder_peers(
        folder_id: i64,
        pinned: &[i64],
        include: &[i64],
        exclude: &[i64],
    ) -> FolderPeers {
        FolderPeers {
            folder_id,
            pinned_ids: pinned.iter().copied().collect(),
            include_ids: include.iter().copied().collect(),
            exclude_ids: exclude.iter().copied().collect(),
        }
    }

    fn requests(
        global: &[i64],
        private: &[i64],
        groups: &[i64],
        channels: &[i64],
    ) -> FolderIncludeRequests {
        FolderIncludeRequests {
            global: global.iter().copied().collect(),
            private: private.iter().copied().collect(),
            groups: groups.iter().copied().collect(),
            channels: channels.iter().copied().collect(),
        }
    }

    #[test]
    fn event_webhook_chat_ids_are_strict_integers() {
        assert_eq!(
            parse_strict_id_set("-1001, -1002"),
            Some([-1001, -1002].into_iter().collect())
        );
        assert_eq!(parse_strict_id_set(""), Some(HashSet::new()));
        assert!(parse_strict_id_set("-1001,abc").is_none());
    }

    #[test]
    fn folder_include_unions_pinned_and_include_but_not_exclude() {
        // Telegram folder 7 pins 11 and includes -100123 and 22; 11 also sits
        // in exclude_peers. Admission is an allow-list: pinned∪include, and
        // exclude_peers never removes an explicit peer.
        let folders = vec![folder_peers(7, &[11, 22], &[-100123, 22], &[11])];
        let ids = resolve_include_folder_chat_ids(
            &folders,
            &requests(&[7], &[], &[], &[]),
            FolderScope::Global,
        );
        assert_eq!(ids, [11, -100123, 22].into_iter().collect());
    }

    #[test]
    fn folder_include_unknown_folder_admits_nothing() {
        let folders = vec![folder_peers(7, &[11], &[], &[])];
        let ids = resolve_include_folder_chat_ids(
            &folders,
            &requests(&[7], &[], &[], &[]),
            FolderScope::Global,
        );
        assert_eq!(ids, [11].into_iter().collect::<HashSet<_>>());

        // A configured id no folder carries contributes nothing: the filter is
        // an allow-list, never a "match everything" switch.
        let missing = resolve_include_folder_chat_ids(
            &folders,
            &requests(&[99], &[], &[], &[]),
            FolderScope::Global,
        );
        assert!(missing.is_empty());
        assert!(
            resolve_include_folder_chat_ids(
                &folders,
                &requests(&[], &[], &[], &[]),
                FolderScope::Global
            )
            .is_empty()
        );
    }

    #[test]
    fn folder_include_scopes_are_independent() {
        let folders = vec![
            folder_peers(1, &[101], &[], &[]),
            folder_peers(2, &[], &[202], &[]),
            folder_peers(3, &[303], &[], &[]),
            folder_peers(4, &[], &[-100404], &[]),
        ];
        let requests = requests(&[1], &[2], &[3], &[4]);

        // Same parsed folder list, four buckets: each scope admits only its own
        // configured folder's explicit peers.
        assert_eq!(
            resolve_include_folder_chat_ids(&folders, &requests, FolderScope::Global),
            [101].into_iter().collect()
        );
        assert_eq!(
            resolve_include_folder_chat_ids(&folders, &requests, FolderScope::Private),
            [202].into_iter().collect()
        );
        assert_eq!(
            resolve_include_folder_chat_ids(&folders, &requests, FolderScope::Groups),
            [303].into_iter().collect()
        );
        assert_eq!(
            resolve_include_folder_chat_ids(&folders, &requests, FolderScope::Channels),
            [-100404].into_iter().collect()
        );

        let all = FolderIncludeChatIds::resolve(&folders, &requests);
        assert!(all.admits(FolderScope::Global, 101));
        assert!(!all.admits(FolderScope::Global, 202));
        assert!(all.admits(FolderScope::Private, 202));
        assert!(all.admits(FolderScope::Groups, 303));
        assert!(all.admits(FolderScope::Channels, -100404));
    }

    #[test]
    fn folder_include_duplicate_folder_entries_union() {
        // Dialog filters are unique per id, but the resolver is pure set
        // algebra: a repeated entry must not lose peers either way.
        let folders = vec![
            folder_peers(7, &[11], &[], &[]),
            folder_peers(7, &[], &[22], &[]),
        ];
        let ids = resolve_include_folder_chat_ids(
            &folders,
            &requests(&[7], &[], &[], &[]),
            FolderScope::Global,
        );
        assert_eq!(ids, [11, 22].into_iter().collect());
    }

    #[test]
    fn configured_mime_types_contribute_filename_extensions() {
        assert!(document_mime_extensions("application/pdf").contains(&".pdf"));
        assert!(
            document_mime_extensions(
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            )
            .contains(&".docx")
        );
        assert!(document_mime_extensions("audio/mpeg").contains(&".mp3"));
        assert!(document_mime_extensions("application/x-7z-compressed").contains(&".7z"));
        // Unknown types contribute nothing; declared MIME stays the primary rule.
        assert!(document_mime_extensions("application/octet-stream").is_empty());
        assert_eq!(
            normalize_configured_mime(" Application/PDF ; charset=utf-8"),
            "application/pdf"
        );
    }
}
