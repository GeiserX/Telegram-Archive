use std::path::Path;
use std::{fs, process::Command};
use ta_config::{ChatType, Config, DeletionMode, Ids, LogLevel, PushMode};

#[test]
fn viewer_defaults_need_no_credentials_or_disk() {
    let c = Config::from_map(std::iter::empty::<(&str, &str)>()).unwrap();
    assert_eq!(c.accounts.len(), 1);
    assert!(!c.indexed_accounts);
    assert!(c.validate_credentials().is_err());
    assert!(c.accounts[0].api_id.is_none());
    assert_eq!(c.session_name, "telegram_backup");
    // 9.x takes os.path.abspath of both defaults: unchanged on POSIX, and on
    // Windows the current drive, such as D:\data\backups.
    let abspath = |path: &str| std::path::absolute(path).unwrap();
    assert_eq!(c.backup_path, abspath("/data/backups"));
    assert_eq!(c.session_dir, abspath("/data/session"));
    assert_eq!(c.media_path, c.backup_path.join("media"));
    assert_eq!(c.database_path, c.backup_path.join("telegram_backup.db"));
    assert_eq!(
        c.filters.chat_types,
        [ChatType::Private, ChatType::Groups, ChatType::Channels]
    );
    assert_eq!(c.whitelist_resolve_dialog_limit, 1000);
    assert!(c.media.download_media && c.deduplicate_media);
    assert!(!c.media.parallel_download_enabled && !c.media.skip_media_delete_existing);
    assert_eq!(c.media.get_max_media_size_bytes(), 100 << 20);
    assert_eq!(
        (
            c.media.download_timeout_seconds,
            c.media.dialog_flood_sleep_threshold,
            c.media.media_flood_sleep_threshold
        ),
        (3600, 60, 60)
    );
    assert_eq!(
        (
            c.media.max_filename_bytes,
            c.media.max_media_download_attempts
        ),
        (143, 5)
    );
    assert_eq!(
        (c.batch_size, c.checkpoint_interval, c.gap_threshold),
        (100, 1, 50)
    );
    assert!(
        !c.fill_gaps && !c.verify_media && !c.exclude_delete_existing && !c.follow_chat_migrations
    );
    let l = &c.listener;
    assert!(
        l.enable_listener
            && l.listen_edits
            && l.listen_new_messages
            && l.listen_new_messages_media
            && l.listen_reactions
            && l.listen_chat_actions
    );
    assert!(!l.listen_deletions);
    assert_eq!(l.schedule, "0 3 * * *");
    assert_eq!(l.deletion_mode, DeletionMode::Soft);
    assert_eq!(
        (l.mass_operation_threshold, l.mass_operation_window_seconds),
        (10, 30)
    );
    assert_eq!(c.viewer.viewer_timezone.name(), "Europe/Madrid");
    assert_eq!(c.viewer.stats_calculation_hour, 3);
    assert_eq!(c.viewer.push_notifications, PushMode::Basic);
    assert!(c.viewer.show_stats && !c.viewer.enable_notifications);
    assert_eq!(c.log_level, LogLevel::Info);
    assert!(!c.log_chat_titles);
    assert!(c.warnings.is_empty());
    let settings = c.telegram_client_settings("System", "1.2.3-extra", "1");
    assert_eq!(settings.system_version, "System 1.2.3");
    assert_eq!(settings.device_model, "Telegram Archive");
    assert_eq!(settings.flood_sleep_threshold, 0);
    assert_eq!(
        c.telegram_client_settings("", "", "1").system_version,
        "Unknown"
    );
}

#[test]
fn paths_preserve_empty_and_alias_precedence() {
    let cwd = std::env::current_dir().unwrap();
    let c = Config::from_map([
        ("BACKUP_PATH", ""),
        ("SESSION_DIR", ""),
        ("DATABASE_PATH", "x/../db"),
        ("DATABASE_DIR", "unused"),
        ("DB_PATH", "other"),
    ])
    .unwrap();
    assert_eq!(c.backup_path, cwd);
    assert_eq!(c.session_path, cwd.join("telegram_backup"));
    assert_eq!(c.database_path, cwd.join("db"));
    let c = Config::from_map([
        ("DATABASE_DIR", "store"),
        ("DB_PATH", "other"),
        ("BACKUP_PATH", "some/archive///"),
    ])
    .unwrap();
    assert_eq!(c.database_path, cwd.join("store/telegram_backup.db"));
    assert_eq!(c.session_dir, cwd.join("some/session"));
    let c = Config::from_map([("DATABASE_DIR", ""), ("DB_PATH", "other")]).unwrap();
    assert_eq!(c.database_path, cwd.join("other"));
}

