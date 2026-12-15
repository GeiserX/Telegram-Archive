// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
fn read(role: Role, items: &[(&str, &str)]) -> Loaded {
    Loaded::read(
        role,
        items.iter().map(|&(k, v)| (k.into(), v.into())).collect(),
        None,
        true,
    )
}

#[test]
fn aliases_respect_the_old_priority_and_do_not_prepare_storage() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("not-created");
    let path = base.to_str().unwrap();
    let loaded = read(
        Role::Backup,
        &[
            ("BACKUP_PATH", path),
            ("DATABASE_PATH", "picked.db"),
            ("DATABASE_DIR", "ignored"),
            ("DB_PATH", "unused.db"),
            ("INCLUDE_CHAT_IDS", "1"),
            ("GLOBAL_INCLUDE_CHAT_IDS", "2"),
            ("EXCLUDE_CHAT_IDS", "3"),
            ("GLOBAL_EXCLUDE_CHAT_IDS", ""),
            ("INCLUDE_FOLDER_IDS", "4"),
        ],
    );
    let cfg = loaded.config().unwrap();
    assert!(cfg.database_path.ends_with("picked.db"));
    assert_eq!(cfg.filters.global.include_ids, [2].into());
    assert_eq!(cfg.filters.global.exclude_ids, [3].into());
    assert_eq!(cfg.filters.global.include_folder_ids, [4].into());
    assert!(!base.exists());
    assert_eq!(loaded.report.warnings.len(), 5);
    let loaded = read(
        Role::Backup,
        &[("DATABASE_DIR", "dir"), ("DB_PATH", "unused.db")],
    );
    assert!(
        loaded
            .config()
            .unwrap()
            .database_path
            .ends_with("dir/telegram_backup.db")
    );
}

#[test]
fn file_values_and_empty_lists_are_role_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("list");
    let name = path.to_str().unwrap();
    fs::write(&path, "7,8\r\n9\n").unwrap();
    let loaded = read(Role::Backup, &[("CHAT_IDS_FILE", name), ("CHAT_IDS", "")]);
    assert_eq!(loaded.config().unwrap().filters.chat_ids, [7, 8, 9].into());
    assert_eq!(loaded.report.sources["CHAT_IDS"], "CHAT_IDS_FILE");
    assert!(
        read(Role::Backup, &[("CHAT_IDS_FILE", name), ("CHAT_IDS", "1")])
            .config()
            .is_none()
    );
    for content in [b" ,\r\n".to_vec(), vec![0xff], vec![b'1'; 1024 * 1024 + 1]] {
        fs::write(&path, content).unwrap();
        assert!(
            read(Role::Backup, &[("CHAT_IDS_FILE", name)])
                .config()
                .is_none()
        );
    }
    fs::write(&path, "synthetic\n\n").unwrap();
    let loaded = read(Role::Viewer, &[("VIEWER_PASSWORD_FILE", name)]);
    assert_eq!(loaded.report.values["VIEWER_PASSWORD"], "synthetic\n");
    fs::remove_file(&path).unwrap();
    assert!(
        read(Role::Backup, &[("VIEWER_PASSWORD_FILE", name)])
            .config()
            .is_some()
    );
    assert!(
        read(Role::Viewer, &[("VIEWER_PASSWORD_FILE", name)])
            .config()
            .is_none()
    );
    assert!(
        read(Role::Viewer, &[("DELETION_MODE", "invalid")])
            .config()
            .is_some()
    );
}

