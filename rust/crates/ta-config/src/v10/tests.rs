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
    let broken = "expected the numeric API ID from https://my.telegram.org/apps.";
    assert!(messages.contains(&format!("TG_ACCOUNT_1_API_ID: {broken}")));
    assert!(messages.contains("BATCH_SIZE: expected an integer."));
    let single = read(Role::Backup, &[("TELEGRAM_API_ID", "your_api_id")]);
    let messages = single.report.errors.join("\n");
    assert!(
        messages.contains(&format!("TELEGRAM_API_ID: {broken}")),
        "{messages}"
    );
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
fn oidc_warnings_need_a_required_setting() {
    let warned = |items: &[(&str, &str)]| {
        let loaded = read(Role::Viewer, items);
        (loaded.report.warnings, loaded.report.errors)
    };
    // The 9.x Compose file passes every name, empty or with a default.
    let mut stock = vec![
        ("OIDC_ISSUER", ""),
        ("OIDC_CLIENT_ID", ""),
        ("OIDC_CLIENT_SECRET", ""),
        ("OIDC_REDIRECT_URI", ""),
    ];
    for optional in [
        ("OIDC_ADMIN_USERS", "example"),
        ("OIDC_DEFAULT_ACCESS", "none"),
        ("OIDC_SCOPES", "openid email profile"),
        ("OIDC_USERNAME_CLAIM", "email"),
        ("OIDC_USER_MAP", "example"),
    ] {
        stock.push(optional);
        for items in [&[optional][..], &stock] {
            let (warnings, _) = warned(items);
            assert!(
                !warnings.iter().any(|w| w.contains("OIDC")),
                "{items:?}: {warnings:?}"
            );
        }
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
        // Commands still start, as in 9.x; only the check reports it.
        let loaded = read(Role::Backup, &[("SCHEDULE", schedule)]);
        assert!(loaded.config().is_some(), "{schedule:?}");
        assert!(loaded.report.errors.is_empty(), "{schedule:?}");
        assert_eq!(
            loaded.schedule_error().as_deref(),
            Some(error),
            "{schedule:?}"
        );
    }
    // An invalid account must not hide the schedule error from the check.
    let loaded = read(
        Role::Backup,
        &[("SCHEDULE", "not-a-cron"), ("TG_ACCOUNT_1_LABEL", "only")],
    );
    assert!(loaded.config().is_none());
    assert_eq!(
        loaded.schedule_error().as_deref(),
        Some("SCHEDULE: Wrong number of fields; got 1, expected 5.")
    );
    // An unset value uses the default, and a valid one keeps its weekday hint.
    let loaded = read(Role::Backup, &[("SCHEDULE", "")]);
    assert_eq!(loaded.schedule_error(), None);
    let loaded = read(Role::Backup, &[("SCHEDULE", "0 3 * * 1")]);
    assert!(loaded.config().is_some(), "{:?}", loaded.report.errors);
    assert_eq!(loaded.schedule_error(), None);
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
    // Every reader gets the value without the blanks that 9.x accepts.
    let spaced = read(
        Role::Backup,
        &[("DB_TYPE", "postgres"), ("POSTGRES_PORT", " 5432 ")],
    );
    assert!(spaced.config().is_some());
    assert_eq!(spaced.get("POSTGRES_PORT").unwrap(), "5432");
    let empty = read(Role::Backup, &[pg[0], ("POSTGRES_PORT", " ")]);
    assert!(empty.config().is_none());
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

/// The listener delivers the webhook, so a webhook that is off needs none.
#[test]
fn only_a_valid_webhook_asks_for_the_listener() {
    let warnings = |url: &str| -> Vec<String> {
        read(
            Role::Backup,
            &[
                ("ENABLE_LISTENER", "false"),
                ("EVENT_WEBHOOK_ENABLED", "true"),
                ("EVENT_WEBHOOK_URL", url),
            ],
        )
        .report
        .warnings
        .into_iter()
        .filter(|warning| warning.contains("EVENT_WEBHOOK"))
        .collect()
    };
    assert_eq!(
        warnings("ftp://x"),
        ["EVENT_WEBHOOK_URL requires an HTTP(S) hostname - event webhook disabled"]
    );
    assert_eq!(
        warnings("https://hook.invalid/x"),
        ["EVENT_WEBHOOK_ENABLED needs ENABLE_LISTENER to deliver live events."]
    );
}

/// Previews of 10.0 listed LOG_FORMAT, and nothing read it.
#[test]
fn a_leftover_log_format_is_silent() {
    assert!(super::registry::lookup("LOG_FORMAT").is_none());
    for role in [Role::Backup, Role::Viewer] {
        let said = |values: &[(&str, &str)]| {
            let report = read(role, values).report;
            (report.errors, report.warnings)
        };
        assert_eq!(said(&[("LOG_FORMAT", "json")]), said(&[]));
    }
}

/// Compose gives LOG_LEVEL to both services, and the viewer never reads it.
#[test]
fn log_level_is_silent_on_the_viewer() {
    assert!(super::registry::lookup("LOG_LEVEL").unwrap().backup_only);
    for level in ["", "INFO", "ERROR", "nope", "DEBUG # verbose"] {
        let values = [("LOG_LEVEL", level), ("ALLOW_ANONYMOUS_VIEWER", "true")];
        let viewer = read(Role::Viewer, &values);
        assert!(viewer.config().is_some(), "{level}");
        let (mut out, mut err) = (vec![], vec![]);
        let args = ["check", "--strict"].map(str::to_owned);
        let code = super::commands::run(&args, &viewer.report, &mut out, &mut err);
        let out = String::from_utf8(out).unwrap();
        assert_eq!((code, err), (0, vec![]), "{level}: {out}");
        assert!(!out.contains("LOG_LEVEL"), "{level}: {out}");
    }
}

#[test]
fn an_event_that_older_versions_reject_gets_a_rollback_hint() {
    let hints = |events| {
        read(Role::Backup, &[("EVENT_WEBHOOK_EVENTS", events)])
            .report
            .rollback
    };
    assert_eq!(
        hints("message_edited, Message_New"),
        ["Before 9.16.0, message_new in EVENT_WEBHOOK_EVENTS turns the webhook off."],
    );
    assert!(hints("message_edited,message_deleted").is_empty());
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

#[test]
fn migration_keeps_the_viewer_parser_warnings() {
    let report = read(
        Role::Backup,
        &[
            ("VIEWER_TIMEZONE", "not-a-zone"),
            ("STATS_CALCULATION_HOUR", "25"),
        ],
    )
    .migration_report();
    assert_eq!(report.errors, Vec::<String>::new());
    for expected in [
        "Unknown VIEWER_TIMEZONE, using UTC",
        "STATS_CALCULATION_HOUR must be in 0-23, using 3",
    ] {
        let count = report.warnings.iter().filter(|w| *w == expected).count();
        assert_eq!(count, 1, "{expected}: {:?}", report.warnings);
    }
    // Control: valid viewer values add no warning.
    let report = read(
        Role::Backup,
        &[("VIEWER_TIMEZONE", "UTC"), ("STATS_CALCULATION_HOUR", "4")],
    )
    .migration_report();
    assert_eq!(report.warnings, Vec::<String>::new());
}

#[test]
fn a_numbering_gap_is_one_error_and_later_accounts_keep_their_names() {
    let errors = read(Role::Backup, &[("TG_ACCOUNT_60_LABEL", "example")])
        .report
        .errors;
    let gaps: Vec<&String> = errors
        .iter()
        .filter(|e| e.contains("missing account"))
        .collect();
    assert_eq!(
        gaps,
        [
            "TG_ACCOUNT_1_API_ID to TG_ACCOUNT_59_API_ID: missing accounts, indexes must start at 1 with no gaps."
        ],
        "{errors:?}"
    );
    // Account 5 is checked as account 5: its own errors keep its number.
    let accounts = |second: &'static str| {
        let key = |field: &str| format!("TG_ACCOUNT_{second}_{field}");
        vec![
            ("TG_ACCOUNT_1_API_ID".to_owned(), "1"),
            ("TG_ACCOUNT_1_API_HASH".to_owned(), "example"),
            ("TG_ACCOUNT_1_PHONE_NUMBER".to_owned(), "+10000000001"),
            (key("API_ID"), "5"),
            (key("API_HASH"), "example"),
            (key("PHONE_NUMBER"), "+10000000005"),
            (key("SESSION_NAME"), ".."),
        ]
    };
    let errors = |second| {
        let items = accounts(second);
        let refs: Vec<(&str, &str)> = items.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        read(Role::Backup, &refs).report.errors
    };
    assert_eq!(
        errors("5"),
        [
            "TG_ACCOUNT_2_API_ID to TG_ACCOUNT_4_API_ID: missing accounts, indexes must start at 1 with no gaps.",
            "TG_ACCOUNT_5_SESSION_NAME: must end in a file name.",
        ]
    );
    // Control: the same accounts without a gap report only the bad name.
    assert_eq!(
        errors("2"),
        ["TG_ACCOUNT_2_SESSION_NAME: must end in a file name."]
    );
}

#[test]
fn a_huge_sparse_account_index_is_checked_without_materializing_the_gap() {
    // A pasted Telegram id as the index must not allocate one entry per gap.
    let started = std::time::Instant::now();
    let errors = read(Role::Backup, &[("TG_ACCOUNT_1000000000_LABEL", "example")])
        .report
        .errors;
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
    assert!(
        errors.iter().any(|e| e
            == "TG_ACCOUNT_1_API_ID to TG_ACCOUNT_999999999_API_ID: missing accounts, indexes must start at 1 with no gaps."),
        "{errors:?}"
    );
    assert!(errors.len() < 10, "{errors:?}");
}

#[test]
fn transport_settings_from_the_env_file_reach_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.env");
    fs::write(
        &file,
        "NO_PROXY=recipient.invalid\nhttps_proxy=http://file.invalid\nhttp_proxy=http://file.invalid\nSSL_CERT_FILE=/certs/ca.pem\nTA_CONTAINER=1\n",
    )
    .unwrap();
    let loaded = Loaded::read(
        Role::Backup,
        [("HTTP_PROXY".to_owned(), "http://process.invalid".to_owned())].into(),
        Some(&file),
        true,
    );
    assert_eq!(
        loaded.get("NO_PROXY").map(String::as_str),
        Some("recipient.invalid")
    );
    assert_eq!(
        loaded.get("SSL_CERT_FILE").map(String::as_str),
        Some("/certs/ca.pem")
    );
    assert_eq!(
        loaded.get("https_proxy").map(String::as_str),
        Some("http://file.invalid")
    );
    // The process spelling hides the file's other spelling of that variable.
    assert_eq!(
        loaded.get("HTTP_PROXY").map(String::as_str),
        Some("http://process.invalid")
    );
    assert_eq!(loaded.get("http_proxy"), None);
    // Launcher controls still come only from the process.
    assert_eq!(loaded.get("TA_CONTAINER"), None);
}