#[test]
fn dotenv_discovery_precedence_and_directory_creation() {
    // A subprocess gives each scenario a clean environment without unsafe
    // process-wide mutation or reads from a developer's actual dotenv file.
    if let Ok(scenario) = std::env::var("TA_CONFIG_SYNTHETIC_CHILD") {
        let result = Config::from_env();
        if scenario == "invalid" {
            assert!(result.unwrap_err().to_string().contains("DELETION_MODE"));
            assert!(Path::new("process/archive").is_dir());
            return;
        }
        let c = result.unwrap();
        assert!(c.backup_path.ends_with("process/archive"));
        assert!(c.backup_path.is_dir() && c.session_dir.is_dir());
        assert!(c.database_path.parent().unwrap().is_dir());
        assert!(!c.media_path.exists());
        assert!(c.filters.chat_types.is_empty());
        assert_eq!(c.listener.schedule, "0 */6 * * *");
        assert_eq!(c.telegram_device_model, "synthetic # model");
        assert_eq!(c.batch_size, 23);
        assert_eq!(c.database_option("DB_TYPE"), Some("postgresql"));
        assert_eq!(c.database_timeout, 2.);
        assert_eq!(c.event_webhook.body_template, "line\nnext");
        assert_eq!(c.media.media_open_cmd, "$ROOT");
        assert_eq!(c.warnings.len(), 1);
        fs::write("../telegram_archive/.env", "BATCH_SIZE=999").unwrap();
        assert_eq!(Config::from_env().unwrap().batch_size, 23);
        assert!(std::env::var_os("BATCH_SIZE").is_none());
        assert_eq!(ta_config::environment::var("BATCH_SIZE").unwrap(), "23");
        assert_eq!(ta_config::environment::var("ROOT").unwrap(), "process");
        return;
    }
    for scenario in ["valid", "invalid"] {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        fs::create_dir(&work).unwrap();
        fs::write(
            root.path().join(".env"),
            r#"export ROOT=file
BACKUP_PATH="${ROOT}/archive"
DATABASE_DIR=db
DB_TYPE=postgresql
DATABASE_TIMEOUT=2
CHAT_TYPES=private
DOWNLOAD_MEDIA=off # ignore
ENABLE_LISTENER=NO
TELEGRAM_DEVICE_MODEL='synthetic # model'
BATCH_SIZE=100
BATCH_SIZE=${UNSET:-23}
EVENT_WEBHOOK_BODY_TEMPLATE="line\nnext"
MEDIA_OPEN_CMD=$ROOT
ignored invalid line
"#,
        )
        .unwrap();
        // Keep the test executable outside the checkout so its module lookup
        // cannot read the developer's dotenv file. Exercise module discovery
        // from an unrelated working directory and the standalone fallback.
        let executable = root.path().join("synthetic-config-test");
        copy_outside_this_process(&std::env::current_exe().unwrap(), &executable);
        if scenario == "valid" {
            let module = root.path().join("telegram_archive");
            fs::create_dir(&module).unwrap();
            fs::write(module.join("config.py"), "").unwrap();
            fs::rename(root.path().join(".env"), module.join(".env")).unwrap();
            fs::write(work.join(".env"), "BATCH_SIZE=888").unwrap();
        }
        let status = Command::new(executable)
            .current_dir(&work)
            .env_clear()
            .env("TA_CONFIG_SYNTHETIC_CHILD", scenario)
            .env("ROOT", "process")
            .env("CHAT_TYPES", "")
            .env(
                "DELETION_MODE",
                if scenario == "invalid" { "" } else { "soft" },
            )
            .args([
                "--exact",
                "dotenv_discovery_precedence_and_directory_creation",
            ])
            .status()
            .unwrap();
        assert!(status.success());
    }
}

