use std::collections::BTreeSet;

use super::table::{ACCOUNT_SETTINGS, SETTINGS};
use super::{Setting, docs, lookup, settings};

fn names(rows: &[Setting]) -> Vec<&'static str> {
    rows.iter().map(|s| s.name).collect()
}

fn is_id_list(name: &str) -> bool {
    name.ends_with("CHAT_IDS") || name.ends_with("FOLDER_IDS")
}

#[test]
fn tables_are_sorted_unique_and_well_formed() {
    for rows in [SETTINGS, ACCOUNT_SETTINGS] {
        let list = names(rows);
        let mut sorted = list.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(list, sorted, "rows must be sorted by name and unique");
        for s in rows {
            let body = s.name.replace("<N>", "N");
            assert!(
                body.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'),
                "{}",
                s.name
            );
            assert!(!s.description.is_empty(), "{}", s.name);
            assert!(!s.description.contains('\n'), "{}", s.name);
        }
    }
    for s in SETTINGS {
        assert!(!s.name.starts_with("TG_ACCOUNT_"), "{}", s.name);
    }
    for s in ACCOUNT_SETTINGS {
        assert!(s.name.starts_with("TG_ACCOUNT_<N>_"), "{}", s.name);
    }
}

#[test]
fn settings_lists_fixed_rows_then_templates() {
    let all: Vec<_> = settings().map(|s| s.name).collect();
    let expected: Vec<_> = names(SETTINGS)
        .into_iter()
        .chain(names(ACCOUNT_SETTINGS))
        .collect();
    assert_eq!(all, expected);
    assert_eq!(ACCOUNT_SETTINGS.len(), 21);
    for s in settings() {
        assert_eq!(lookup(s.name), Some(s), "{}", s.name);
    }
}

#[test]
fn lookup_finds_fixed_settings() {
    let db = lookup("DB_PATH").unwrap();
    assert_eq!(db.name, "DB_PATH");
    assert_eq!(db.default, None, "derived from BACKUP_PATH");
    assert!(!db.secret && !db.list && !db.file && !db.backup_only && !db.viewer_only);

    let types = lookup("CHAT_TYPES").unwrap();
    assert_eq!(types.default, Some("private,groups,channels"));
    assert!(types.backup_only && !types.list && !types.file);

    assert_eq!(
        lookup("TRANSCRIPTION_ENABLED").unwrap().default,
        Some("true")
    );
    assert_eq!(
        lookup("VIEWER_TIMEZONE").unwrap().default,
        Some("Europe/Madrid")
    );
    assert_eq!(
        lookup("HEARTBEAT_FILE").unwrap().default,
        Some("/tmp/telegram-archive.heartbeat")
    );
}

#[test]
fn lookup_rejects_unknown_names() {
    for name in [
        "",
        "db_path",
        "DB_PATH ",
        "LISTEN_DELETION",
        "TELEGRAM_API_HASH_FILE",
        "HEARTBEAT",
        "PATH",
        "PYTHONPATH",
        "VIEWER_WEB_DIR",
    ] {
        assert_eq!(lookup(name), None, "{name:?}");
    }
}

#[test]
fn renamed_9x_names_belong_to_the_legacy_table() {
    for name in [
        "INCLUDE_CHAT_IDS",
        "EXCLUDE_CHAT_IDS",
        "INCLUDE_FOLDER_IDS",
        "DATABASE_PATH",
        "DATABASE_DIR",
    ] {
        assert_eq!(lookup(name), None, "{name}");
    }
    for name in [
        "GLOBAL_INCLUDE_CHAT_IDS",
        "GLOBAL_EXCLUDE_CHAT_IDS",
        "GLOBAL_INCLUDE_FOLDER_IDS",
        "DB_PATH",
    ] {
        assert!(lookup(name).is_some(), "{name}");
    }
}

