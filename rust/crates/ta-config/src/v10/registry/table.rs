//! The rows. Keep each table sorted by name; a test checks it.

use super::Setting;

const fn row(
    name: &'static str,
    default: Option<&'static str>,
    description: &'static str,
) -> Setting {
    Setting::new(name, default, description)
}

pub(super) static SETTINGS: &[Setting] = &[
    row("ALEMBIC_CONFIG", None, "Python only. v10 runs its own migrations.").unused(),
    row(
        "ALLOW_ANONYMOUS_VIEWER",
        Some("false"),
        "With no password and no proxy login configured, let anyone in as a read-only viewer. A value 9.x read as false that now reads as true stops startup.",
    )
    .viewer(),
    row(
        "AUTH_PROXY_ADMIN_USERS",
        Some(""),
        "Proxy user names, matched exactly, that get the master role.",
    )
    .listed()
    .viewer(),
    row(
        "AUTH_PROXY_DEFAULT_ACCESS",
        Some("none"),
        "all gives new proxy users every chat. Any other value gives them none until an admin grants access.",
    )
    .viewer(),
    row(
        "AUTH_PROXY_HEADER",
        Some(""),
        "Request header that carries the user name from a trusted reverse proxy. Empty turns proxy login off.",
    )
    .viewer(),
    row(
        "AUTH_SESSION_DAYS",
        Some("30"),
        "Viewer session lifetime in days, counted from login.",
    )
    .viewer(),
    row(
        "AVATAR_REFRESH_HOURS",
        None,
        "Removed in 9.x. Avatars refresh on every run.",
    )
    .unused(),
    row(
        "BACKOFF_MAX_SECONDS",
        Some("300.0"),
        "Longest backoff delay.",
    )
    .backup(),
    row(
        "BACKOFF_MIN_SECONDS",
        Some("2.0"),
        "First delay of the exponential backoff.",
    )
    .backup(),
    row(
        "BACKUP_PATH",
        Some("/data/backups"),
        "Archive root. Media goes to BACKUP_PATH/media.",
    ),
    row(
        "BATCH_SIZE",
        Some("100"),
        "Messages written per database batch.",
    )
    .backup(),
    row(
        "CHANNELS_EXCLUDE_CHAT_IDS",
        Some(""),
        "Exclude list for channels.",
    )
    .ids()
    .backup(),
    row(
        "CHANNELS_INCLUDE_CHAT_IDS",
        Some(""),
        "Allow-list for channels.",
    )
    .ids()
    .backup(),
    row(
        "CHANNELS_INCLUDE_FOLDER_IDS",
        Some(""),
        "Folder-based allow-list for channels.",
    )
    .ids()
    .backup(),
    row(
        "CHAT_IDS",
        Some(""),
        "Whitelist mode: archive only these chats and ignore every other filter, folder filters included.",
    )
    .ids()
    .backup(),
    row(
        "CHAT_TYPES",
        Some("private,groups,channels"),
        "Types archived: private, groups, channels, bots. An empty value means no types, as in 9.x.",
    )
    .backup(),
    row(
        "CHECKPOINT_INTERVAL",
        Some("1"),
        "Batches the backup writes before it saves a chat's position, as in 9.x. A finished chat always saves the rest. Values below 1 mean 1.",
    )
    .backup(),
    row(
        "CORS_ORIGINS",
        Some("*"),
        "Allowed cross-origin origins. With *, credentials are not allowed.",
    )
    .viewer(),
    row(
        "DATABASE_TIMEOUT",
        Some("60.0"),
        "Seconds to wait for SQLite locks or for a schema status check on either database.",
    ),
    row(
        "DATABASE_URL",
        None,
        "Full database connection URL. Overrides DB_TYPE and the POSTGRES_* settings.",
    )
    .hidden(),
    row(
        "DB_ECHO",
        Some("false"),
        "Log every SQL statement. A value 9.x read as false that now reads as true stops startup.",
    ),
    row(
        "DB_PATH",
        None,
        "SQLite database file. Unset means BACKUP_PATH/telegram_backup.db.",
    ),
    row(
        "DB_TYPE",
        Some("sqlite"),
        "Database kind: sqlite or postgresql.",
    ),
    row(
        "DEDUPLICATE_MEDIA",
        Some("true"),
        "Store each file once under media/_shared and link to it from every chat folder that holds it.",
    )
    .backup(),
    row(
        "DELETION_MODE",
        Some("soft"),
        "soft marks deleted messages and keeps them. hard removes them with their media and history.",
    )
    .backup(),
    row(
        "DIALOG_FLOOD_SLEEP_THRESHOLD",
        Some("60"),
        "While listing chats, wait out a flood wait of up to this many seconds. 0 fails at once.",
    )
    .backup(),
    row(
        "DISPLAY_CHAT_IDS",
        Some(""),
        "Show only these chats in the viewer. Empty shows every chat.",
    )
    .ids()
    .viewer(),
    row(
        "DOWNLOAD_CHAT_DESCRIPTION",
        Some("false"),
        "Fetch each chat's description and member count every run.",
    )
    .backup(),
    row(
        "DOWNLOAD_DOCUMENT_MIME_TYPES",
        Some(""),
        "MIME types of documents to download. Empty downloads every document.",
    )
    .backup(),
    row(
        "DOWNLOAD_MEDIA",
        Some("true"),
        "Download media files.",
    )
    .backup(),
    row(
        "DOWNLOAD_MEDIA_TYPES",
        Some(""),
        "Media types to download. Empty downloads every type.",
    )
    .backup(),
    row(
        "DOWNLOAD_TIMEOUT_SECONDS",
        Some("3600"),
        "Time limit for one download attempt by the backup. 0 turns the limit off. Live listener downloads have no time limit, as in 9.x.",
    )
    .backup(),
    row(
        "DOWNLOAD_YOUTUBE_VIDEOS",
        Some("false"),
        "Download the video file of a YouTube link preview.",
    )
    .backup(),
    row(
        "ENABLE_LISTENER",
        Some("true"),
        "Follow new messages, edits and deletions in real time between scheduled runs.",
    )
    .backup(),
    row(
        "ENABLE_NOTIFICATIONS",
        Some("false"),
        "Legacy. Notifications are on when this is true or PUSH_NOTIFICATIONS is basic or full.",
    )
    .viewer(),
    row(
        "EVENT_WEBHOOK_BODY_TEMPLATE",
        Some(""),
        "Request body template. Empty sends the built-in JSON body.",
    )
    .backup(),
    row(
        "EVENT_WEBHOOK_CHAT_IDS",
        Some(""),
        "Chats whose events are sent. Empty sends every chat.",
    )
    .ids()
    .backup(),
    row(
        "EVENT_WEBHOOK_ENABLED",
        Some("false"),
        "Send edit, deletion and, if selected, new-message events to EVENT_WEBHOOK_URL. Needs the listener.",
    )
    .backup(),
    row(
        "EVENT_WEBHOOK_EVENTS",
        Some("message_edited,message_deleted"),
        "Events to send: message_new, message_edited, message_deleted. message_new is off by default.",
    )
    .backup(),
    row(
        "EVENT_WEBHOOK_HEADERS",
        Some(""),
        "Extra request headers as a JSON object. They travel in cleartext unless EVENT_WEBHOOK_URL is https://. See [Settings](../configuration/event-webhook.md#settings).",
    )
    .hidden()
    .backup(),
    row(
        "EVENT_WEBHOOK_METHOD",
        Some("POST"),
        "HTTP method: POST or PUT.",
    )
    .backup(),
    row(
        "EVENT_WEBHOOK_URL",
        Some(""),
        "Address the events go to.",
    )
    .hidden()
    .backup(),
    row(
        "EXCLUDE_DELETE_EXISTING",
        Some("false"),
        "Delete what the archive holds for a chat whose exact id is in an exclude list that applies to it.",
    )
    .backup(),
    row(
        "FILL_GAPS",
        Some("false"),
        "Fill message id gaps after the startup backup and after each scheduled backup.",
    )
    .backup(),
    row(
        "FLOOD_WAIT_LOG_THRESHOLD",
        Some("10"),
        "While fetching history, a first flood wait shorter than this many seconds is not logged.",
    )
    .backup(),
    row(
        "FOLLOW_CHAT_MIGRATIONS",
        Some("false"),
        "When a tracked group becomes a supergroup, archive the supergroup too.",
    )
    .backup(),
    row("FORENSIC_MODE", None, "Never implemented.").unused(),
    row(
        "GAP_THRESHOLD",
        Some("50"),
        "A gap is a jump between stored message ids larger than this.",
    )
    .backup(),
    row(
        "GLOBAL_EXCLUDE_CHAT_IDS",
        Some(""),
        "Never archive these chats. Checked before every other rule, except that CHAT_IDS alone decides when it is set.",
    )
    .ids()
    .backup(),
    row(
        "GLOBAL_INCLUDE_CHAT_IDS",
        Some(""),
        "When set, archive only these chats of any type, plus the members of GLOBAL_INCLUDE_FOLDER_IDS.",
    )
    .ids()
    .backup(),
    row(
        "GLOBAL_INCLUDE_FOLDER_IDS",
        Some(""),
        "Telegram folders whose chats are included as GLOBAL_INCLUDE_CHAT_IDS chats are.",
    )
    .ids()
    .backup(),
    row(
        "GROUPS_EXCLUDE_CHAT_IDS",
        Some(""),
        "Exclude list for groups and supergroups.",
    )
    .ids()
    .backup(),
    row(
        "GROUPS_INCLUDE_CHAT_IDS",
        Some(""),
        "Allow-list for groups and supergroups.",
    )
    .ids()
    .backup(),
    row(
        "GROUPS_INCLUDE_FOLDER_IDS",
        Some(""),
        "Folder-based allow-list for groups.",
    )
    .ids()
    .backup(),
    row("HASH_ALGORITHM", None, "Never implemented.").unused(),
    row(
        "HEALTHCHECK_URL",
        Some("http://127.0.0.1:8000/api/health"),
        "URL the viewer health check requests.",
    )
    .url()
    .viewer(),
    row(
        "HEARTBEAT_FILE",
        Some("/tmp/telegram-archive.heartbeat"),
        "File the schedule command rewrites every 30 seconds. The backup health check reads it.",
    )
    .backup(),
    row(
        "HEARTBEAT_MAX_AGE_SECONDS",
        Some("180"),
        "Oldest heartbeat the backup health check accepts.",
    )
    .backup(),
    row(
        "INTERNAL_PUSH_SECRET",
        None,
        "Secret the viewer requires on live-update pushes from non-loopback addresses. With SQLite and no value, both share a .push-secret file beside the database.",
    )
    .hidden(),
    row(
        "LISTEN_ALBUMS",
        None,
        "Removed in 9.x. Albums are always grouped.",
    )
    .unused(),
    row(
        "LISTEN_CHAT_ACTIONS",
        Some("true"),
        "Save service messages such as joins and leaves, and refresh chat titles and photos.",
    )
    .backup(),
    row(
        "LISTEN_DELETIONS",
        Some("false"),
        "Apply deletions in real time, as DELETION_MODE says.",
    )
    .backup(),
    row(
        "LISTEN_EDITS",
        Some("true"),
        "Apply text edits as they happen. The previous text is kept as a version.",
    )
    .backup(),
    row(
        "LISTEN_NEW_MESSAGES",
        Some("true"),
        "Archive new messages in real time.",
    )
    .backup(),
    row(
        "LISTEN_NEW_MESSAGES_MEDIA",
        Some("true"),
        "Download the media of new messages at once.",
    )
    .backup(),
    row(
        "LISTEN_REACTIONS",
        Some("true"),
        "Capture reaction counts as they change.",
    )
    .backup(),
    row(
        "LOG_CHAT_TITLES",
        Some("false"),
        "Name chats in progress log lines.",
    )
    .backup(),
    row(
        "LOG_FORMAT",
        None,
        "Set to json for one JSON object per log line. Unset writes text lines.",
    ),
    row(
        "LOG_LEVEL",
        Some("INFO"),
        "Least severe level written: DEBUG, INFO, WARNING, ERROR or CRITICAL.",
    ),
    row(
        "MASS_OPERATION_BUFFER_DELAY",
        None,
        "Parsed by 9.x and never used.",
    )
    .unused(),
    row(
        "MASS_OPERATION_THRESHOLD",
        Some("10"),
        "Most deletions the listener applies to one chat in one window. Further ones are dropped.",
    )
    .backup(),
    row(
        "MASS_OPERATION_WINDOW_SECONDS",
        Some("30"),
        "Length of the MASS_OPERATION_THRESHOLD window.",
    )
    .backup(),
    row(
        "MAX_FLOOD_RETRIES",
        Some("5"),
        "Retries after a flood wait or a transient error before a call gives up.",
    )
    .backup(),
    row(
        "MAX_FLOOD_WAIT_SECONDS",
        Some("3600"),
        "A flood wait longer than this is not waited out. The work is retried next run.",
    )
    .backup(),
    row(
        "MAX_MEDIA_SIZE_MB",
        Some("100"),
        "Skip files larger than this. 0 means no limit.",
    )
    .backup(),
    row(
        "MAX_WS_CONNECTIONS",
        Some("200"),
        "Most live-update connections the viewer accepts.",
    )
    .viewer(),
    row(
        "MAX_WS_SUBSCRIPTIONS_PER_CONNECTION",
        Some("16"),
        "Most chats one live-update connection may follow.",
    )
    .viewer(),
    row(
        "MEDIA_FLOOD_SLEEP_THRESHOLD",
        Some("60"),
        "During a media transfer, wait out a flood wait of up to this many seconds. 0 fails at once.",
    )
    .backup(),
    row(
        "MEDIA_MAX_DOWNLOAD_ATTEMPTS",
        Some("5"),
        "The retry pass gives up on a file after this many failed attempts.",
    ),
    row(
        "MEDIA_MAX_FILENAME_BYTES",
        Some("143"),
        "Byte budget for a stored media file name.",
    )
    .backup(),
    row(
        "MEDIA_OPEN_CMD",
        Some(""),
        "Shell command behind the master-only Open button. Empty hides the button.",
    )
    .viewer(),
    row(
        "MEDIA_OPEN_PATH_CMD",
        Some(""),
        "Shell command behind the master-only Show in folder button. Empty hides the button.",
    )
    .viewer(),
    row(
        "MEDIA_PATH",
        None,
        "Only for the 9.x script migrate_media_paths.py. v10 does not use it.",
    )
    .backup(),
    row(
        "MEDIA_REFRESH_MAX_ATTEMPTS",
        Some("3"),
        "Attempts per file, the first included, while messages are archived, in the retry pass at the end of a run and when VERIFY_MEDIA downloads a file again.",
    )
    .backup(),
    row(
        "MEDIA_REFRESH_TIMEOUT_SECONDS",
        Some("120"),
        "Time limit for re-fetching one message to refresh its file reference.",
    )
    .backup(),
    row(
        "OIDC_ADMIN_USERS",
        Some(""),
        "Claim values that get the master role.",
    )
    .listed()
    .viewer(),
    row(
        "OIDC_CLIENT_ID",
        Some(""),
        "Client id registered for the viewer at the provider.",
    )
    .viewer(),
    row(
        "OIDC_CLIENT_SECRET",
        Some(""),
        "OIDC client secret.",
    )
    .hidden()
    .viewer(),
    row(
        "OIDC_DEFAULT_ACCESS",
        Some("none"),
        "all gives new single sign-on users every chat. Any other value gives them none until an admin grants access.",
    )
    .viewer(),
    row(
        "OIDC_ISSUER",
        Some(""),
        "OpenID Connect issuer URL. Single sign-on needs it with the client id, secret and redirect URI.",
    )
    .url()
    .viewer(),
    row(
        "OIDC_REDIRECT_URI",
        Some(""),
        "Public callback URL registered exactly at the provider.",
    )
    .url()
    .viewer(),
    row(
        "OIDC_SCOPES",
        Some("openid email profile"),
        "Scopes requested, separated by spaces.",
    )
    .viewer(),
    row(
        "OIDC_USERNAME_CLAIM",
        Some("email"),
        "ID-token claim that names the user.",
    )
    .viewer(),
    row(
        "OIDC_USER_MAP",
        Some(""),
        "claim-value=account pairs that sign a person in as that account.",
    )
    .listed()
    .viewer(),
    row(
        "PARALLEL_DOWNLOAD_CONNECTIONS",
        Some("4"),
        "Connections per parallel download, from 2 to 8.",
    )
    .backup(),
    row(
        "PARALLEL_DOWNLOAD_ENABLED",
        Some("false"),
        "Download large files over several connections.",
    )
    .backup(),
    row(
        "PARALLEL_DOWNLOAD_MIN_SIZE_MB",
        Some("20"),
        "Smallest file that takes the parallel path.",
    )
    .backup(),
    row(
        "PARALLEL_DOWNLOAD_PART_SIZE_KB",
        Some("512"),
        "Chunk size: 4, 8, 16, 32, 64, 128, 256 or 512.",
    )
    .backup(),
    row(
        "POSTGRES_DB",
        Some("telegram_backup"),
        "PostgreSQL database name.",
    ),
    row(
        "POSTGRES_HOST",
        Some("localhost"),
        "PostgreSQL host.",
    ),
    row(
        "POSTGRES_PASSWORD",
        Some(""),
        "PostgreSQL password.",
    )
    .hidden(),
    row("POSTGRES_PORT", Some("5432"), "PostgreSQL port."),
    row(
        "POSTGRES_USER",
        Some("telegram"),
        "PostgreSQL user.",
    ),
    row(
        "PRIORITY_CHAT_IDS",
        Some(""),
        "These chats are backed up first.",
    )
    .ids()
    .backup(),
    row(
        "PRIVATE_EXCLUDE_CHAT_IDS",
        Some(""),
        "Exclude list for private chats and bots.",
    )
    .ids()
    .backup(),
    row(
        "PRIVATE_INCLUDE_CHAT_IDS",
        Some(""),
        "Allow-list for private chats and bots.",
    )
    .ids()
    .backup(),
    row(
        "PRIVATE_INCLUDE_FOLDER_IDS",
        Some(""),
        "Folder-based allow-list for private chats and bots.",
    )
    .ids()
    .backup(),
    row(
        "PUSH_NOTIFICATIONS",
        Some("basic"),
        "Web push content: off, basic or full.",
    )
    .viewer(),
    row(
        "PYTHON_DOTENV_DISABLED",
        None,
        "Skips the venv .env fallback on native installs. v10 still reads ./.env.",
    ),
    row(
        "REACTION_DEBOUNCE_SECONDS",
        Some("1.5"),
        "How often buffered reaction changes are written.",
    )
    .backup(),
    row(
        "REACTION_RESWEEP_BATCH_DELAY_SECONDS",
        Some("2.0"),
        "Least gap between reaction re-check requests.",
    )
    .backup(),
    row(
        "REACTION_RESWEEP_DAYS",
        Some("0"),
        "Each scheduled backup re-checks reactions on messages from the last N days. 0 turns it off.",
    )
    .backup(),
    row(
        "REACTION_RESWEEP_MAX_PER_CHAT",
        Some("500"),
        "Most messages per chat re-checked for reactions on one run.",
    )
    .backup(),
    row(
        "SCHEDULE",
        None,
        "Backup schedule in cron form, with 0 as Monday. Unset means 0 3 * * * with the listener on and 0 */6 * * * with it off.",
    )
    .backup(),
    row(
        "SECURE_COOKIES",
        Some(""),
        "true or false forces the Secure cookie flag. Any other value detects HTTPS from the request.",
    )
    .viewer(),
    row(
        "SESSION_DIR",
        None,
        "Folder of the Telegram logins. Unset means session beside BACKUP_PATH.",
    )
    .backup(),
    row(
        "SESSION_NAME",
        Some("telegram_backup"),
        "Session file name of the single account, and the fallback for account 1.",
    )
    .backup(),
    row(
        "SESSION_PATH",
        None,
        "Only for the 9.x script restore_chat.py. v10 does not use it.",
    )
    .backup(),
    row(
        "SHOW_STATS",
        Some("true"),
        "false hides the statistics menu entry.",
    )
    .viewer(),
    row(
        "SKIP_MEDIA_CHAT_IDS",
        Some(""),
        "Chats whose media is not downloaded. Their messages are still archived.",
    )
    .ids()
    .backup(),
    row(
        "SKIP_MEDIA_DELETE_EXISTING",
        Some("false"),
        "Delete media already downloaded from a chat whose exact id is in SKIP_MEDIA_CHAT_IDS.",
    )
    .backup(),
    row(
        "SKIP_TOPIC_IDS",
        Some(""),
        "Forum topics not archived, as chat:topic pairs.",
    )
    .listed()
    .backup(),
    row(
        "SQLITE_PATH",
        None,
        "Only for the 9.x script migrate-sqlite-to-postgres.py. v10 does not use it.",
    )
    .backup(),
    row(
        "STATS_CALCULATION_HOUR",
        Some("3"),
        "Hour, 0 to 23 in VIEWER_TIMEZONE, of the daily statistics run.",
    )
    .viewer(),
    row(
        "SYNC_DELETIONS_EDITS",
        Some("false"),
        "Re-read archived messages each run to catch edits and deletions.",
    )
    .backup(),
    row(
        "SYNC_DELETIONS_EDITS_DAYS",
        Some("0"),
        "Limit SYNC_DELETIONS_EDITS to messages from the last N days. 0 re-reads every message.",
    )
    .backup(),
    row(
        "SYNC_DELETIONS_EDITS_OLDER_PER_RUN",
        Some("0"),
        "Also re-check up to this many messages older than the window per run and account.",
    )
    .backup(),
    row(
        "TELEGRAM_API_HASH",
        None,
        "API hash of the single account, from my.telegram.org.",
    )
    .hidden()
    .backup(),
    row(
        "TELEGRAM_API_ID",
        None,
        "API id of the single account, from my.telegram.org.",
    )
    .input_file()
    .backup(),
    row(
        "TELEGRAM_DEVICE_MODEL",
        Some("Telegram Archive"),
        "Device name this install shows in Telegram under Settings, Devices.",
    )
    .backup(),
    row(
        "TELEGRAM_PHONE",
        None,
        "Phone number of the single account, with country code.",
    )
    .input_file()
    .backup(),
    row(
        "TELEGRAM_PHONE_CODE_HASH",
        None,
        "Only for the 9.x script auth_noninteractive.py. v10 does not use it: archive-tg auth signs in within one run.",
    )
    .hidden()
    .backup(),
    row(
        "TELEGRAM_PROXY_ADDR",
        None,
        "Proxy host name or IP address. Type, address and port come as a set.",
    )
    .backup(),
    row(
        "TELEGRAM_PROXY_PASSWORD",
        None,
        "SOCKS5 password. Set it together with TELEGRAM_PROXY_USERNAME.",
    )
    .hidden()
    .backup(),
    row("TELEGRAM_PROXY_PORT", None, "Proxy port.").backup(),
    row(
        "TELEGRAM_PROXY_RDNS",
        Some("false"),
        "Has no effect in v10, which gives the SOCKS5 proxy IP addresses and no names. Must be false with MTProxy.",
    )
    .backup(),
    row(
        "TELEGRAM_PROXY_SECRET",
        None,
        "MTProxy secret.",
    )
    .hidden()
    .backup(),
    row(
        "TELEGRAM_PROXY_TYPE",
        None,
        "socks5 or mtproxy.",
    )
    .backup(),
    row(
        "TELEGRAM_PROXY_USERNAME",
        None,
        "SOCKS5 user name. Set it together with TELEGRAM_PROXY_PASSWORD.",
    )
    .input_file()
    .backup(),
    row(
        "THUMBNAIL_CACHE_DIR",
        None,
        "Thumbnail cache folder. Unset means BACKUP_PATH/media/.thumbs, or a temporary folder when that is read-only.",
    ),
    row(
        "TRANSCRIPTION_API_KEY",
        Some(""),
        "Key sent in the provider's authentication header.",
    )
    .hidden()
    .backup(),
    row(
        "TRANSCRIPTION_ASK_MAX_OPEN",
        Some("50"),
        "Pressed files that may wait for the backup at once, across the archive. 0 means no limit.",
    )
    .viewer(),
    row(
        "TRANSCRIPTION_ASK_RATE_LIMIT",
        Some("30"),
        "Transcript button presses one client may make in 10 minutes. 0 means no limit.",
    )
    .viewer(),
    row(
        "TRANSCRIPTION_BACKFILL_PER_RUN",
        Some("50"),
        "Most files sent per drain per account.",
    )
    .backup(),
    row(
        "TRANSCRIPTION_CALLBACK_URL",
        Some(""),
        "Callback URL sent to akou with each job. Empty polls instead.",
    )
    .url()
    .backup(),
    row(
        "TRANSCRIPTION_DIARIZE",
        Some("false"),
        "Ask for speaker labels.",
    )
    .backup(),
    row(
        "TRANSCRIPTION_DRAIN_INTERVAL_MINUTES",
        Some("15"),
        "Minutes between the transcription drains the schedule command runs.",
    )
    .backup(),
    row(
        "TRANSCRIPTION_ENABLED",
        Some("true"),
        "Turns transcription on or off.",
    ),
    row(
        "TRANSCRIPTION_HOTWORDS",
        Some(""),
        "Words sent as the prompt on the OpenAI endpoint only.",
    )
    .backup(),
    row(
        "TRANSCRIPTION_LANGUAGE",
        Some(""),
        "Language hint. Empty lets the server detect it.",
    )
    .backup(),
    row(
        "TRANSCRIPTION_MAX_SECONDS",
        Some("1800"),
        "Longer media is skipped.",
    )
    .backup(),
    row(
        "TRANSCRIPTION_MAX_UPLOAD_MB",
        None,
        "Largest upload to the transcription server. Unset means 500, or 25 with the openai provider.",
    )
    .backup(),
    row(
        "TRANSCRIPTION_MODEL",
        Some(""),
        "Model name. Empty uses the provider's default.",
    )
    .backup(),
    row(
        "TRANSCRIPTION_PRESET",
        Some("auto"),
        "lite, fast, best, fusion or auto. Sent to an akou server only.",
    )
    .backup(),
    row(
        "TRANSCRIPTION_PRIORITY_CHAT_IDS",
        Some(""),
        "Chats whose media is sent first, in list order.",
    )
    .ids()
    .backup(),
    row(
        "TRANSCRIPTION_PROVIDER",
        Some("auto"),
        "auto, akou, openai, deepgram, assemblyai or elevenlabs.",
    )
    .backup(),
    row(
        "TRANSCRIPTION_TYPES",
        Some("voice"),
        "Media transcribed without a button press.",
    )
    .backup(),
    row(
        "TRANSCRIPTION_URL",
        Some(""),
        "Base URL of the transcription server. Empty means no server.",
    )
    .url(),
    row(
        "TRANSCRIPTION_WEBHOOK_SECRET",
        Some(""),
        "whsec_ secret the viewer uses to check transcription callbacks.",
    )
    .hidden()
    .viewer(),
    row(
        "TRUST_PROXY_HEADERS",
        Some("false"),
        "Take the client address from X-Forwarded-For, then X-Real-IP. A value 9.x read as false that now reads as true stops startup.",
    )
    .viewer(),
    row(
        "TZ",
        Some("UTC"),
        "Time zone of the schedule and the log lines.",
    ),
    row(
        "VAPID_CONTACT",
        Some("mailto:admin@example.com"),
        "Contact address sent with every Web Push request.",
    )
    .viewer(),
    row(
        "VAPID_PRIVATE_KEY",
        Some(""),
        "Web Push signing key. Empty generates one and stores it in the database.",
    )
    .hidden()
    .viewer(),
    row(
        "VAPID_PUBLIC_KEY",
        Some(""),
        "Web Push public key given to browsers. Empty generates one with the private key.",
    )
    .viewer(),
    row(
        "VERIFY_MEDIA",
        Some("false"),
        "Check every downloaded file each run and download missing or damaged files again.",
    )
    .backup(),
    row(
        "VIEWER_CHAT_BACKGROUND",
        Some(""),
        "Chat wallpaper image. Empty uses the theme's own wallpaper.",
    )
    .viewer(),
    row(
        "VIEWER_DEFAULT_THEME",
        Some(""),
        "Theme for browsers with no saved choice. Empty matches the system.",
    )
    .viewer(),
    row(
        "VIEWER_HOST",
        None,
        "Backup: viewer host for live updates, unset means localhost. Viewer: listen address, unset means 127.0.0.1; the viewer image sets 0.0.0.0.",
    ),
    row(
        "VIEWER_PASSWORD",
        Some(""),
        "Master login password.",
    )
    .hidden()
    .viewer(),
    row(
        "VIEWER_PORT",
        None,
        "Backup: viewer port for live updates, unset means 8080. Viewer: listen port, unset means 8000.",
    ),
    row(
        "VIEWER_TIMEZONE",
        Some("Europe/Madrid"),
        "Time zone for HTML exports, displayed times and the daily statistics run.",
    ),
    row(
        "VIEWER_USERNAME",
        Some(""),
        "Master login name. Password login needs it and VIEWER_PASSWORD.",
    )
    .viewer(),
    row(
        "WHITELIST_RESOLVE_DIALOG_LIMIT",
        Some("1000"),
        "Chats scanned once to find a CHAT_IDS entry the backup cannot find. 0 turns the scan off.",
    )
    .backup(),
    row(
        "YOUTUBE_VIDEOS_DELETE_EXISTING",
        Some("false"),
        "Delete YouTube preview videos already downloaded. Ignored while DOWNLOAD_YOUTUBE_VIDEOS is true.",
    )
    .backup(),
];