#[test]
fn grouped_diagnostics_precede_side_effects() {
    let report = read(
        Role::Backup,
        &[
            ("BATCH_SIZE", "bad"),
            ("DELETION_MODE", "maybe"),
            ("CHAT_IDS", "malformed"),
            ("LOG_LEVEL", "nope"),
            ("LISTEN_DELETION", "true"),
        ],
    )
    .report;
    let issues = report.errors.join("\n");
    for key in ["BATCH_SIZE", "DELETION_MODE", "CHAT_IDS"] {
        assert!(issues.contains(key), "{issues}");
    }
    assert!(
        report
            .warnings
            .iter()
            .any(|s| s.contains("LISTEN_DELETIONS"))
    );
    assert!(report.warnings.iter().any(|s| s.contains("LOG_LEVEL")));
    assert!(!issues.contains("malformed"));
    for key in ["ALLOW_ANONYMOUS_VIEWER", "TRUST_PROXY_HEADERS", "DB_ECHO"] {
        let loaded = read(Role::Viewer, &[(key, "1")]);
        assert!(loaded.config().is_none(), "{key}");
        assert!(read(Role::Viewer, &[(key, "true")]).config().is_some());
    }
    let empty = read(Role::Backup, &[("CHAT_TYPES", "")]);
    assert!(empty.config().unwrap().filters.chat_types.is_empty());
    assert!(
        empty
            .report
            .warnings
            .iter()
            .any(|s| s.contains("CHAT_TYPES"))
    );
}

#[test]
fn explicit_dotenv_never_overwrites_environment() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("override");
    fs::write(&path, "BATCH_SIZE=6\nCHAT_IDS=4,5\n").unwrap();
    let loaded = Loaded::read(
        Role::Backup,
        Values::from([("BATCH_SIZE".into(), "7".into())]),
        Some(&path),
        false,
    );
    assert_eq!(loaded.config().unwrap().batch_size, 7);
    assert_eq!(loaded.report.sources["BATCH_SIZE"], "environment");
    assert_eq!(loaded.report.sources["CHAT_IDS"], "--env-file");
}

#[test]
fn every_index_reports_its_own_missing_credentials() {
    let loaded = read(
        Role::Backup,
        &[
            ("TG_ACCOUNT_1_API_ID", "broken"),
            ("TG_ACCOUNT_3_LABEL", "only"),
            ("BATCH_SIZE", "bad"),
        ],
    );
    let messages = loaded.report.errors.join("\n");
    for key in [
        "TG_ACCOUNT_1_API_ID",
        "TG_ACCOUNT_1_API_HASH",
        "TG_ACCOUNT_1_PHONE_NUMBER",
        "TG_ACCOUNT_2_API_ID",
        "TG_ACCOUNT_3_API_HASH",
        "TG_ACCOUNT_3_PHONE_NUMBER",
        "BATCH_SIZE",
    ] {
        assert!(messages.contains(key), "{key} missing in {messages}");
    }
}
#[test]
fn migration_keeps_viewer_settings_without_reading_its_files() {
    let loaded = read(
        Role::Backup,
        &[
            ("VIEWER_PASSWORD_FILE", "/nonexistent/viewer"),
            ("VIEWER_USERNAME", "example"),
            ("CHAT_TYPES", ""),
            ("OIDC_CLIENT_SECRET", "private-example"),
        ],
    );
    assert!(loaded.config().is_some());
    assert!(
        !loaded
            .effective()
            .any(|(k, _)| k == "VIEWER_PASSWORD" || k == "OIDC_CLIENT_SECRET")
    );
    let mut out = vec![];
    let mut err = vec![];
    assert_eq!(
        commands::run(
            &["migrate".to_owned()],
            &loaded.migration_report(),
            &mut out,
            &mut err
        ),
        0
    );
    let text = String::from_utf8(out).unwrap();
    for line in [
        "# VIEWER_PASSWORD_FILE=",
        "VIEWER_USERNAME=example",
        "# OIDC_CLIENT_SECRET=",
        "CHAT_TYPES=",
    ] {
        assert!(text.contains(line), "missing {line} in {text}");
    }
    assert!(!text.contains("private-example") && !text.contains("/nonexistent/viewer"));
}