#[test]
fn dynamic_account_names_map_to_templates() {
    let hash = lookup("TG_ACCOUNT_1_API_HASH").unwrap();
    assert_eq!(hash.name, "TG_ACCOUNT_<N>_API_HASH");
    assert!(hash.secret && hash.file && hash.backup_only);
    assert_eq!(lookup("TG_ACCOUNT_<N>_API_HASH"), Some(hash));
    assert_eq!(lookup("TG_ACCOUNT_37_API_HASH"), Some(hash));

    let chats = lookup("TG_ACCOUNT_12_CHAT_IDS").unwrap();
    assert_eq!(chats.name, "TG_ACCOUNT_<N>_CHAT_IDS");
    assert!(chats.list && chats.file && !chats.secret);

    let large = format!("TG_ACCOUNT_{}_LABEL", usize::MAX);
    assert_eq!(lookup(&large).unwrap().name, "TG_ACCOUNT_<N>_LABEL");
}

#[test]
fn invalid_account_names_are_not_settings() {
    let overflow = format!("TG_ACCOUNT_{}0_API_ID", usize::MAX);
    for name in [
        "TG_ACCOUNT_0_API_ID",
        "TG_ACCOUNT_01_API_ID",
        "TG_ACCOUNT__API_ID",
        "TG_ACCOUNT_X_API_ID",
        "TG_ACCOUNT_-1_API_ID",
        "TG_ACCOUNT_+1_API_ID",
        "TG_ACCOUNT_1",
        "TG_ACCOUNT_1_",
        "TG_ACCOUNT_1_APIHASH",
        "TG_ACCOUNT_1_GLOBAL_INCLUDE_CHAT_IDS",
        "TG_ACCOUNT_1_API_HASH_FILE",
        "TG_ACCOUNT_<M>_API_ID",
        "TG_ACCOUNT_<N>API_ID",
        "tg_account_1_api_id",
        overflow.as_str(),
    ] {
        assert_eq!(lookup(name), None, "{name:?}");
    }
}

#[test]
fn account_templates_match_the_account_parser() {
    let suffixes: BTreeSet<_> = ACCOUNT_SETTINGS
        .iter()
        .map(|s| s.name.strip_prefix("TG_ACCOUNT_<N>_").unwrap())
        .collect();
    let mut parser: BTreeSet<_> = crate::filters::FILTER_NAMES.into_iter().collect();
    parser.extend([
        "API_ID",
        "API_HASH",
        "PHONE_NUMBER",
        "LABEL",
        "SESSION_NAME",
    ]);
    assert_eq!(suffixes, parser);
}

#[test]
fn every_global_filter_has_a_row() {
    for name in crate::filters::FILTER_NAMES {
        let global = match name {
            "INCLUDE_CHAT_IDS" => "GLOBAL_INCLUDE_CHAT_IDS",
            "EXCLUDE_CHAT_IDS" => "GLOBAL_EXCLUDE_CHAT_IDS",
            "INCLUDE_FOLDER_IDS" => "GLOBAL_INCLUDE_FOLDER_IDS",
            other => other,
        };
        let row = lookup(global).unwrap_or_else(|| panic!("{global}"));
        assert!(row.backup_only, "{global}");
    }
}

#[test]
fn secrets_are_exactly_the_proposal_list() {
    let secrets: BTreeSet<_> = settings().filter(|s| s.secret).map(|s| s.name).collect();
    let expected: BTreeSet<_> = [
        "DATABASE_URL",
        "EVENT_WEBHOOK_BODY_TEMPLATE",
        "EVENT_WEBHOOK_HEADERS",
        "EVENT_WEBHOOK_URL",
        "INTERNAL_PUSH_SECRET",
        "OIDC_CLIENT_SECRET",
        "POSTGRES_PASSWORD",
        "TELEGRAM_API_HASH",
        "TELEGRAM_PROXY_PASSWORD",
        "TELEGRAM_PROXY_SECRET",
        "TG_ACCOUNT_<N>_API_HASH",
        "TRANSCRIPTION_API_KEY",
        "TRANSCRIPTION_CALLBACK_URL",
        "TRANSCRIPTION_URL",
        "TRANSCRIPTION_WEBHOOK_SECRET",
        "VAPID_PRIVATE_KEY",
        "VIEWER_PASSWORD",
    ]
    .into_iter()
    .collect();
    assert_eq!(secrets, expected);
    for s in settings().filter(|s| s.secret) {
        assert!(
            matches!(s.default, None | Some("")),
            "{} has a real default",
            s.name
        );
        assert!(!s.list, "{}", s.name);
    }
}