#[test]
fn migrate_names_the_transport_settings_it_cannot_print() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.env");
    fs::write(
        &file,
        "HTTP_PROXY=http://proxy.invalid:3128\nno_proxy=skip.invalid\nSSL_CERT_FILE=/certs/ca.pem\n",
    )
    .unwrap();
    let process: Values = [(
        "HTTPS_PROXY".to_owned(),
        "http://env.invalid:3128".to_owned(),
    )]
    .into();
    let loaded = Loaded::read(Role::Backup, process, Some(&file), true);
    let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
    commands::run(
        &["migrate".to_owned()],
        &loaded.migration_report(),
        &mut out,
        &mut err,
    );
    let out = String::from_utf8(out).unwrap();
    for name in ["HTTP_PROXY", "no_proxy", "SSL_CERT_FILE"] {
        assert!(out.contains(&format!("# {name}=\n")), "{name}: {out}");
    }
    assert!(out.contains("# set in --env-file, not printed"), "{out}");
    // The values may hold credentials, so none is printed.
    for value in ["proxy.invalid", "skip.invalid", "ca.pem", "env.invalid"] {
        assert!(!out.contains(value), "{value}: {out}");
    }
    // Control: a process setting stays in the environment that sets it.
    assert!(!out.contains("HTTPS_PROXY"), "{out}");
}