#[test]
fn migration_checks_the_viewer_values_it_prints() {
    let loaded = read(Role::Backup, &[("DISPLAY_CHAT_IDS", "abc")]);
    assert!(loaded.config().is_some());
    let report = loaded.migration_report();
    assert_eq!(report.errors.len(), 1, "{:?}", report.errors);
    assert!(
        report.errors[0].starts_with("DISPLAY_CHAT_IDS: "),
        "{:?}",
        report.errors
    );
    let report = read(Role::Backup, &[("DISPLAY_CHAT_IDS", "1,2")]).migration_report();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
}

#[test]
fn native_upgrade_finds_a_skipped_checkout_without_loading_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let nested = root.join("other/bin");
    fs::create_dir_all(&nested).unwrap();
    let old = root.join(".env");
    fs::write(&old, b"\xff").unwrap();
    let lookup = |selected: &Path| legacy_dotenv(std::iter::once(nested.clone()), selected);
    assert_eq!(lookup(&nested.join(".env")), None);
    fs::create_dir(root.join("telegram_archive")).unwrap();
    fs::write(root.join("telegram_archive/config.py"), "").unwrap();
    fs::write(root.join("pyproject.toml"), "").unwrap();
    assert_eq!(lookup(&nested.join(".env")), Some(old.clone()));
    assert_eq!(lookup(&old), None);
    let explicit = nested.join("custom");
    fs::write(&explicit, "BATCH_SIZE=8").unwrap();
    let loaded = Loaded::read(Role::Backup, Values::new(), Some(&explicit), false);
    assert_eq!(loaded.config().unwrap().batch_size, 8);
    assert!(
        !loaded
            .report
            .warnings
            .iter()
            .any(|s| s.contains("checkout"))
    );
}

#[test]
fn combined_migration_reports_viewer_conflicts_without_opening_viewer_files() {
    let loaded = read(
        Role::Backup,
        &[
            ("VIEWER_PASSWORD", "synthetic"),
            ("VIEWER_PASSWORD_FILE", "/never/read"),
            ("AUTH_SESSION_DAYS", "bad"),
        ],
    );
    assert!(loaded.config().is_some());
    let report = loaded.migration_report();
    assert_eq!(report.errors.len(), 2);
    assert!(report.errors.iter().any(|e| e.contains("both set")));
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("AUTH_SESSION_DAYS"))
    );
    let explicit = read(Role::Backup, &[("CHAT_TYPES", "NONE")]);
    assert!(explicit.config().is_some());
    assert_eq!(explicit.migration_report().values["CHAT_TYPES"], "none");
    let viewer = read(Role::Viewer, &[("CHAT_TYPES", "none")]);
    assert!(!viewer.migration_report().values.contains_key("CHAT_TYPES"));
}

#[test]
fn an_invalid_part_size_falls_back_with_a_warning() {
    for (raw, used) in [
        ("100", 64),
        ("2", 4),
        ("-8", 4),
        ("4096", 512),
        ("big", 512),
    ] {
        let loaded = read(Role::Backup, &[("PARALLEL_DOWNLOAD_PART_SIZE_KB", raw)]);
        let config = loaded.config().unwrap();
        assert_eq!(config.media.parallel_download_part_size_kb, used, "{raw}");
        assert!(
            loaded
                .report
                .warnings
                .iter()
                .any(|w| w == &format!("PARALLEL_DOWNLOAD_PART_SIZE_KB is invalid. Using {used}.")),
            "{raw}: {:?}",
            loaded.report.warnings
        );
    }
    for raw in ["", "4", "256", "512"] {
        let loaded = read(Role::Backup, &[("PARALLEL_DOWNLOAD_PART_SIZE_KB", raw)]);
        assert!(
            !loaded
                .report
                .warnings
                .iter()
                .any(|w| w.contains("PARALLEL_DOWNLOAD_PART_SIZE_KB")),
            "{raw}"
        );
    }
}