#[test]
fn file_support_is_credentials_secrets_and_id_lists_only() {
    for s in settings() {
        let expected = s.secret
            || (s.list && is_id_list(s.name))
            || matches!(
                s.name,
                "TELEGRAM_API_ID"
                    | "TELEGRAM_PHONE"
                    | "TELEGRAM_PROXY_USERNAME"
                    | "TG_ACCOUNT_<N>_API_ID"
                    | "TG_ACCOUNT_<N>_PHONE_NUMBER"
            );
        assert_eq!(s.file, expected, "{}", s.name);
    }
    for name in [
        "TELEGRAM_API_HASH",
        "TELEGRAM_API_ID",
        "TELEGRAM_PHONE",
        "TG_ACCOUNT_1_PHONE_NUMBER",
        "TELEGRAM_PROXY_USERNAME",
        "TG_ACCOUNT_1_API_ID",
        "TG_ACCOUNT_3_API_HASH",
        "TELEGRAM_PROXY_PASSWORD",
        "TELEGRAM_PROXY_SECRET",
        "DATABASE_URL",
        "POSTGRES_PASSWORD",
        "VIEWER_PASSWORD",
        "OIDC_CLIENT_SECRET",
        "INTERNAL_PUSH_SECRET",
        "VAPID_PRIVATE_KEY",
        "TRANSCRIPTION_API_KEY",
        "TRANSCRIPTION_WEBHOOK_SECRET",
        "EVENT_WEBHOOK_URL",
        "EVENT_WEBHOOK_HEADERS",
        "GROUPS_INCLUDE_CHAT_IDS",
        "GLOBAL_INCLUDE_FOLDER_IDS",
        "TG_ACCOUNT_2_SKIP_MEDIA_CHAT_IDS",
        "DISPLAY_CHAT_IDS",
    ] {
        assert!(lookup(name).unwrap().file, "{name}");
    }
    for name in [
        "HEARTBEAT_FILE",
        "CHAT_TYPES",
        "TG_ACCOUNT_1_CHAT_TYPES",
        "SKIP_TOPIC_IDS",
        "VIEWER_USERNAME",
        "DB_PATH",
    ] {
        assert!(!lookup(name).unwrap().file, "{name}");
    }
}

#[test]
fn every_chat_and_folder_id_list_is_a_list() {
    for s in settings().filter(|s| is_id_list(s.name)) {
        assert!(s.list && s.file, "{}", s.name);
    }
    for name in [
        "SKIP_TOPIC_IDS",
        "OIDC_ADMIN_USERS",
        "AUTH_PROXY_ADMIN_USERS",
        "OIDC_USER_MAP",
    ] {
        let row = lookup(name).unwrap();
        assert!(row.list && !row.file, "{name}");
    }
    for name in [
        "CHAT_TYPES",
        "CORS_ORIGINS",
        "TRANSCRIPTION_TYPES",
        "EVENT_WEBHOOK_EVENTS",
    ] {
        assert!(!lookup(name).unwrap().list, "{name}");
    }
}