#[test]
fn migrate_puts_file_transport_settings_in_the_backup_only_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.env");
    fs::write(
        &file,
        "HTTP_PROXY=http://fixture-user:fixture@proxy.invalid:3128\nno_proxy=skip.invalid\nSSL_CERT_FILE=/certs/ca.pem\n",
    )
    .unwrap();
    let loaded = Loaded::read(Role::Backup, Values::new(), Some(&file), true);
    let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
    commands::run(
        &["migrate".to_owned()],
        &loaded.migration_report(),
        &mut out,
        &mut err,
    );
    let out = String::from_utf8(out).unwrap();
    let (shared, backup_only) = out
        .split_once("# ===== telegram.env (read only by the backup)")
        .expect("backup-only section");
    // A proxy URL can carry credentials: the viewer must never be told to read it.
    for name in ["HTTP_PROXY", "no_proxy", "SSL_CERT_FILE"] {
        assert!(!shared.contains(name), "{name} in the shared file: {out}");
        assert!(
            backup_only.contains(&format!("# {name}=\n")),
            "{name}: {out}"
        );
    }
    assert!(!out.contains("fixture-user"), "{out}");
}

#[test]
fn a_huge_account_number_does_not_stop_the_other_checks() {
    let errors = read(
        Role::Backup,
        &[
            ("TG_ACCOUNT_18446744073709551615_LABEL", "example"),
            ("SYNC_DELETIONS_EDITS_DAYS", "bad"),
        ],
    )
    .report
    .errors;
    assert!(
        errors
            .iter()
            .any(|e| e.starts_with("SYNC_DELETIONS_EDITS_DAYS")),
        "{errors:?}"
    );
}

#[test]
fn an_orphan_account_override_does_not_hide_the_other_accounts_errors() {
    let errors = read(
        Role::Backup,
        &[
            ("TG_ACCOUNT_1_API_ID", "12345"),
            ("TG_ACCOUNT_1_API_HASH", "hash-not-real"),
            ("TG_ACCOUNT_1_PHONE_NUMBER", "+10000000001"),
            ("TG_ACCOUNT_1_CHAT_IDS", "abc"),
            ("TG_ACCOUNT_2_CHAT_IDS", "2"),
        ],
    )
    .report
    .errors;
    for prefix in ["TG_ACCOUNT_1_CHAT_IDS", "TG_ACCOUNT_2_"] {
        assert!(
            errors.iter().any(|e| e.starts_with(prefix)),
            "{prefix}: {errors:?}"
        );
    }
}