#[test]
fn an_installed_capture_snapshot_still_prepares_storage() {
    // A subprocess, because the snapshot is installed once per process.
    if let Some(root) = std::env::var_os("TA_CONFIG_INSTALL_CHILD") {
        let archive = Path::new(&root).join("data/archive");
        let values = [(
            "BACKUP_PATH".to_owned(),
            archive.to_str().unwrap().to_owned(),
        )];
        ta_config::v10::Loaded::read(ta_config::v10::Role::Backup, values.into(), None, true)
            .install()
            .unwrap();
        // A backup snapshot is never handed to the viewer.
        assert!(Config::viewer_from_env().is_err());
        assert!(!archive.exists());
        let c = Config::from_env().unwrap();
        assert!(c.backup_path.is_dir() && c.session_dir.is_dir());
        assert!(c.database_path.parent().unwrap().is_dir());
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .env_clear()
        .env("TA_CONFIG_INSTALL_CHILD", root.path())
        .args([
            "--exact",
            "an_installed_capture_snapshot_still_prepares_storage",
        ])
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn an_installed_viewer_snapshot_is_never_handed_to_the_backup() {
    // A subprocess, because the snapshot is installed once per process.
    if let Some(root) = std::env::var_os("TA_CONFIG_VIEWER_CHILD") {
        let values = [(
            "BACKUP_PATH".to_owned(),
            Path::new(&root)
                .join("archive")
                .to_str()
                .unwrap()
                .to_owned(),
        )];
        ta_config::v10::Loaded::read(ta_config::v10::Role::Viewer, values.into(), None, true)
            .install()
            .unwrap();
        assert!(Config::from_env().is_err());
        // Control: the viewer gets its own snapshot.
        Config::viewer_from_env().unwrap();
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .env_clear()
        .env("TA_CONFIG_VIEWER_CHILD", root.path())
        .args([
            "--exact",
            "an_installed_viewer_snapshot_is_never_handed_to_the_backup",
        ])
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn a_native_env_only_setup_passes_strict_without_the_dotenv_hint() {
    // A child in an empty directory, with the binary outside any checkout, so
    // neither a developer's .env nor a 9.x checkout around it is found.
    if std::env::var_os("TA_CONFIG_NATIVE_CHILD").is_some() {
        assert!(!Path::new(".env").exists());
        let native = |items: &[(&str, &str)]| {
            ta_config::v10::Loaded::read(
                ta_config::v10::Role::Backup,
                items.iter().map(|&(k, v)| (k.into(), v.into())).collect(),
                None,
                false,
            )
        };
        let hint = |loaded: &ta_config::v10::Loaded| {
            loaded
                .report
                .warnings
                .iter()
                .any(|w| w.starts_with("No local .env found"))
        };
        let loaded = native(&[("CHAT_IDS", "1"), ("BATCH_SIZE", "7")]);
        assert!(!hint(&loaded), "{:?}", loaded.report.warnings);
        let (mut out, mut err) = (vec![], vec![]);
        let args = ["check".to_owned(), "--strict".to_owned()];
        assert_eq!(
            ta_config::v10::commands::run(&args, &loaded.report, &mut out, &mut err),
            0,
            "{}",
            String::from_utf8_lossy(&out)
        );
        assert!(hint(&native(&[])));
        assert!(hint(&native(&[("PATH", "/usr/bin")])));
        assert!(hint(&native(&[
            ("INCLUDE_CHAT_IDS", "1"),
            ("BATCH_SIZE", "7")
        ])));
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("work");
    fs::create_dir(&work).unwrap();
    let executable = root.path().join("synthetic-native-test");
    copy_outside_this_process(&std::env::current_exe().unwrap(), &executable);
    let status = Command::new(executable)
        .current_dir(&work)
        .env_clear()
        .env("TA_CONFIG_NATIVE_CHILD", "1")
        .args([
            "--exact",
            "a_native_env_only_setup_passes_strict_without_the_dotenv_hint",
        ])
        .status()
        .unwrap();
    assert!(status.success());
}

#[test]
fn strict_bool_vocabulary_and_bounded_numeric_parsing() {
    for (value, expected) in [
        ("1", true),
        (" YES ", true),
        ("on", true),
        ("TrUe", true),
        ("", true),
        ("off", false),
        ("NO", false),
        (" 0 ", false),
        ("false", false),
    ] {
        assert_eq!(
            Config::from_map([("DOWNLOAD_MEDIA", value)])
                .unwrap()
                .media
                .download_media,
            expected
        );
    }
    for key in [
        "DOWNLOAD_MEDIA",
        "DOWNLOAD_CHAT_DESCRIPTION",
        "SKIP_MEDIA_DELETE_EXISTING",
        "EXCLUDE_DELETE_EXISTING",
        "DOWNLOAD_YOUTUBE_VIDEOS",
        "YOUTUBE_VIDEOS_DELETE_EXISTING",
        "SYNC_DELETIONS_EDITS",
        "VERIFY_MEDIA",
        "FILL_GAPS",
        "ENABLE_LISTENER",
        "LISTEN_EDITS",
        "LISTEN_DELETIONS",
        "LISTEN_NEW_MESSAGES",
        "LISTEN_NEW_MESSAGES_MEDIA",
        "LISTEN_CHAT_ACTIONS",
        "LISTEN_REACTIONS",
        "DEDUPLICATE_MEDIA",
        "ENABLE_NOTIFICATIONS",
        "SHOW_STATS",
        "PARALLEL_DOWNLOAD_ENABLED",
        "FOLLOW_CHAT_MIGRATIONS",
        "EVENT_WEBHOOK_ENABLED",
        "LOG_CHAT_TITLES",
        "TRANSCRIPTION_ENABLED",
        "TRANSCRIPTION_DIARIZE",
    ] {
        assert!(
            Config::from_map([(key, " ")])
                .unwrap_err()
                .to_string()
                .contains(key)
        );
    }
    for (key, value) in [
        ("BATCH_SIZE", "1__0"),
        ("REACTION_DEBOUNCE_SECONDS", "inf"),
        ("REACTION_RESWEEP_DAYS", "NaN"),
        ("SYNC_DELETIONS_EDITS_DAYS", "1e999"),
        ("MASS_OPERATION_THRESHOLD", "0"),
        ("MASS_OPERATION_WINDOW_SECONDS", "-1"),
        ("DELETION_MODE", ""),
    ] {
        assert!(
            Config::from_map([(key, value)])
                .unwrap_err()
                .to_string()
                .contains(key)
        );
    }
    let c = Config::from_map([
        ("BATCH_SIZE", " -1_0 "),
        ("CHECKPOINT_INTERVAL", "-1"),
        ("DATABASE_TIMEOUT", "nan"),
        ("ENABLE_LISTENER", "off"),
        ("SCHEDULE", " "),
        ("REACTION_DEBOUNCE_SECONDS", "-1"),
        ("REACTION_RESWEEP_MAX_PER_CHAT", "0"),
        ("REACTION_RESWEEP_BATCH_DELAY_SECONDS", "-2"),
        ("DELETION_MODE", " HARD "),
        ("SYNC_DELETIONS_EDITS", "1"),
        ("SYNC_DELETIONS_EDITS_DAYS", "2.5_1"),
        ("SYNC_DELETIONS_EDITS_OLDER_PER_RUN", "40"),
    ])
    .unwrap();
    assert_eq!(c.batch_size, -10);
    assert_eq!(c.checkpoint_interval, 1);
    assert_eq!(c.database_timeout, 60.);
    assert_eq!(c.listener.schedule, " ");
    assert_eq!(c.listener.deletion_mode, DeletionMode::Hard);
    assert_eq!(c.listener.reaction_debounce_seconds, 0.1);
    assert_eq!(c.listener.reaction_resweep_max_per_chat, 1);
    assert_eq!(c.listener.reaction_resweep_batch_delay_seconds, 0.);
    assert_eq!(c.sync_deletions_edits_window(), 2.51);
    assert_eq!(c.sync_deletions_edits_older_budget(), 40);
    let c = Config::from_map([
        ("SYNC_DELETIONS_EDITS_DAYS", "1e100"),
        ("SYNC_DELETIONS_EDITS_OLDER_PER_RUN", "10"),
    ])
    .unwrap();
    assert_eq!(c.sync_deletions_edits_window(), 0.);
    assert_eq!(c.sync_deletions_edits_older_budget(), 0);
}

#[test]
fn viewer_fallbacks_and_raw_values() {
    let c = Config::from_map([
        ("VIEWER_TIMEZONE", "invalid"),
        ("STATS_CALCULATION_HOUR", "24"),
        ("LOG_LEVEL", "warn"),
        ("PUSH_NOTIFICATIONS", " FULL "),
        ("DISPLAY_CHAT_IDS", "7,-8,7"),
        ("VAPID_CONTACT", ""),
    ])
    .unwrap();
    assert_eq!(c.warnings.len(), 2);
    assert_eq!(c.viewer.viewer_timezone.name(), "UTC");
    assert_eq!(c.viewer.stats_calculation_hour, 3);
    assert_eq!(c.log_level, LogLevel::Warning);
    assert_eq!(c.viewer.push_notifications, PushMode::Basic);
    assert_eq!(c.viewer.display_chat_ids, Ids::from([-8, 7]));
    assert!(c.viewer.vapid_contact.is_empty());
}

#[test]
fn media_validation_and_parallel_thresholds() {
    for (raw, expected) in [
        ("-1", 4),
        ("6", 4),
        ("128", 128),
        ("255", 128),
        ("511", 256),
        ("513", 512),
        ("bad", 512),
    ] {
        let c = Config::from_map([("PARALLEL_DOWNLOAD_PART_SIZE_KB", raw)]).unwrap();
        assert_eq!(
            c.media.get_parallel_download_part_size_bytes(),
            expected * 1024
        );
    }
    for bad in ["pdf", "image/*", ";charset=binary", "a/b/c", "a/.x"] {
        assert!(
            Config::from_map([
                ("DOWNLOAD_MEDIA", "off"),
                ("DOWNLOAD_DOCUMENT_MIME_TYPES", bad)
            ])
            .is_err()
        );
    }
    assert!(
        Config::from_map([("DOWNLOAD_MEDIA", "off"), ("DOWNLOAD_MEDIA_TYPES", "geo")]).is_err()
    );
    let c = Config::from_map([
        ("PARALLEL_DOWNLOAD_CONNECTIONS", "12"),
        ("PARALLEL_DOWNLOAD_MIN_SIZE_MB", "-1"),
        ("MAX_MEDIA_SIZE_MB", "0"),
        ("DOWNLOAD_MEDIA_TYPES", "PHOTO, document"),
        (
            "DOWNLOAD_DOCUMENT_MIME_TYPES",
            "Application/PDF; charset=binary,application/x-synthetic-unknown,application/x-synthetic-other",
        ),
        ("YOUTUBE_VIDEOS_DELETE_EXISTING", "true"),
        ("DOWNLOAD_YOUTUBE_VIDEOS", "true"),
    ])
    .unwrap();
    let m = &c.media;
    assert_eq!(m.parallel_download_connections, 8);
    assert_eq!(m.get_parallel_download_min_size_bytes(), 1 << 20);
    assert_eq!(m.get_max_media_size_bytes(), i64::MAX);
    assert!(m.should_download_media_type(Some("photo")));
    assert!(!m.should_download_media_type(None));
    assert!(m.document_mime_allowed(Some("application/pdf; charset=x"), None));
    assert!(m.document_mime_allowed(Some("text/plain"), Some("scan.PDF")));
    assert!(!m.document_mime_allowed(None, Some("file.pdf.zip")));
    assert!(!m.document_mime_allowed(None, Some("folder/...pdf")));
    assert!(m.document_mime_allowed(None, Some(".scan.pdf")));
    assert!(!m.should_delete_youtube_videos());
    let unknown = "No filename extension is known for application/x-synthetic-other, application/x-synthetic-unknown; documents carrying one of these types are matched by their declared MIME type only";
    assert_eq!(c.warnings, [unknown]);
}

#[test]
fn python_decimal_digits_in_numbers_and_chat_ids() {
    let config = Config::from_map([
        ("BATCH_SIZE", "１_٢"),
        ("DATABASE_TIMEOUT", "१२.５"),
        ("DISPLAY_CHAT_IDS", "-𝟟,９"),
    ])
    .unwrap();
    assert_eq!(config.batch_size, 12);
    assert_eq!(config.database_timeout, 12.5);
    assert_eq!(config.viewer.display_chat_ids, Ids::from([-7, 9]));
    for invalid in ["１__２", "_١", "1²", "⒑", "１_"] {
        assert!(Config::from_map([("BATCH_SIZE", invalid)]).is_err());
    }
}

// Python's os.path.join keeps a same-drive folder for `C:work`; Path::join
// would drop it. The string rule itself is tested on every platform.
#[cfg(windows)]
#[test]
fn drive_relative_session_name_stays_in_the_session_folder() {
    let session = Path::new(r"C:\data\session\work");
    let c = Config::from_map([
        ("SESSION_DIR", r"C:\data\session"),
        ("SESSION_NAME", "C:work"),
    ])
    .unwrap();
    assert_eq!(c.session_path, session);
    assert_eq!(c.accounts[0].session_path, session);
    let c = Config::from_map([
        ("SESSION_DIR", r"C:\data\session"),
        ("TG_ACCOUNT_1_API_ID", "1"),
        ("TG_ACCOUNT_1_API_HASH", "hash"),
        ("TG_ACCOUNT_1_PHONE_NUMBER", "phone"),
        ("TG_ACCOUNT_1_SESSION_NAME", "C:work"),
    ])
    .unwrap();
    assert_eq!(c.accounts[0].session_path, session);
}

// The reviewer's drive-relative names, through the real Windows join.
#[cfg(windows)]
#[test]
fn drive_relative_session_names_cannot_reach_the_lock_or_the_folder() {
    for name in [
        "C:.tg-archive.lock",
        "C:.tg-archive.lock.session",
        "c:.TG-Archive.LOCK",
        "C:",
        "C:.",
        "C:..",
    ] {
        let env = [("SESSION_DIR", r"C:\data\session"), ("SESSION_NAME", name)];
        assert!(Config::from_map(env).is_err(), "{name}");
        let env = [
            ("SESSION_DIR", r"C:\data\session"),
            ("TG_ACCOUNT_1_API_ID", "1"),
            ("TG_ACCOUNT_1_API_HASH", "hash"),
            ("TG_ACCOUNT_1_PHONE_NUMBER", "phone"),
            ("TG_ACCOUNT_1_SESSION_NAME", name),
        ];
        assert!(Config::from_map(env).is_err(), "{name}");
    }
}

#[test]
fn a_folder_that_cannot_be_created_is_named() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("file");
    fs::write(&file, "").unwrap();
    let error = |path: &Path| {
        let config = Config::from_map([
            ("BACKUP_PATH", path.to_str().unwrap()),
            ("SESSION_DIR", root.path().to_str().unwrap()),
        ]);
        config
            .unwrap()
            .ensure_directories()
            .unwrap_err()
            .to_string()
    };
    let inside = file.join("backups");
    let message = error(&inside);
    assert!(message.contains(inside.to_str().unwrap()), "{message}");
    assert!(!message.contains("chown"), "{message}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = root.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        // Root may write anywhere, so this half needs an ordinary user.
        if fs::create_dir(locked.join("probe")).is_err() {
            let message = error(&locked.join("backups"));
            assert!(
                message.contains("locked/backups: permission denied. "),
                "{message}"
            );
            assert!(
                message.contains("The backup container expects UID 1000."),
                "{message}"
            );
            assert!(message.contains("sudo chown -R 1000:1000"), "{message}");
        }
    }
}

/// Copy an executable without ever holding a write descriptor on it here.
/// A child forked by another test thread could inherit that descriptor, and
/// running the copy would then fail with "Text file busy". `cp` holds it in
/// its own process instead, and closes it before it exits.
fn copy_outside_this_process(from: &Path, to: &Path) {
    if cfg!(unix) {
        let status = Command::new("cp").arg(from).arg(to).status().unwrap();
        assert!(status.success(), "cp exited with {status}");
    } else {
        fs::copy(from, to).unwrap();
    }
}