#[test]
fn roles_are_classified() {
    for s in settings() {
        assert!(!(s.backup_only && s.viewer_only), "{}", s.name);
    }
    for name in [
        "TELEGRAM_API_HASH",
        "TELEGRAM_API_ID",
        "TELEGRAM_PHONE",
        "TG_ACCOUNT_1_API_HASH",
        "SESSION_DIR",
        "SESSION_NAME",
        "DELETION_MODE",
        "SCHEDULE",
        "EVENT_WEBHOOK_URL",
        "TRANSCRIPTION_API_KEY",
        "HEARTBEAT_FILE",
    ] {
        assert!(lookup(name).unwrap().backup_only, "{name}");
    }
    for name in [
        "VIEWER_PASSWORD",
        "VIEWER_USERNAME",
        "ALLOW_ANONYMOUS_VIEWER",
        "TRUST_PROXY_HEADERS",
        "SECURE_COOKIES",
        "OIDC_CLIENT_SECRET",
        "VAPID_PRIVATE_KEY",
        "TRANSCRIPTION_WEBHOOK_SECRET",
        "DISPLAY_CHAT_IDS",
        "HEALTHCHECK_URL",
    ] {
        assert!(lookup(name).unwrap().viewer_only, "{name}");
    }
    for name in [
        "BACKUP_PATH",
        "DATABASE_URL",
        "DB_TYPE",
        "DB_PATH",
        "POSTGRES_PASSWORD",
        "INTERNAL_PUSH_SECRET",
        "TRANSCRIPTION_ENABLED",
        "TRANSCRIPTION_URL",
        "MEDIA_MAX_DOWNLOAD_ATTEMPTS",
        "VIEWER_HOST",
        "VIEWER_PORT",
        "THUMBNAIL_CACHE_DIR",
        "LOG_LEVEL",
        "TZ",
    ] {
        let row = lookup(name).unwrap();
        assert!(!row.backup_only && !row.viewer_only, "{name}");
    }
}

#[test]
fn ignored_names_are_reported_only() {
    let ignored: BTreeSet<_> = settings().filter(|s| s.ignored).map(|s| s.name).collect();
    let expected: BTreeSet<_> = [
        "ALEMBIC_CONFIG",
        "AVATAR_REFRESH_HOURS",
        "FORENSIC_MODE",
        "HASH_ALGORITHM",
        "LISTEN_ALBUMS",
        "MASS_OPERATION_BUFFER_DELAY",
        "MEDIA_PATH",
        "SESSION_PATH",
        "SQLITE_PATH",
        "TELEGRAM_PHONE_CODE_HASH",
    ]
    .into_iter()
    .collect();
    assert_eq!(ignored, expected);
    for s in settings().filter(|s| s.ignored) {
        assert_eq!(s.default, None, "{}", s.name);
        assert!(
            !s.secret && !s.list && !s.file && !s.backup_only && !s.viewer_only,
            "{}",
            s.name
        );
    }
}

#[test]
fn security_booleans_default_to_false() {
    for name in ["ALLOW_ANONYMOUS_VIEWER", "TRUST_PROXY_HEADERS", "DB_ECHO"] {
        assert_eq!(lookup(name).unwrap().default, Some("false"), "{name}");
    }
    let cookies = lookup("SECURE_COOKIES").unwrap();
    assert_eq!(cookies.default, Some(""), "empty means detect");
}

#[test]
fn derived_defaults_are_unset() {
    for name in [
        "DB_PATH",
        "SESSION_DIR",
        "SCHEDULE",
        "THUMBNAIL_CACHE_DIR",
        "TRANSCRIPTION_MAX_UPLOAD_MB",
        "VIEWER_HOST",
        "VIEWER_PORT",
        "MEDIA_PATH",
        "TG_ACCOUNT_1_LABEL",
        "TG_ACCOUNT_1_SESSION_NAME",
        "TG_ACCOUNT_1_CHAT_TYPES",
    ] {
        assert_eq!(lookup(name).unwrap().default, None, "{name}");
    }
}