#[test]
fn an_empty_chat_types_migrates_as_none() {
    let migrate = |items: &[(&str, &str)]| {
        let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
        commands::run(
            &["migrate".to_owned()],
            &read(Role::Backup, items).migration_report(),
            &mut out,
            &mut err,
        );
        String::from_utf8(out).unwrap()
    };
    // Compose replaces an empty CHAT_TYPES= with every type, so the empty
    // selection is written as `none`.
    for empty in ["", " "] {
        let out = migrate(&[("CHAT_TYPES", empty)]);
        assert!(out.contains("\nCHAT_TYPES=none\n"), "{empty:?}: {out}");
    }
    // Control: an unset CHAT_TYPES stays unset.
    assert!(!migrate(&[]).contains("CHAT_TYPES="));
}

#[test]
fn an_empty_chat_id_list_turns_no_filter_off() {
    let overrides = |items: &[(&str, &str)]| {
        read(Role::Backup, items)
            .report
            .warnings
            .into_iter()
            .filter(|w| w.contains(" overrides "))
            .collect::<Vec<_>>()
    };
    // The parser drops empty entries, so `,,` selects no chats.
    assert_eq!(
        overrides(&[("CHAT_IDS", ",,"), ("GLOBAL_INCLUDE_CHAT_IDS", "2")]),
        Vec::<String>::new()
    );
    let account = [
        ("TG_ACCOUNT_1_API_ID", "1"),
        ("TG_ACCOUNT_1_API_HASH", "example"),
        ("TG_ACCOUNT_1_PHONE_NUMBER", "+10000000001"),
        ("TG_ACCOUNT_1_CHAT_IDS", ",,"),
        ("GLOBAL_INCLUDE_CHAT_IDS", "2"),
    ];
    assert_eq!(overrides(&account), Vec::<String>::new());
    // Control: one id among the empty entries is a whitelist.
    assert_eq!(
        overrides(&[("CHAT_IDS", ",1,"), ("GLOBAL_INCLUDE_CHAT_IDS", "2")]),
        ["CHAT_IDS overrides GLOBAL_INCLUDE_CHAT_IDS."]
    );
}

#[test]
fn a_duplicate_phone_does_not_hide_a_later_accounts_errors() {
    let errors = read(
        Role::Backup,
        &[
            ("TG_ACCOUNT_1_API_ID", "1"),
            ("TG_ACCOUNT_1_API_HASH", "example"),
            ("TG_ACCOUNT_1_PHONE_NUMBER", "+10000000001"),
            ("TG_ACCOUNT_2_API_ID", "2"),
            ("TG_ACCOUNT_2_API_HASH", "example"),
            ("TG_ACCOUNT_2_PHONE_NUMBER", "+10000000001"),
            ("TG_ACCOUNT_3_API_ID", "3"),
            ("TG_ACCOUNT_3_API_HASH", "example"),
            ("TG_ACCOUNT_3_PHONE_NUMBER", "+10000000003"),
            ("TG_ACCOUNT_3_CHAT_IDS", "abc"),
        ],
    )
    .report
    .errors;
    assert!(
        errors.iter().any(|e| e.contains("duplicate phone number")),
        "{errors:?}"
    );
    assert!(
        errors
            .iter()
            .any(|e| e.starts_with("TG_ACCOUNT_3_CHAT_IDS")),
        "{errors:?}"
    );
    // The recovery itself must not invent missing settings or accounts.
    assert!(!errors.iter().any(|e| e.contains("missing")), "{errors:?}");
}

#[test]
fn a_session_placeholder_never_takes_another_accounts_name() {
    let errors = read(
        Role::Backup,
        &[
            ("TG_ACCOUNT_1_API_ID", "1"),
            ("TG_ACCOUNT_1_API_HASH", "example"),
            ("TG_ACCOUNT_1_PHONE_NUMBER", "+10000000001"),
            ("TG_ACCOUNT_1_SESSION_NAME", ".."),
            ("TG_ACCOUNT_2_API_ID", "2"),
            ("TG_ACCOUNT_2_API_HASH", "example"),
            ("TG_ACCOUNT_2_PHONE_NUMBER", "+10000000002"),
            ("TG_ACCOUNT_2_SESSION_NAME", "tg-archive-check-1"),
            ("TG_ACCOUNT_2_CHAT_IDS", "abc"),
        ],
    )
    .report
    .errors;
    assert!(
        errors
            .iter()
            .any(|e| e.starts_with("TG_ACCOUNT_1_SESSION_NAME:")),
        "{errors:?}"
    );
    assert!(
        !errors.iter().any(|e| e.contains("same session file")),
        "{errors:?}"
    );
    // Account 2 stays complete, so its own errors are still reported.
    assert!(
        errors
            .iter()
            .any(|e| e.starts_with("TG_ACCOUNT_2_CHAT_IDS")),
        "{errors:?}"
    );
    assert!(!errors.iter().any(|e| e.contains("missing")), "{errors:?}");
}