#[test]
fn a_boolean_9x_read_as_false_is_refused_with_its_name_and_value() {
    for key in ["ALLOW_ANONYMOUS_VIEWER", "TRUST_PROXY_HEADERS", "DB_ECHO"] {
        for (raw, shown) in [
            ("1", "1"),
            ("yes", "yes"),
            ("ON", "ON"),
            (" TRUE ", "\" TRUE \""),
        ] {
            let loaded = read(Role::Viewer, &[(key, raw)]);
            assert!(loaded.config().is_none(), "{key}={raw:?}");
            assert!(
                loaded.report.errors.contains(&format!(
                    "{key}={shown}: 9.x read this value as false; set true or false explicitly."
                )),
                "{key}={raw:?}: {:?}",
                loaded.report.errors
            );
        }
        for raw in ["true", "TRUE", "false", "0", "no", ""] {
            let loaded = read(Role::Viewer, &[(key, raw)]);
            assert!(
                !loaded.report.errors.iter().any(|e| e.contains("9.x read")),
                "{key}={raw:?}"
            );
        }
    }
}

#[test]
fn an_empty_account_chat_types_inherits_without_a_warning() {
    let loaded = read(
        Role::Backup,
        &[
            ("TG_ACCOUNT_1_API_ID", "1"),
            ("TG_ACCOUNT_1_API_HASH", "example-hash"),
            ("TG_ACCOUNT_1_PHONE_NUMBER", "+10000000000"),
            ("TG_ACCOUNT_1_CHAT_TYPES", ""),
        ],
    );
    let config = loaded.config().unwrap();
    assert_eq!(config.accounts[0].filters.chat_types.len(), 3);
    assert!(
        !loaded
            .report
            .warnings
            .iter()
            .any(|w| w.contains("CHAT_TYPES")),
        "{:?}",
        loaded.report.warnings
    );
    let global = read(Role::Backup, &[("CHAT_TYPES", "")]);
    assert!(
        global
            .report
            .warnings
            .iter()
            .any(|w| w == "CHAT_TYPES selects no types. Write none to make that explicit.")
    );
}

#[test]
fn oidc_warnings_follow_9x_for_optional_and_unpaired_settings() {
    let warned = |items: &[(&str, &str)]| {
        let loaded = read(Role::Viewer, items);
        (loaded.report.warnings, loaded.report.errors)
    };
    let incomplete = "OIDC_* is set but incomplete, single sign-on is OFF; missing: OIDC_ISSUER, OIDC_CLIENT_ID, OIDC_CLIENT_SECRET, OIDC_REDIRECT_URI";
    for key in [
        "OIDC_ADMIN_USERS",
        "OIDC_DEFAULT_ACCESS",
        "OIDC_SCOPES",
        "OIDC_USERNAME_CLAIM",
        "OIDC_USER_MAP",
    ] {
        let (warnings, _) = warned(&[(key, "example")]);
        assert!(
            warnings.iter().any(|w| w == incomplete),
            "{key}: {warnings:?}"
        );
    }
    let full = [
        ("OIDC_ISSUER", "https://issuer.example"),
        ("OIDC_CLIENT_ID", "example-client"),
        ("OIDC_CLIENT_SECRET", "example-value"),
        (
            "OIDC_REDIRECT_URI",
            "https://viewer.example/auth/oidc/callback",
        ),
    ];
    let off =
        "OIDC_* is set but single sign-on is OFF: it needs VIEWER_USERNAME and VIEWER_PASSWORD";
    let (warnings, errors) = warned(&full);
    assert!(errors.iter().all(|e| !e.contains("OIDC")), "{errors:?}");
    assert!(warnings.iter().any(|w| w == off), "{warnings:?}");
    let mut paired = full.to_vec();
    paired.extend([
        ("VIEWER_USERNAME", "example"),
        ("VIEWER_PASSWORD", "example-value"),
    ]);
    let (warnings, _) = warned(&paired);
    assert!(
        !warnings.iter().any(|w| w.starts_with("OIDC_*")),
        "{warnings:?}"
    );
    // As in 9.x, a value of only spaces is unset.
    let (warnings, errors) = warned(&[("OIDC_ISSUER", "   ")]);
    assert!(errors.iter().all(|e| !e.contains("OIDC")), "{errors:?}");
    assert!(
        !warnings.iter().any(|w| w.starts_with("OIDC_*")),
        "{warnings:?}"
    );
    // 9.x warns and keeps password login when only part of OIDC is set.
    let mut partial = vec![("OIDC_ISSUER", "https://issuer.example")];
    partial.extend(&paired[4..]);
    let loaded = read(Role::Viewer, &partial);
    assert!(loaded.config().is_some(), "{:?}", loaded.report.errors);
    let missing = "OIDC_* is set but incomplete, single sign-on is OFF; missing: OIDC_CLIENT_ID, OIDC_CLIENT_SECRET, OIDC_REDIRECT_URI";
    assert_eq!(
        loaded
            .report
            .warnings
            .iter()
            .filter(|w| w.starts_with("OIDC_*"))
            .collect::<Vec<_>>(),
        [missing],
    );
}