/// Per-account templates. [`super::lookup`] maps `TG_ACCOUNT_<N>_SUFFIX` here.
pub(super) static ACCOUNT_SETTINGS: &[Setting] = &[
    row(
        "TG_ACCOUNT_<N>_API_HASH",
        None,
        "API hash of account N. Required for each declared account.",
    )
    .hidden()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_API_ID",
        None,
        "API id of account N. Required for each declared account.",
    )
    .input_file()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_CHANNELS_EXCLUDE_CHAT_IDS",
        None,
        "CHANNELS_EXCLUDE_CHAT_IDS for account N.",
    )
    .ids()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_CHANNELS_INCLUDE_CHAT_IDS",
        None,
        "CHANNELS_INCLUDE_CHAT_IDS for account N.",
    )
    .ids()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_CHANNELS_INCLUDE_FOLDER_IDS",
        None,
        "CHANNELS_INCLUDE_FOLDER_IDS for account N.",
    )
    .ids()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_CHAT_IDS",
        None,
        "CHAT_IDS for account N.",
    )
    .ids()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_CHAT_TYPES",
        None,
        "CHAT_TYPES for account N.",
    )
    .backup(),
    row(
        "TG_ACCOUNT_<N>_EXCLUDE_CHAT_IDS",
        None,
        "GLOBAL_EXCLUDE_CHAT_IDS for account N.",
    )
    .ids()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_GROUPS_EXCLUDE_CHAT_IDS",
        None,
        "GROUPS_EXCLUDE_CHAT_IDS for account N.",
    )
    .ids()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_GROUPS_INCLUDE_CHAT_IDS",
        None,
        "GROUPS_INCLUDE_CHAT_IDS for account N.",
    )
    .ids()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_GROUPS_INCLUDE_FOLDER_IDS",
        None,
        "GROUPS_INCLUDE_FOLDER_IDS for account N.",
    )
    .ids()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_INCLUDE_CHAT_IDS",
        None,
        "GLOBAL_INCLUDE_CHAT_IDS for account N.",
    )
    .ids()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_INCLUDE_FOLDER_IDS",
        None,
        "GLOBAL_INCLUDE_FOLDER_IDS for account N.",
    )
    .ids()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_LABEL",
        None,
        "Name on the account tags in the viewer. Unset means default for account 1 and accountN otherwise.",
    )
    .backup(),
    row(
        "TG_ACCOUNT_<N>_PHONE_NUMBER",
        None,
        "Phone number of account N, with country code. Required for each declared account.",
    )
    .input_file()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_PRIORITY_CHAT_IDS",
        None,
        "PRIORITY_CHAT_IDS for account N.",
    )
    .ids()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_PRIVATE_EXCLUDE_CHAT_IDS",
        None,
        "PRIVATE_EXCLUDE_CHAT_IDS for account N.",
    )
    .ids()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_PRIVATE_INCLUDE_CHAT_IDS",
        None,
        "PRIVATE_INCLUDE_CHAT_IDS for account N.",
    )
    .ids()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_PRIVATE_INCLUDE_FOLDER_IDS",
        None,
        "PRIVATE_INCLUDE_FOLDER_IDS for account N.",
    )
    .ids()
    .backup(),
    row(
        "TG_ACCOUNT_<N>_SESSION_NAME",
        None,
        "Session file name of account N. Unset means SESSION_NAME for account 1 and telegram_backup_accountN otherwise.",
    )
    .backup(),
    row(
        "TG_ACCOUNT_<N>_SKIP_MEDIA_CHAT_IDS",
        None,
        "SKIP_MEDIA_CHAT_IDS for account N.",
    )
    .ids()
    .backup(),
];