fn session_placeholder_errors(other: &str) -> Vec<String> {
    read(
        Role::Backup,
        &[
            ("TG_ACCOUNT_1_API_ID", "1"),
            ("TG_ACCOUNT_1_API_HASH", "example"),
            ("TG_ACCOUNT_1_PHONE_NUMBER", "+10000000001"),
            ("TG_ACCOUNT_1_SESSION_NAME", ".."),
            ("TG_ACCOUNT_2_API_ID", "2"),
            ("TG_ACCOUNT_2_API_HASH", "example"),
            ("TG_ACCOUNT_2_PHONE_NUMBER", "+10000000002"),
            ("TG_ACCOUNT_2_SESSION_NAME", other),
            ("TG_ACCOUNT_2_CHAT_IDS", "abc"),
        ],
    )
    .report
    .errors
}

#[test]
fn a_session_placeholder_avoids_another_accounts_backup_and_wal_files() {
    for other in [
        "tg-archive-check-1.session.bak",
        "tg-archive-check-1.session-wal",
        "tg-archive-check-1.session.authenticated-wal",
    ] {
        let errors = session_placeholder_errors(other);
        assert!(
            errors
                .iter()
                .any(|e| e.starts_with("TG_ACCOUNT_1_SESSION_NAME:")),
            "{other}: {errors:?}"
        );
        assert!(
            !errors.iter().any(|e| e.contains("same session file")),
            "{other}: {errors:?}"
        );
        assert!(
            errors
                .iter()
                .any(|e| e.starts_with("TG_ACCOUNT_2_CHAT_IDS")),
            "{other}: {errors:?}"
        );
    }
}

#[test]
fn the_probe_and_the_scheduler_read_one_heartbeat_path() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("settings.env");
    fs::write(&file, "HEARTBEAT_FILE=${BACKUP_PATH}/beat\n").unwrap();
    // Inject the inputs: a HEARTBEAT_FILE in the test process must not
    // decide the result.
    let folders = || Values::from([("BACKUP_PATH".to_owned(), "/selected/backups".to_owned())]);
    let scheduler = Loaded::read(Role::Backup, folders(), Some(&file), false);
    let probe = Loaded::heartbeat_from(folders(), Some(&file), false).unwrap();
    assert_eq!(
        scheduler.get("HEARTBEAT_FILE").map(String::as_str),
        Some("/selected/backups/beat")
    );
    assert_eq!(scheduler.get("HEARTBEAT_FILE"), probe.get("HEARTBEAT_FILE"));
}

// A secret file can go away once it is loaded. The command runs with what the
// loader read, so its warnings come from that too.
#[test]
fn database_warnings_use_the_values_that_were_loaded() {
    const CONFLICT: &str = "DATABASE_URL overrides the conflicting DB_TYPE";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("url");
    fs::write(&path, "sqlite:///archive.db\n").unwrap();
    let loaded = read(
        Role::Backup,
        &[
            ("DATABASE_URL_FILE", path.to_str().unwrap()),
            ("DB_TYPE", "postgresql"),
        ],
    );
    let conflicts = |warnings: &[String]| {
        let conflict = |warning: &&String| warning.starts_with(CONFLICT);
        warnings.iter().filter(conflict).count()
    };
    assert_eq!(conflicts(&loaded.report.warnings), 1);
    assert_eq!(conflicts(&loaded.database_warnings()), 1);
    // Another value would not conflict.
    fs::write(&path, "postgresql://localhost/archive\n").unwrap();
    assert_eq!(conflicts(&loaded.database_warnings()), 1);
    fs::remove_file(&path).unwrap();
    assert_eq!(conflicts(&loaded.database_warnings()), 1);
}

#[test]
fn viewer_config_check_warns_when_no_login_method_is_configured() {
    let loaded = read(Role::Viewer, &[]);
    let all: Vec<&str> = loaded
        .report
        .errors
        .iter()
        .chain(loaded.report.warnings.iter())
        .map(String::as_str)
        .collect();
    assert!(
        all.iter().any(|m| {
            m.contains("VIEWER_USERNAME")
                && m.contains("VIEWER_PASSWORD")
                && m.contains("AUTH_PROXY_HEADER")
                && m.contains("ALLOW_ANONYMOUS_VIEWER")
        }),
        "expected missing viewer login method diagnostic, got: {all:?}"
    );
}

#[test]
fn viewer_auth_check_trims_whitespace_password_and_proxy_header() {
    let cases: &[(&str, &[(&str, &str)])] = &[
        (
            "whitespace-only password",
            &[("VIEWER_USERNAME", "admin"), ("VIEWER_PASSWORD", "   ")],
        ),
        (
            "whitespace-only username",
            &[("VIEWER_USERNAME", "   "), ("VIEWER_PASSWORD", "secret")],
        ),
        (
            "whitespace-only proxy header",
            &[("AUTH_PROXY_HEADER", "   ")],
        ),
        ("share-token-only (no password, proxy, or anonymous)", &[]),
    ];
    for (label, vars) in cases {
        let loaded = read(Role::Viewer, vars);
        assert!(
            loaded
                .report
                .warnings
                .iter()
                .any(|w| w.contains("Viewer authentication is not configured")),
            "{label}: expected missing-viewer-auth warning, got: {:?}",
            loaded.report.warnings
        );
    }
}