#[test]
fn a_native_env_only_setup_passes_strict_without_the_dotenv_hint() {
    // The crate directory has no .env, so this exercises the native lookup.
    assert!(!Path::new(".env").exists());
    let native = |items: &[(&str, &str)]| {
        Loaded::read(
            Role::Backup,
            items.iter().map(|&(k, v)| (k.into(), v.into())).collect(),
            None,
            false,
        )
    };
    let hint = |loaded: &Loaded| {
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
        commands::run(&args, &loaded.report, &mut out, &mut err),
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
}

#[test]
fn a_schedule_the_scheduler_rejects_fails_the_check() {
    for (schedule, error) in [
        (
            "not-a-cron",
            "SCHEDULE: Wrong number of fields; got 1, expected 5.",
        ),
        (" ", "SCHEDULE: Wrong number of fields; got 0, expected 5."),
        (
            "0 25 * * *",
            "SCHEDULE: Invalid cron expression for field hour.",
        ),
    ] {
        let loaded = read(Role::Backup, &[("SCHEDULE", schedule)]);
        assert!(loaded.config().is_none(), "{schedule:?}");
        assert_eq!(loaded.report.errors, [error], "{schedule:?}");
    }
    // An unset value uses the default, and a valid one keeps its weekday hint.
    assert!(read(Role::Backup, &[("SCHEDULE", "")]).config().is_some());
    let loaded = read(Role::Backup, &[("SCHEDULE", "0 3 * * 1")]);
    assert!(loaded.config().is_some(), "{:?}", loaded.report.errors);
    assert!(
        loaded
            .report
            .warnings
            .iter()
            .any(|w| w.starts_with("SCHEDULE uses Monday"))
    );
}

#[test]
fn a_bad_postgres_port_fails_only_when_the_options_choose_the_database() {
    let pg = [("DB_TYPE", "postgresql"), ("POSTGRES_PORT", "bad")];
    let loaded = read(Role::Backup, &pg);
    assert!(loaded.config().is_none());
    assert_eq!(
        loaded.report.errors,
        ["POSTGRES_PORT must be an integer from 1 to 65535."]
    );
    // The connection parses the value as it is, so a space is refused too.
    let spaced = read(
        Role::Backup,
        &[("DB_TYPE", "postgres"), ("POSTGRES_PORT", " 5432")],
    );
    assert!(spaced.config().is_none());
    let mut url = pg.to_vec();
    url.push(("DATABASE_URL", "postgresql://archive@db.invalid/telegram"));
    assert!(read(Role::Backup, &url).config().is_some());
    assert!(read(Role::Backup, &pg[1..]).config().is_some());
    assert!(
        read(Role::Backup, &[pg[0], ("POSTGRES_PORT", "5433")])
            .config()
            .is_some()
    );
}

#[test]
fn an_incomplete_account_does_not_hide_the_errors_of_complete_ones() {
    let account = |n: &'static str, hash: &'static str, session: &'static str| {
        [
            (["TG_ACCOUNT_", n, "_API_ID"].concat(), n.to_owned()),
            (["TG_ACCOUNT_", n, "_API_HASH"].concat(), hash.to_owned()),
            (
                ["TG_ACCOUNT_", n, "_PHONE_NUMBER"].concat(),
                ["+1000000000", n].concat(),
            ),
            (
                ["TG_ACCOUNT_", n, "_SESSION_NAME"].concat(),
                session.to_owned(),
            ),
        ]
    };
    let mut items: Vec<(String, String)> = vec![];
    items.extend(account("1", "", "first"));
    items.extend(account("2", "example", ".."));
    items.extend(account("4", "example", "fourth"));
    let refs: Vec<(&str, &str)> = items
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let errors = read(Role::Backup, &refs).report.errors;
    for expected in [
        "TG_ACCOUNT_1_API_HASH: missing required setting.",
        "TG_ACCOUNT_3_API_ID: missing account, indexes must start at 1 with no gaps.",
    ] {
        assert!(
            errors.iter().any(|e| e == expected),
            "{expected}: {errors:?}"
        );
    }
    assert!(
        errors
            .iter()
            .any(|e| e.starts_with("TG_ACCOUNT_2_SESSION_NAME: ")),
        "{errors:?}"
    );
    assert_eq!(errors.len(), 3, "{errors:?}");
}