#[test]
fn docs_cover_every_row_once() {
    let page = docs();
    assert_eq!(page, docs(), "deterministic");
    assert!(page.starts_with("# Environment variables\n"));
    for s in settings() {
        let cell = format!("| `{}` |", s.name);
        assert_eq!(page.matches(&cell).count(), 1, "{}", s.name);
    }
    for heading in ["## Settings", "## Per-account settings", "## Ignored names"] {
        assert_eq!(page.matches(heading).count(), 1, "{heading}");
    }
    let settings_at = page.find("## Settings").unwrap();
    let accounts_at = page.find("## Per-account settings").unwrap();
    let ignored_at = page.find("## Ignored names").unwrap();
    assert!(settings_at < accounts_at && accounts_at < ignored_at);
    for s in settings() {
        let at = page.find(&format!("| `{}` |", s.name)).unwrap();
        let in_ignored = at > ignored_at;
        let in_accounts = at > accounts_at && at < ignored_at;
        assert_eq!(in_ignored, s.ignored, "{}", s.name);
        assert_eq!(in_accounts, s.name.starts_with("TG_ACCOUNT_"), "{}", s.name);
    }
}

#[test]
fn docs_rows_render_classifications() {
    let page = docs();
    let line = |name: &str| {
        page.lines()
            .find(|l| l.starts_with(&format!("| `{name}` |")))
            .unwrap_or_else(|| panic!("{name}"))
            .to_owned()
    };
    for l in page.lines().filter(|l| l.starts_with("| `")) {
        let cells = l.replace("\\|", "").matches('|').count();
        assert_eq!(cells, 6, "{l}");
    }
    assert_eq!(
        line("TELEGRAM_API_HASH"),
        "| `TELEGRAM_API_HASH` | unset | backup | secret, `_FILE` | <span id=\"telegram_api_hash\"></span>API hash of the single account, from my.telegram.org. |"
    );
    assert!(line("GROUPS_INCLUDE_CHAT_IDS").contains("| empty | backup | list, `_FILE` |"));
    assert!(line("CHAT_TYPES").contains("| `private,groups,channels` | backup |  |"));
    assert!(line("DB_PATH").contains("| unset | backup, viewer |  |"));
    assert!(line("VIEWER_PASSWORD").contains("| empty | viewer | secret, `_FILE` |"));
    assert!(line("LISTEN_ALBUMS").contains("| — | — |  |"));
    assert!(line("TG_ACCOUNT_<N>_CHAT_IDS").contains("| unset | backup | list, `_FILE` |"));
}

#[test]
fn docs_never_print_secret_values() {
    // Secrets carry no default, so the page can only say unset or empty.
    let page = docs();
    for s in settings().filter(|s| s.secret) {
        let line = page
            .lines()
            .find(|l| l.starts_with(&format!("| `{}` |", s.name)))
            .unwrap();
        let default = line.split(" | ").nth(1).unwrap();
        assert!(matches!(default, "unset" | "empty"), "{line}");
    }
}

#[test]
fn docs_keep_the_ids_the_9x_page_had() {
    let page = docs();
    let ids = [
        "telegram-credentials",
        "multiple-accounts",
        "proxy",
        "schedule-and-paths",
        "chat-filters",
        "media",
        "backup-tuning",
        "listener",
        "event-webhook",
        "transcription",
        "database",
        "realtime",
        "viewer-access",
        "viewer-display",
        "notifications",
        "logging",
        "health-and-image",
        "scripts-only",
        "database_path",
        "database_dir",
        "tg_account_n_filter",
        "include_chat_ids",
        "include_folder_ids",
        "exclude_chat_ids",
    ];
    for id in ids {
        assert_eq!(
            page.matches(&format!("<span id=\"{id}\"></span>")).count(),
            1,
            "{id}"
        );
    }
    assert!(page.contains("\n## Ignored names {#removed-settings}\n"));
    assert!(page.contains("\n## How settings are read\n"));
}

#[test]
fn the_reference_page_is_the_generated_one() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../docs/reference/environment-variables.md");
    if std::env::var_os("TA_BLESS_DOCS").is_some() {
        std::fs::write(&path, docs()).unwrap();
    }
    let page = std::fs::read_to_string(&path)
        .unwrap()
        .replace("\r\n", "\n");
    assert!(
        page == docs(),
        "docs/reference/environment-variables.md is stale. Run: TA_BLESS_DOCS=1 cargo test -p ta-config --lib the_reference_page_is_the_generated_one"
    );
}