#[test]
fn unknown_db_type_is_an_error() {
    let loaded = read(Role::Backup, &[("DB_TYPE", "postgressql")]);
    assert!(
        loaded.report.errors.iter().any(|e| e.contains("DB_TYPE")),
        "expected DB_TYPE error, got errors={:?} warnings={:?}",
        loaded.report.errors,
        loaded.report.warnings
    );
}

#[test]
fn pip_venv_finds_dotenv_next_to_venv() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let bin = root.join(".venv/bin");
    fs::create_dir_all(&bin).unwrap();
    let env_file = root.join(".env");
    fs::write(&env_file, "BACKUP_PATH=/tmp/archive\n").unwrap();
    assert_eq!(
        legacy_dotenv(std::iter::once(bin), Path::new(".env")),
        Some(env_file)
    );
}

#[test]
fn invalid_retry_variables_warn_and_show_default() {
    for (key, default) in [
        ("MAX_FLOOD_RETRIES", "5"),
        ("MAX_FLOOD_WAIT_SECONDS", "3600"),
        ("BACKOFF_MIN_SECONDS", "2.0"),
        ("BACKOFF_MAX_SECONDS", "300.0"),
    ] {
        let loaded = read(Role::Backup, &[(key, "abc")]);
        assert!(
            loaded
                .report
                .warnings
                .iter()
                .any(|w| w.contains(key) && w.contains(default)),
            "{key}: expected warning naming {key} and {default}, got {:?}",
            loaded.report.warnings
        );
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = super::commands::run(
            &["show".into(), "--all".into()],
            &loaded.report,
            &mut out,
            &mut err,
        );
        assert_eq!(code, 0, "{key}: {}", String::from_utf8_lossy(&err));
        let shown = String::from_utf8(out).unwrap();
        let row = shown
            .lines()
            .find(|l| l.split_whitespace().next() == Some(key))
            .unwrap_or_else(|| panic!("missing {key} in\n{shown}"));
        assert!(
            !row.contains("abc") && row.contains(default),
            "{key}: config show reported invalid value: {row}"
        );
    }
}

#[test]
fn viewer_ignores_empty_session_dir_and_warns_on_non_empty() {
    let dir = tempfile::tempdir().unwrap();
    let backups = dir.path().join("backups");
    let session = dir.path().join("session");
    fs::create_dir(&backups).unwrap();
    fs::create_dir(&session).unwrap();
    let empty = read(Role::Viewer, &[("BACKUP_PATH", backups.to_str().unwrap())]);
    assert!(
        !empty
            .report
            .warnings
            .iter()
            .any(|w| w.contains("can see a session directory")),
        "empty session dir should not warn: {:?}",
        empty.report.warnings
    );
    fs::write(session.join("telegram_backup.session"), "").unwrap();
    let populated = read(Role::Viewer, &[("BACKUP_PATH", backups.to_str().unwrap())]);
    assert!(
        populated
            .report
            .warnings
            .iter()
            .any(|w| w.contains("can see a session directory")),
        "non-empty session dir should still warn: {:?}",
        populated.report.warnings
    );
}

#[test]
fn padded_db_type_is_rejected_without_trimming() {
    let loaded = read(Role::Backup, &[("DB_TYPE", " postgresql")]);
    assert!(
        loaded
            .report
            .errors
            .iter()
            .any(|e| e.contains("DB_TYPE: unsupported value ' postgresql'")),
        "expected unsupported DB_TYPE error, got {:?}",
        loaded.report.errors
    );
}

#[test]
fn backoff_overflow_seconds_warn_and_fall_back() {
    for (key, default) in [
        ("BACKOFF_MIN_SECONDS", "2.0"),
        ("BACKOFF_MAX_SECONDS", "300.0"),
    ] {
        let loaded = read(Role::Backup, &[(key, "1e300")]);
        assert!(
            loaded
                .report
                .warnings
                .iter()
                .any(|w| w.contains(key) && w.contains(default)),
            "{key}=1e300 must warn and fall back to {default}, got {:?}",
            loaded.report.warnings
        );
        assert_eq!(
            loaded.report.values.get(key).map(String::as_str),
            Some(default),
            "{key}=1e300 must resolve to {default}"
        );
    }
}