#[test]
fn filter_override_warnings_follow_each_account() {
    let overrides = |items: &[(&str, &str)]| {
        read(Role::Backup, items)
            .report
            .warnings
            .into_iter()
            .filter(|w| w.contains(" overrides "))
            .collect::<Vec<_>>()
    };
    let global = [("CHAT_IDS", "1"), ("GLOBAL_INCLUDE_CHAT_IDS", "2")];
    assert_eq!(
        overrides(&global),
        ["CHAT_IDS overrides GLOBAL_INCLUDE_CHAT_IDS."]
    );
    let account = [
        ("TG_ACCOUNT_1_API_ID", "1"),
        ("TG_ACCOUNT_1_API_HASH", "example"),
        ("TG_ACCOUNT_1_PHONE_NUMBER", "+10000000001"),
    ];
    // `none` clears the inherited whitelist, so the include list applies.
    let mut cleared = [&global[..], &account[..]].concat();
    cleared.push(("TG_ACCOUNT_1_CHAT_IDS", "none"));
    assert_eq!(overrides(&cleared), Vec::<String>::new());
    let mut own = [&global[..1], &account[..]].concat();
    own.push(("TG_ACCOUNT_1_GROUPS_INCLUDE_CHAT_IDS", "3"));
    assert_eq!(
        overrides(&own),
        ["CHAT_IDS overrides TG_ACCOUNT_1_GROUPS_INCLUDE_CHAT_IDS."]
    );
    let mut whitelist = [&global[1..], &account[..]].concat();
    whitelist.push(("TG_ACCOUNT_1_CHAT_IDS", "4"));
    assert_eq!(
        overrides(&whitelist),
        ["TG_ACCOUNT_1_CHAT_IDS overrides GLOBAL_INCLUDE_CHAT_IDS."]
    );
}

#[test]
fn a_renamed_file_list_gets_one_rollback_hint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ids");
    fs::write(&path, "1\n2\n").unwrap();
    let loaded = read(
        Role::Backup,
        &[("INCLUDE_CHAT_IDS_FILE", path.to_str().unwrap())],
    );
    assert_eq!(
        loaded.config().unwrap().filters.global.include_ids,
        [1, 2].into()
    );
    assert_eq!(
        loaded.report.rollback,
        ["9.x cannot load INCLUDE_CHAT_IDS_FILE. Supply INCLUDE_CHAT_IDS before rollback."],
    );
}