#[test]
fn python_dotenv_disabled_is_active_not_ignored_and_rejects_on() {
    for truthy in ["1", "true", "TRUE", "t", "T", "yes", "y", "Y"] {
        assert!(
            crate::env::dotenv_disabled(truthy),
            "{truthy} should disable dotenv"
        );
    }
    for falsy in ["", "0", "false", "no", "on", "ON"] {
        assert!(
            !crate::env::dotenv_disabled(falsy),
            "{falsy} must not disable dotenv"
        );
    }
    let row = super::registry::lookup("PYTHON_DOTENV_DISABLED").unwrap();
    assert!(
        !row.ignored,
        "PYTHON_DOTENV_DISABLED must not be marked ignored/unused"
    );
    let loaded = read(Role::Backup, &[("PYTHON_DOTENV_DISABLED", "1")]);
    assert!(
        !loaded
            .report
            .warnings
            .iter()
            .any(|w| w.contains("PYTHON_DOTENV_DISABLED is ignored")),
        "PYTHON_DOTENV_DISABLED should not emit ignored warning: {:?}",
        loaded.report.warnings
    );
}

/// Synthetic values for the names that Compose passes a second time.
fn login(prefix: &str) -> Vec<(String, String)> {
    [
        ("TELEGRAM_API_ID", "11"),
        ("TELEGRAM_API_HASH", "compose-hash-canary"),
        ("TELEGRAM_PHONE", "+15550100001"),
        ("TELEGRAM_PROXY_TYPE", "socks5"),
        ("TELEGRAM_PROXY_ADDR", "proxy.invalid"),
        ("TELEGRAM_PROXY_PORT", "1080"),
        ("TELEGRAM_PROXY_USERNAME", "proxy-user"),
        ("TELEGRAM_PROXY_PASSWORD", "compose-password-canary"),
        ("TELEGRAM_PROXY_RDNS", "true"),
    ]
    .map(|(name, value)| (format!("{prefix}{name}"), value.to_owned()))
    .into()
}

fn read_owned(items: impl IntoIterator<Item = (String, String)>) -> Loaded {
    Loaded::read(Role::Backup, items.into_iter().collect(), None, true)
}

#[test]
fn a_compose_value_fills_a_missing_or_empty_setting() {
    let direct = read_owned(login(""));
    assert!(
        direct.report.errors.is_empty(),
        "{:?}",
        direct.report.errors
    );
    assert!(direct.report.notices.is_empty() && direct.report.rollback.is_empty());
    for empty in [false, true] {
        let mut items = login("COMPOSE_");
        if empty {
            items.extend(login("").into_iter().map(|(name, _)| (name, String::new())));
        }
        let loaded = read_owned(items);
        assert!(
            loaded.report.errors.is_empty(),
            "{:?}",
            loaded.report.errors
        );
        assert_eq!(loaded.report.values, direct.report.values);
        for (name, _) in login("") {
            assert_eq!(
                loaded.report.sources[&name],
                format!("environment (COMPOSE_{name})")
            );
        }
        assert_eq!(loaded.report.notices.len(), 1);
        assert_eq!(loaded.report.rollback.len(), 1);
        let printed = format!(
            "{:?}{:?}{:?}",
            (&loaded.report.notices, &loaded.report.rollback),
            loaded.report.warnings,
            loaded.report.sources
        );
        assert!(printed.contains("TELEGRAM_API_HASH"));
        for (name, value) in login("") {
            if name != "TELEGRAM_API_ID" {
                assert!(!printed.contains(&format!(" {value}")), "{name}");
            }
        }
        assert!(!printed.contains("canary"));
    }
    // MTProxy takes no SOCKS5 login.
    let loaded = read(
        Role::Backup,
        &[
            ("COMPOSE_TELEGRAM_PROXY_TYPE", "mtproxy"),
            ("COMPOSE_TELEGRAM_PROXY_ADDR", "proxy.invalid"),
            ("COMPOSE_TELEGRAM_PROXY_PORT", "443"),
            (
                "COMPOSE_TELEGRAM_PROXY_SECRET",
                "00000000000000000000000000000000",
            ),
        ],
    );
    assert!(
        loaded.report.errors.is_empty(),
        "{:?}",
        loaded.report.errors
    );
    assert_eq!(
        loaded.report.values["TELEGRAM_PROXY_SECRET"],
        "0".repeat(32)
    );
}

#[test]
fn a_compose_value_never_wins_over_the_real_name() {
    let own: Vec<_> = login("");
    let mut items: Vec<_> = COMPOSE_NAMES
        .iter()
        .filter(|name| **name != "TELEGRAM_PROXY_SECRET")
        .map(|name| (format!("COMPOSE_{name}"), "other-canary".to_owned()))
        .collect();
    items.extend(own.clone());
    let loaded = read_owned(items);
    let direct = read_owned(own.clone());
    assert_eq!(loaded.report.values, direct.report.values);
    assert_eq!(loaded.report.sources, direct.report.sources);
    // A different value in the shell is not used, so say so without printing it.
    assert_eq!(loaded.report.notices.len(), 1);
    assert!(loaded.report.notices[0].contains("TELEGRAM_API_HASH, TELEGRAM_API_ID"));
    assert!(!loaded.report.notices[0].contains("canary"));
    // The same value from .env arrives twice in every plain install.
    let same = read_owned(own.into_iter().chain(login("COMPOSE_")));
    assert!(same.report.notices.is_empty(), "{:?}", same.report.notices);

    // A secret file is a value too, not a conflict with the shell.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hash");
    fs::write(&path, "from-file\n").unwrap();
    let loaded = read(
        Role::Backup,
        &[
            ("TELEGRAM_API_HASH", ""),
            ("TELEGRAM_API_HASH_FILE", path.to_str().unwrap()),
            ("COMPOSE_TELEGRAM_API_HASH", "other-canary"),
        ],
    );
    assert!(
        loaded.report.errors.is_empty(),
        "{:?}",
        loaded.report.errors
    );
    assert_eq!(loaded.report.values["TELEGRAM_API_HASH"], "from-file");
}

#[test]
fn a_compose_login_gives_numbered_accounts_nothing_new() {
    let accounts = [
        ("TG_ACCOUNT_1_API_ID", "21"),
        ("TG_ACCOUNT_1_API_HASH", "one"),
        ("TG_ACCOUNT_1_PHONE_NUMBER", "+15550100021"),
        ("TG_ACCOUNT_2_API_ID", "22"),
        ("TG_ACCOUNT_2_API_HASH", "two"),
        ("TG_ACCOUNT_2_PHONE_NUMBER", "+15550100022"),
        ("TG_ACCOUNT_2_CHAT_TYPES", "channels"),
    ];
    let with = |prefix: &str| {
        let own = accounts.map(|(name, value)| (name.to_owned(), value.to_owned()));
        read_owned(own.into_iter().chain(login(prefix)))
    };
    let seen = |loaded: &Loaded| {
        let config = loaded.config().expect("valid accounts");
        config
            .accounts
            .iter()
            .map(|a| {
                (
                    a.api_id,
                    a.api_hash.clone(),
                    a.phone.clone(),
                    a.session_name.clone(),
                    format!("{:?}", a.filters.chat_types),
                )
            })
            .collect::<Vec<_>>()
    };
    let compose = with("COMPOSE_");
    // As in 9.x, where the same values arrived under their own names.
    assert_eq!(seen(&compose), seen(&with("")));
    assert_eq!(compose.report.values, with("").report.values);
    let accounts = seen(&compose);
    assert_eq!(accounts.len(), 2);
    assert_eq!((accounts[0].0, accounts[1].0), (Some(21), Some(22)));
    assert_eq!(accounts[1].1.as_deref(), Some("two"));
    // An incomplete account stays incomplete.
    let missing = read_owned(
        login("COMPOSE_")
            .into_iter()
            .chain([("TG_ACCOUNT_1_LABEL".to_owned(), "one".to_owned())]),
    );
    assert!(missing.config().is_none());
}

#[test]
fn a_compose_name_counts_only_in_the_process_environment() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("settings.env");
    let line = "COMPOSE_TELEGRAM_API_HASH=file-canary\n";
    fs::write(&path, line).unwrap();
    let loaded = Loaded::read(Role::Backup, Values::new(), Some(&path), true);
    assert!(!loaded.report.values.contains_key("TELEGRAM_API_HASH"));
    assert!(loaded.report.notices.is_empty());
    assert!(loaded.report.rollback.is_empty());
    // Control: the same name in the process environment counts.
    let process = [("COMPOSE_TELEGRAM_API_HASH".into(), "own-canary".into())];
    let loaded = Loaded::read(Role::Backup, process.into(), Some(&path), true);
    assert_eq!(loaded.report.values["TELEGRAM_API_HASH"], "own-canary");
    assert_eq!(loaded.report.notices.len(), 1);
}

#[test]
fn a_failed_check_in_a_container_does_not_start_both_services() {
    for role in [Role::Backup, Role::Viewer] {
        let loaded = read(role, &[("DB_ECHO", "1")]);
        let (mut out, mut err) = (vec![], vec![]);
        let code = commands::run(&["check".to_owned()], &loaded.report, &mut out, &mut err);
        assert_eq!(code, 1);
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("up -d"), "{text}");
        assert!(
            text.contains("the backup starts first and the viewer after it."),
            "{text}"
        );
    }
}

#[test]
fn an_empty_viewer_port_is_not_set_and_blanks_do_not_count() {
    for role in [Role::Backup, Role::Viewer] {
        for port in ["", " "] {
            let loaded = read(role, &[("VIEWER_PORT", port)]);
            assert!(
                loaded.report.errors.is_empty(),
                "{:?}",
                loaded.report.errors
            );
            assert_eq!(loaded.get("VIEWER_PORT"), None);
        }
        let loaded = read(role, &[("VIEWER_PORT", " 9000 ")]);
        assert_eq!(loaded.get("VIEWER_PORT").unwrap(), "9000");
        let loaded = read(role, &[("VIEWER_PORT", "x")]);
        assert_eq!(loaded.report.errors.len(), 1);
    }
}
