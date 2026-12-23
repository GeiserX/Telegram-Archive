use std::collections::BTreeMap;
use ta_config::{
    AccountFilters, ChatKind, ChatType, Config, FolderIncludeSnapshot, Ids, TelegramProxy,
    normalize_chat_ids,
};

const GROUP: ChatKind = ChatKind {
    is_group: true,
    is_user: false,
    is_channel: false,
    is_bot: false,
};
const BOT: ChatKind = ChatKind {
    is_group: false,
    is_user: false,
    is_channel: false,
    is_bot: true,
};
const USER: ChatKind = ChatKind {
    is_group: false,
    is_user: true,
    is_channel: false,
    is_bot: false,
};

fn two() -> BTreeMap<&'static str, &'static str> {
    BTreeMap::from([
        ("TG_ACCOUNT_1_API_ID", " 0 "),
        ("TG_ACCOUNT_1_API_HASH", " hidden-one "),
        ("TG_ACCOUNT_1_PHONE_NUMBER", " first-phone "),
        ("TG_ACCOUNT_2_API_ID", "-2"),
        ("TG_ACCOUNT_2_API_HASH", "hidden-two"),
        ("TG_ACCOUNT_2_PHONE_NUMBER", "second-phone"),
    ])
}

#[test]
fn legacy_validation_is_deferred_but_never_bypasses_parsing() {
    for (id, ok) in [(" ", false), ("0", false), ("-1", true), ("+1_2", true)] {
        let cfg = Config::from_map([
            ("TELEGRAM_API_ID", id),
            ("TELEGRAM_API_HASH", " "),
            ("TELEGRAM_PHONE", " "),
        ])
        .unwrap();
        assert_eq!(cfg.validate_credentials().is_ok(), ok);
        assert_eq!(cfg.accounts[0].phone.as_deref(), Some(" "));
    }
    let mut env = two();
    env.insert("TELEGRAM_API_ID", "²");
    assert!(
        Config::from_map(&env)
            .unwrap_err()
            .to_string()
            .contains("TELEGRAM_API_ID")
    );
    env.insert("TELEGRAM_API_ID", "43");
    env.insert("SESSION_NAME", "synthetic");
    let cfg = Config::from_map(&env).unwrap();
    cfg.validate_credentials().unwrap();
    assert!(cfg.indexed_accounts);
    assert_eq!(cfg.api_id, Some(43));
    let first = cfg.account(1).unwrap();
    assert_eq!(first.api_id, Some(0));
    assert_eq!(first.api_hash.as_deref(), Some("hidden-one"));
    assert_eq!(first.phone.as_deref(), Some("first-phone"));
    assert_eq!(first.label, "default");
    assert_eq!(first.session_name, "synthetic");
    assert_eq!(cfg.accounts[1].session_name, "telegram_backup_account2");
    assert_eq!(cfg.accounts[1].label, "account2");
    assert!(cfg.account(0).is_none() && cfg.for_account(3).is_none());
}

#[test]
fn reject_typos_even_when_empty_and_never_echo_bad_values() {
    for name in [
        "TG_ACCOUNT_0_API_ID",
        "TG_ACCOUNT_01_API_ID",
        "TG_ACCOUNT_+1_API_ID",
        "TG_ACCOUNT_2_APIHASH",
        "TG_ACCOUNT_1_GLOBAL_INCLUDE_CHAT_IDS",
        "TG_ACCOUNT_1_",
        "TG_ACCOUNT_",
    ] {
        assert!(
            Config::from_map([(name, "")])
                .unwrap_err()
                .to_string()
                .contains(name)
        );
    }
    for (name, expected) in [
        ("TG_ACCOUNT_3_API_ID", "TG_ACCOUNT_1_API_ID"),
        ("TG_ACCOUNT_1_LABEL", "TG_ACCOUNT_1_PHONE_NUMBER"),
        ("TG_ACCOUNT_1_SESSION_NAME", "TG_ACCOUNT_1_API_HASH"),
        ("TG_ACCOUNT_2_CHAT_IDS", "TG_ACCOUNT_2_"),
        ("TG_ACCOUNT_1_CHAT_TYPES", "TG_ACCOUNT_1_CHAT_TYPES"),
        ("TG_ACCOUNT_1_CHAT_IDS", "TG_ACCOUNT_1_CHAT_IDS"),
    ] {
        let err = Config::from_map([(name, "sensitive")]).unwrap_err();
        assert!(err.to_string().contains(expected));
        assert!(!format!("{err} {err:?}").contains("sensitive"));
    }
    let cfg =
        Config::from_map([("TG_ACCOUNT_2_LABEL", "  "), ("TG_ACCOUNT_2_CHAT_IDS", " ")]).unwrap();
    assert!(!cfg.indexed_accounts);
    let mut env = two();
    env.insert("TG_ACCOUNT_1_LABEL", "secret-label");
    env.insert("TG_ACCOUNT_2_LABEL", "secret-label");
    env.insert("TG_ACCOUNT_2_SESSION_NAME", "private-session");
    let cfg = Config::from_map(&env).unwrap();
    let log = format!("{cfg:?} {:?} {:?}", cfg.accounts, cfg.summary());
    for value in [
        "secret-label",
        "private-session",
        "first-phone",
        "hidden-one",
        "second-phone",
        "hidden-two",
    ] {
        assert!(!log.contains(value));
    }
    for (name, value) in [
        ("TG_ACCOUNT_2_PHONE_NUMBER", "first-phone"),
        ("TG_ACCOUNT_2_SESSION_NAME", "telegram_backup"),
        ("TG_ACCOUNT_2_API_ID", "private-id"),
    ] {
        let mut bad = env.clone();
        bad.insert(name, value);
        let err = Config::from_map(bad).unwrap_err().to_string();
        assert!(err.contains(name));
        assert!(!err.contains(value));
    }
}

#[test]
fn every_id_override_inherits_replaces_or_clears() {
    type Field = fn(&AccountFilters) -> &Ids;
    let fields: [(&str, Field); 15] = [
        ("CHAT_IDS", |f| &f.chat_ids),
        ("GLOBAL_INCLUDE_CHAT_IDS", |f| &f.global.include_ids),
        ("GLOBAL_EXCLUDE_CHAT_IDS", |f| &f.global.exclude_ids),
        ("PRIVATE_INCLUDE_CHAT_IDS", |f| &f.private.include_ids),
        ("PRIVATE_EXCLUDE_CHAT_IDS", |f| &f.private.exclude_ids),
        ("GROUPS_INCLUDE_CHAT_IDS", |f| &f.groups.include_ids),
        ("GROUPS_EXCLUDE_CHAT_IDS", |f| &f.groups.exclude_ids),
        ("CHANNELS_INCLUDE_CHAT_IDS", |f| &f.channels.include_ids),
        ("CHANNELS_EXCLUDE_CHAT_IDS", |f| &f.channels.exclude_ids),
        ("GLOBAL_INCLUDE_FOLDER_IDS", |f| {
            &f.global.include_folder_ids
        }),
        ("PRIVATE_INCLUDE_FOLDER_IDS", |f| {
            &f.private.include_folder_ids
        }),
        ("GROUPS_INCLUDE_FOLDER_IDS", |f| {
            &f.groups.include_folder_ids
        }),
        ("CHANNELS_INCLUDE_FOLDER_IDS", |f| {
            &f.channels.include_folder_ids
        }),
        ("PRIORITY_CHAT_IDS", |f| &f.priority_chat_ids),
        ("SKIP_MEDIA_CHAT_IDS", |f| &f.skip_media_chat_ids),
    ];
    for (global, field) in fields {
        let name = format!("TG_ACCOUNT_1_{}", global.trim_start_matches("GLOBAL_"));
        let inherited = Ids::from([-7, 0, 1]);
        for (value, expected) in [
            ("", inherited.clone()),
            ("  ", inherited.clone()),
            (" -4, -4", Ids::from([-4])),
            (" NoNe ", Ids::new()),
            (",,", Ids::new()),
        ] {
            let cfg = Config::from_map([(global, "-7,0,+1,1"), (&name, value)]).unwrap();
            assert!(!cfg.indexed_accounts);
            assert_eq!(field(&cfg.filters), &inherited);
            assert_eq!(field(cfg.filters_for(1).unwrap()), &expected, "{name}");
        }
    }
}

#[test]
fn folder_inheritance_is_per_scope_even_with_a_whitelist() {
    let mut env = two();
    env.extend([
        ("CHAT_IDS", "4"),
        ("INCLUDE_FOLDER_IDS", "76"),
        ("PRIVATE_INCLUDE_FOLDER_IDS", "77"),
    ]);
    assert!(
        Config::from_map(&env)
            .unwrap_err()
            .to_string()
            .contains("GLOBAL_INCLUDE_FOLDER_IDS")
    );
    env.insert("TG_ACCOUNT_2_INCLUDE_FOLDER_IDS", "none");
    assert!(
        Config::from_map(&env)
            .unwrap_err()
            .to_string()
            .contains("PRIVATE_INCLUDE_FOLDER_IDS")
    );
    env.insert("TG_ACCOUNT_1_PRIVATE_INCLUDE_FOLDER_IDS", "33");
    let cfg = Config::from_map(env).unwrap();
    assert_eq!(
        cfg.filters_for(1).unwrap().global.include_folder_ids,
        Ids::from([76])
    );
    assert_eq!(
        cfg.filters_for(2).unwrap().private.include_folder_ids,
        Ids::from([77])
    );
    assert!(cfg.filters_for(1).unwrap().should_backup_chat(4, USER));
}

#[test]
fn snapshots_are_live_only_within_one_account_and_fail_closed() {
    let mut env = two();
    env.extend([
        ("TG_ACCOUNT_1_GROUPS_INCLUDE_FOLDER_IDS", "4"),
        ("TG_ACCOUNT_2_GROUPS_INCLUDE_FOLDER_IDS", "4"),
        ("GROUPS_INCLUDE_CHAT_IDS", "3"),
        ("EXCLUDE_CHAT_IDS", "2"),
        ("SKIP_MEDIA_CHAT_IDS", "1"),
        ("TG_ACCOUNT_2_SKIP_MEDIA_CHAT_IDS", "none"),
    ]);
    let cfg = Config::from_map(&env).unwrap();
    let backup = cfg.for_account(1).unwrap();
    let listener = cfg.for_account(1).unwrap();
    let other = cfg.for_account(2).unwrap();
    assert!(backup.has_folder_include_filters());
    assert!(!listener.should_backup_chat(1, GROUP));
    assert!(listener.should_backup_chat(1, USER));
    assert!(listener.should_backup_chat(3, GROUP));
    backup.update_folder_resolved_chat_ids(FolderIncludeSnapshot {
        group_ids: Ids::from([1, 2]),
        ..Default::default()
    });
    assert!(listener.should_backup_chat(1, GROUP));
    assert!(cfg.for_account(1).unwrap().should_backup_chat(1, GROUP));
    assert!(!other.should_backup_chat(1, GROUP));
    assert!(!listener.should_backup_chat(2, GROUP));
    assert!(!listener.should_download_media_for_chat(1));
    assert!(other.should_download_media_for_chat(1));
    backup.update_folder_resolved_chat_ids(Default::default());
    assert!(!listener.should_backup_chat(1, GROUP));
    env.insert("DOWNLOAD_MEDIA", "off");
    assert!(
        !Config::from_map(env)
            .unwrap()
            .for_account(2)
            .unwrap()
            .should_download_media_for_chat(1)
    );
}

#[test]
fn precedence_and_overlapping_peer_types() {
    let cfg = Config::from_map([
        ("CHAT_TYPES", "Groups, BOTS,bots"),
        ("CHAT_IDS", "2"),
        ("EXCLUDE_CHAT_IDS", "2"),
        ("INCLUDE_CHAT_IDS", "9"),
        ("GLOBAL_INCLUDE_CHAT_IDS", " "),
        ("PRIVATE_INCLUDE_CHAT_IDS", "1,2"),
        ("GROUPS_EXCLUDE_CHAT_IDS", "1"),
        ("TG_ACCOUNT_1_CHAT_IDS", "none"),
        ("TG_ACCOUNT_1_CHAT_TYPES", "none"),
    ])
    .unwrap();
    assert_eq!(
        cfg.filters.chat_types,
        [ChatType::Groups, ChatType::Bots, ChatType::Bots]
    );
    assert!(cfg.filters.should_backup_chat(2, USER));
    assert!(!cfg.filters.should_backup_chat(1, BOT));
    let f = cfg.filters_for(1).unwrap();
    assert!(f.should_backup_chat(1, BOT));
    assert!(!f.should_backup_chat(
        1,
        ChatKind {
            is_group: true,
            ..BOT
        }
    ));
    assert!(!f.should_backup_chat(2, BOT));
    assert!(!f.should_backup_chat(3, GROUP));
    let cfg = Config::from_map([
        ("GLOBAL_INCLUDE_CHAT_IDS", "3"),
        ("PRIVATE_INCLUDE_CHAT_IDS", "1"),
    ])
    .unwrap();
    assert!(cfg.filters.should_backup_chat(3, BOT));
    assert!(!cfg.filters.should_backup_chat(1, USER));
    assert!(Config::from_map([("CHAT_IDS", "1"), ("CHAT_TYPES", "bogus")]).is_err());
}

#[test]
fn normalization_corrects_only_unique_alternatives_and_merges_general_topics() {
    let marked = -1_000_000_000_007;
    let cfg = Config::from_map([
        ("CHAT_IDS", "7,8,9"),
        ("PRIORITY_CHAT_IDS", "7"),
        ("INCLUDE_FOLDER_IDS", "7"),
        ("SKIP_TOPIC_IDS", "7:1, 7:0, -1000000000007:3, 8:5"),
    ])
    .unwrap();
    let mut view = cfg.for_account(1).unwrap();
    let existing = Ids::from([marked, -8, -1_000_000_000_008, 9]);
    assert_eq!(view.normalize_filter_ids(&existing), (4, 1));
    assert_eq!(view.chat_ids, Ids::from([marked, 8, 9]));
    assert!(view.should_backup_chat(marked, GROUP));
    assert_eq!(view.priority_chat_ids, Ids::from([marked]));
    assert_eq!(view.global.include_folder_ids, Ids::from([7]));
    assert!(cfg.should_skip_topic(marked, None));
    assert!(cfg.should_skip_topic(marked, Some(0)));
    assert!(cfg.should_skip_topic(marked, Some(3)));
    assert!(!cfg.should_skip_topic(7, None));
    let mut ids = Ids::from([i64::MIN, i64::MAX, 0, -5, 6, marked]);
    assert_eq!(normalize_chat_ids(&mut ids, &Ids::from([5, -6, 7])), (3, 3));
    assert_eq!(ids, Ids::from([i64::MIN, i64::MAX, 0, 5, -6, 7]));
    for bad in ["1", "1:", "1:2:3", "a:2"] {
        assert!(Config::from_map([("SKIP_TOPIC_IDS", bad)]).is_err());
    }
}

#[test]
fn proxy_presence_validation_and_redaction() {
    assert!(
        Config::from_map([("TELEGRAM_PROXY_RDNS", "invalid")])
            .unwrap()
            .telegram_proxy
            .is_none()
    );
    let err = Config::from_map([("TELEGRAM_PROXY_PASSWORD", "sensitive")])
        .unwrap_err()
        .to_string();
    for name in ["TYPE", "ADDR", "PORT"] {
        assert!(err.contains(&format!("TELEGRAM_PROXY_{name}")));
    }
    let mut env = BTreeMap::from([
        ("TELEGRAM_PROXY_TYPE", " Socks5 "),
        ("TELEGRAM_PROXY_ADDR", " endpoint "),
        ("TELEGRAM_PROXY_PORT", "65535"),
        ("TELEGRAM_PROXY_USERNAME", "private-user"),
        ("TELEGRAM_PROXY_PASSWORD", "sensitive"),
        ("TELEGRAM_PROXY_RDNS", "yes"),
    ]);
    let cfg = Config::from_map(&env).unwrap();
    assert!(matches!(
        cfg.telegram_proxy,
        Some(TelegramProxy::Socks5 {
            rdns: true,
            auth: Some(_),
            ..
        })
    ));
    let debug = format!("{:?} {:?}", cfg.telegram_proxy, cfg.summary());
    assert!(debug.contains("socks5"));
    for value in ["endpoint", "private-user", "sensitive"] {
        assert!(!debug.contains(value));
    }
    for (name, bad) in [
        ("PORT", "0"),
        ("PORT", "65536"),
        ("PORT", "bad"),
        ("USERNAME", ""),
        ("PASSWORD", ""),
        ("RDNS", "maybe"),
        ("SECRET", "x"),
        ("TYPE", "http"),
    ] {
        let key = format!("TELEGRAM_PROXY_{name}");
        let mut values = env.clone();
        values.insert(&key, bad);
        assert!(
            Config::from_map(values)
                .unwrap_err()
                .to_string()
                .contains(&key)
        );
    }
    env.insert("TELEGRAM_PROXY_TYPE", "mtproxy");
    env.remove("TELEGRAM_PROXY_USERNAME");
    env.remove("TELEGRAM_PROXY_PASSWORD");
    env.insert("TELEGRAM_PROXY_RDNS", " ");
    for prefix in ["dd", "ee", "ac"] {
        let key = format!("{prefix}{}", "a".repeat(30));
        for raw in [key.clone(), format!("DD{key}")] {
            let mut values = env.clone();
            values.insert("TELEGRAM_PROXY_SECRET", &raw);
            let proxy = Config::from_map(values).unwrap().telegram_proxy.unwrap();
            assert_eq!(
                proxy.mtproxy_transport_secret().unwrap(),
                format!("dd{key}")
            );
            assert!(!format!("{proxy:?}").contains(&key));
        }
    }
    for bad in ["ee00000000000000000000000000000000", "private-token", ""] {
        env.insert("TELEGRAM_PROXY_SECRET", bad);
        let error = Config::from_map(&env).unwrap_err().to_string();
        assert!(error.contains("TELEGRAM_PROXY_SECRET"));
        assert!(bad.is_empty() || !error.contains(bad));
    }
}

#[test]
fn capture_decisions_match_python_for_every_combination_of_peer_flags() {
    // Each word records config.py's answers for one synthetic chat. Bit n
    // selects the combination of user, group, channel and bot flags below.
    let cases = [
        (vec![], [0xfefe; 4]),
        (
            vec![
                ("CHAT_TYPES", "bots,groups"),
                ("PRIVATE_INCLUDE_CHAT_IDS", "1,2"),
                ("GROUPS_EXCLUDE_CHAT_IDS", "2"),
                ("CHANNELS_INCLUDE_CHAT_IDS", "3"),
            ],
            [0xffae, 0x3322, 0x54, 0x4],
        ),
        (
            vec![
                ("GLOBAL_INCLUDE_CHAT_IDS", "1,2"),
                ("PRIVATE_EXCLUDE_CHAT_IDS", "1"),
                ("GROUPS_EXCLUDE_CHAT_IDS", "2"),
            ],
            [0x55, 0x3333, 0, 0],
        ),
        (
            vec![("CHAT_IDS", "1,3"), ("GLOBAL_EXCLUDE_CHAT_IDS", "1")],
            [0xffff, 0, 0xffff, 0],
        ),
        (
            vec![
                ("GROUPS_INCLUDE_FOLDER_IDS", "1"),
                ("PRIVATE_INCLUDE_CHAT_IDS", "2"),
                ("CHANNELS_EXCLUDE_CHAT_IDS", "3"),
            ],
            [0x54, 0xffba, 0x4, 0x10],
        ),
        (
            vec![
                ("CHAT_TYPES", ""),
                ("GLOBAL_INCLUDE_FOLDER_IDS", "5"),
                ("GLOBAL_EXCLUDE_CHAT_IDS", "1"),
            ],
            [0, 0xffff, 0, 0],
        ),
    ];
    for (env, expected) in cases {
        let cfg = Config::from_map(env).unwrap();
        let view = cfg.for_account(1).unwrap();
        view.update_folder_resolved_chat_ids(FolderIncludeSnapshot {
            global_ids: Ids::from([1, 2]),
            group_ids: Ids::from([1, 3]),
            ..Default::default()
        });
        for (id, mask) in (1..).zip(expected) {
            for n in 0..16 {
                let kind = ChatKind {
                    is_user: n & 1 != 0,
                    is_group: n & 2 != 0,
                    is_channel: n & 4 != 0,
                    is_bot: n & 8 != 0,
                };
                assert_eq!(
                    view.should_backup_chat(id, kind),
                    mask & (1 << n) != 0,
                    "{kind:?}"
                );
            }
        }
    }
}

#[test]
fn account_path_aliases_and_whitelist_overrides() {
    let mut env = two();
    env.insert("TG_ACCOUNT_1_SESSION_NAME", "one");
    for alias in [
        "./one",
        "dir/../one",
        "one.session",
        "./one.session",
        "one.session.bak",
        "one.session.authenticated",
    ] {
        env.insert("TG_ACCOUNT_2_SESSION_NAME", alias);
        assert!(Config::from_map(&env).is_err());
    }
    // `work.session` keeps Telethon's live file at its own name.
    for (one, two) in [
        ("work.session", "work.session.session"),
        ("work.session.session", "work.session"),
    ] {
        env.insert("TG_ACCOUNT_1_SESSION_NAME", one);
        env.insert("TG_ACCOUNT_2_SESSION_NAME", two);
        assert!(Config::from_map(&env).is_err(), "{one} and {two}");
    }
    // A trailing separator would put Telethon's file inside a directory.
    env.insert("TG_ACCOUNT_1_SESSION_NAME", ".session/");
    env.insert("TG_ACCOUNT_2_SESSION_NAME", ".session/.session.session");
    assert!(Config::from_map(&env).is_err());
    env.insert("TG_ACCOUNT_1_SESSION_NAME", "one/");
    env.insert("TG_ACCOUNT_2_SESSION_NAME", "two");
    assert!(Config::from_map(&env).is_err());
    for bad in ["work/", ".", "..", "a/.", "x.session/..", ""] {
        assert!(
            Config::from_map([("SESSION_NAME", bad)]).is_err(),
            "{bad:?}"
        );
        env.insert("TG_ACCOUNT_2_SESSION_NAME", "two");
        env.insert("TG_ACCOUNT_1_SESSION_NAME", bad);
        // An empty indexed value is unset, so account 1 keeps its default.
        assert_eq!(Config::from_map(&env).is_err(), !bad.is_empty(), "{bad:?}");
    }
    // Account 1 inherits an empty legacy name, which is refused too.
    env.remove("TG_ACCOUNT_1_SESSION_NAME");
    env.insert("SESSION_NAME", "");
    assert!(Config::from_map(&env).is_err());
    env.remove("SESSION_NAME");
    assert!(Config::from_map([("SESSION_NAME", "work")]).is_ok());
    // Round 8's pair: `.` would put its live file at `..session`.
    env.insert("TG_ACCOUNT_1_SESSION_NAME", ".");
    env.insert("TG_ACCOUNT_2_SESSION_NAME", "..session.session");
    assert!(Config::from_map(&env).is_err());
    // An unused legacy name does not stop indexed accounts.
    env.insert("SESSION_NAME", "work/");
    env.insert("TG_ACCOUNT_1_SESSION_NAME", "one");
    env.insert("TG_ACCOUNT_2_SESSION_NAME", "two");
    assert!(Config::from_map(&env).is_ok());
    env.remove("SESSION_NAME");
    // The import reads each 9.x file's write-ahead log too.
    for (one, two) in [
        ("one", "one.session-wal"),
        ("one.session-wal", "one"),
        ("one", "one.session.bak-wal"),
        ("work.session", "work.session-wal"),
    ] {
        env.insert("TG_ACCOUNT_1_SESSION_NAME", one);
        env.insert("TG_ACCOUNT_2_SESSION_NAME", two);
        assert!(Config::from_map(&env).is_err(), "{one} and {two}");
    }
    // A dot-only name keeps its store at `<name>.store`.
    env.insert("TG_ACCOUNT_1_SESSION_NAME", ".session");
    env.insert("TG_ACCOUNT_2_SESSION_NAME", ".session.store");
    assert!(Config::from_map(&env).is_err());
    // The other way round: account 1 sits on account 2's 9.x backup.
    env.insert("TG_ACCOUNT_1_SESSION_NAME", "two.session.bak");
    env.insert("TG_ACCOUNT_2_SESSION_NAME", "two");
    assert!(Config::from_map(&env).is_err());
    env.insert("TG_ACCOUNT_1_SESSION_NAME", "one");
    env.insert("CHAT_IDS", "7");
    env.insert("TG_ACCOUNT_1_CHAT_IDS", "none");
    let summary = format!("{:?}", Config::from_map(env).unwrap().summary());
    assert!(summary.contains("restricts account 2"));
    assert!(!summary.contains("restricts account 1"));
}

#[test]
fn session_names_never_put_the_store_on_the_lock_file() {
    let lock = ".tg-archive.lock";
    for bad in [
        lock,
        ".tg-archive.lock.session",
        ".TG-Archive.LOCK",
        "sub/.tg-archive.lock",
    ] {
        let error = Config::from_map([("SESSION_NAME", bad)]).unwrap_err();
        assert!(error.to_string().contains(lock), "{bad}: {error}");
        let mut env = two();
        env.insert("TG_ACCOUNT_2_SESSION_NAME", bad);
        let error = Config::from_map(&env).unwrap_err();
        assert!(
            error.to_string().contains("TG_ACCOUNT_2_SESSION_NAME"),
            "{bad}: {error}"
        );
    }
    // The v10 import queue lock beside it is reserved the same way.
    let queue = ".tg-archive.import.lock";
    for bad in [
        queue,
        ".tg-archive.import.lock.session",
        ".TG-Archive.Import.LOCK",
    ] {
        let error = Config::from_map([("SESSION_NAME", bad)]).unwrap_err();
        assert!(error.to_string().contains(queue), "{bad}: {error}");
    }
    // Names that only contain the lock name keep working.
    for good in [
        ".tg-archive.lock.bak",
        "tg-archive.lock",
        ".tg-archive.locks",
        ".tg-archive.import",
        // Only the two lock names are reserved.
        ".telegram-archive.lock",
    ] {
        assert!(Config::from_map([("SESSION_NAME", good)]).is_ok(), "{good}");
    }
}

#[test]
fn filter_normalization_preserves_separately_configured_peers() {
    for marked in [-7, -1_000_000_000_007] {
        for pair in [format!("7,{marked}"), format!("{marked},7")] {
            let cfg = Config::from_map([
                ("CHAT_IDS", pair.as_str()),
                ("GLOBAL_EXCLUDE_CHAT_IDS", pair.as_str()),
            ])
            .unwrap();
            for present in [marked, 7] {
                let mut view = cfg.for_account(1).unwrap();
                let counts = view.normalize_filter_ids(&Ids::from([present]));
                assert_eq!(
                    view.chat_ids,
                    Ids::from([7, marked]),
                    "an archived peer replaced a configured peer"
                );
                assert_eq!(view.global.exclude_ids, Ids::from([7, marked]));
                // Only the whitelist lookup must retry the missing spelling.
                assert_eq!(counts, (0, 1));
            }
        }
        let mut lone = Ids::from([7]);
        assert_eq!(normalize_chat_ids(&mut lone, &Ids::from([marked])), (1, 0));
        assert_eq!(lone, Ids::from([marked]));
    }
}

#[test]
fn account_wide_corrections_never_merge_distinct_configured_peers() {
    let channel = -1_000_000_000_007;
    let mut pair = Ids::from([-7, 7]);
    normalize_chat_ids(&mut pair, &Ids::from([channel]));
    assert_eq!(
        pair,
        Ids::from([-7, 7]),
        "two configured peers became an unrelated channel"
    );
    for key in [
        "CHAT_IDS",
        "PRIORITY_CHAT_IDS",
        "SKIP_MEDIA_CHAT_IDS",
        "INCLUDE_CHAT_IDS",
        "EXCLUDE_CHAT_IDS",
        "PRIVATE_INCLUDE_CHAT_IDS",
        "GROUPS_INCLUDE_CHAT_IDS",
        "CHANNELS_INCLUDE_CHAT_IDS",
        "PRIVATE_EXCLUDE_CHAT_IDS",
        "GROUPS_EXCLUDE_CHAT_IDS",
        "CHANNELS_EXCLUDE_CHAT_IDS",
    ] {
        // Both auxiliary lists still respect every configured spelling.
        let anchor = if key == "PRIORITY_CHAT_IDS" {
            "SKIP_MEDIA_CHAT_IDS"
        } else {
            "PRIORITY_CHAT_IDS"
        };
        for (value, expected) in [("7", channel), ("-7", 7), ("-1000000000007", 7)] {
            let cfg = Config::from_map([(anchor, "7"), (key, value)]).unwrap();
            let mut scope = cfg.for_account(1).unwrap();
            scope.normalize_filter_ids(&Ids::from([channel]));
            assert_eq!(
                if anchor == "SKIP_MEDIA_CHAT_IDS" {
                    &scope.skip_media_chat_ids
                } else {
                    &scope.priority_chat_ids
                },
                &Ids::from([expected]),
                "{key}={value}"
            );
        }
    }
}

#[test]
fn type_filters_do_not_report_a_separately_configured_spelling_as_unresolved() {
    let cfg = Config::from_map([("INCLUDE_CHAT_IDS", "7,-7,9")]).unwrap();
    let mut scope = cfg.for_account(1).unwrap();
    assert_eq!(
        scope.normalize_filter_ids(&Ids::from([-7])),
        (0, 1),
        "only 9 is missing"
    );
}

#[test]
fn row_one_include_correction_respects_selection_lists_but_not_priority_or_media() {
    for (id, kind) in [
        (-7_i64, "GROUPS_INCLUDE_CHAT_IDS"),
        (-1_000_000_000_007, "CHANNELS_INCLUDE_CHAT_IDS"),
    ] {
        let spelling = id.to_string();
        for include in ["GLOBAL_INCLUDE_CHAT_IDS", kind, "CHAT_IDS"] {
            for other in [
                "SKIP_MEDIA_CHAT_IDS",
                "PRIORITY_CHAT_IDS",
                "CHAT_IDS",
                "PRIVATE_INCLUDE_CHAT_IDS",
                "GLOBAL_EXCLUDE_CHAT_IDS",
                "GROUPS_EXCLUDE_CHAT_IDS",
            ] {
                if include == other {
                    continue;
                }
                let cfg = Config::from_map([(include, "7"), (other, spelling.as_str())]).unwrap();
                for _ in 0..2 {
                    let mut scope = cfg.for_account(1).unwrap();
                    scope.normalize_filter_ids(&Ids::from([id]));
                    let selected = match include {
                        "CHAT_IDS" => &scope.chat_ids,
                        "GLOBAL_INCLUDE_CHAT_IDS" => &scope.global.include_ids,
                        "GROUPS_INCLUDE_CHAT_IDS" => &scope.groups.include_ids,
                        _ => &scope.channels.include_ids,
                    };
                    let accept = matches!(other, "SKIP_MEDIA_CHAT_IDS" | "PRIORITY_CHAT_IDS");
                    assert_eq!(
                        *selected,
                        Ids::from([if accept { id } else { 7 }]),
                        "{include} lost its selection with {other}={id}"
                    );
                    if accept {
                        let peer = ChatKind {
                            is_group: id == -7,
                            is_channel: id != -7,
                            ..Default::default()
                        };
                        assert!(scope.should_backup_chat(id, peer));
                    }
                }
            }
        }
    }
}

#[test]
fn row_two_exclusions_only_reserve_chat_ids_and_includes() {
    for key in ["GROUPS_EXCLUDE_CHAT_IDS", "GLOBAL_EXCLUDE_CHAT_IDS"] {
        for other in [
            "PRIVATE_EXCLUDE_CHAT_IDS",
            "SKIP_MEDIA_CHAT_IDS",
            "PRIORITY_CHAT_IDS",
            "CHAT_IDS",
            "GLOBAL_INCLUDE_CHAT_IDS",
            "GROUPS_INCLUDE_CHAT_IDS",
        ] {
            let cfg = Config::from_map([(key, "7"), (other, "-7")]).unwrap();
            let mut view = cfg.for_account(1).unwrap();
            view.normalize_filter_ids(&Ids::from([-7]));
            assert_eq!(
                view.explicitly_excluded(-7, GROUP),
                !matches!(
                    other,
                    "CHAT_IDS" | "GLOBAL_INCLUDE_CHAT_IDS" | "GROUPS_INCLUDE_CHAT_IDS"
                ),
                "wrong exclusion for {key} with {other}"
            );
            assert!(view.account.exact_exclusion(-7, GROUP).is_none());
        }
    }
}

#[test]
fn row_three_skip_and_priority_conflicts_do_not_inflate_whitelist_counts() {
    for key in ["PRIORITY_CHAT_IDS", "SKIP_MEDIA_CHAT_IDS"] {
        for (value, expected) in [("-7", 7), ("7", -7)] {
            let cfg = Config::from_map([("CHAT_IDS", value), (key, "7")]).unwrap();
            let mut view = cfg.for_account(1).unwrap();
            let counts = view.normalize_filter_ids(&Ids::from([-7]));
            let set = if key == "PRIORITY_CHAT_IDS" {
                &view.priority_chat_ids
            } else {
                &view.skip_media_chat_ids
            };
            assert_eq!(*set, Ids::from([expected]));
            assert_eq!(counts.1, 0, "duplicate unresolved warning for {key}");
        }
    }
}

#[test]
fn row_four_only_exact_entries_authorize_deletion() {
    for spelling in ["7", "-7"] {
        let cfg = Config::from_map([
            ("GROUPS_EXCLUDE_CHAT_IDS", spelling),
            ("SKIP_MEDIA_CHAT_IDS", spelling),
        ])
        .unwrap();
        let mut view = cfg.for_account(1).unwrap();
        view.normalize_filter_ids(&Ids::from([-7]));
        assert!(view.explicitly_excluded(-7, GROUP) && view.skip_media_chat_ids.contains(&-7));
        assert_eq!(
            view.account.exact_exclusion(-7, GROUP).is_some(),
            spelling == "-7"
        );
        assert_eq!(
            view.account.exact_media_skips(&[-7]).contains(-7),
            spelling == "-7"
        );
    }
}

#[test]
fn row_two_same_exclusion_list_preserves_each_spelling_and_rejects_a_third() {
    let channel = -1_000_000_000_007_i64;
    for key in ["GLOBAL_EXCLUDE_CHAT_IDS", "GROUPS_EXCLUDE_CHAT_IDS"] {
        let cfg = Config::from_map([(key, "7,-7")]).unwrap();
        for present in [-7, channel] {
            let mut view = cfg.for_account(1).unwrap();
            view.normalize_filter_ids(&Ids::from([present]));
            let scope = if key.starts_with("GLOBAL") {
                &view.global
            } else {
                &view.groups
            };
            assert_eq!(
                scope.exclude_ids,
                Ids::from([-7, 7]),
                "same-list exclusions collapsed for {present}"
            );
            if key.starts_with("GLOBAL") {
                assert!(!view.should_backup_chat(7, USER));
                assert!(!view.should_backup_chat(-7, GROUP));
                assert!(view.should_backup_chat(
                    channel,
                    ChatKind {
                        is_channel: true,
                        ..Default::default()
                    }
                ));
            }
        }
    }
}

#[test]
fn row_two_exclusion_correction_adds_the_match_and_retains_the_original() {
    for (raw, other, first) in [("7", "-7", -7), ("-7", "7", 7)] {
        let cfg = Config::from_map([
            ("GLOBAL_EXCLUDE_CHAT_IDS", raw),
            ("PRIVATE_EXCLUDE_CHAT_IDS", other),
        ])
        .unwrap();
        for archive in [Ids::from([first]), Ids::from([7, -7])] {
            let mut view = cfg.for_account(1).unwrap();
            view.normalize_filter_ids(&archive);
            let original = raw.parse::<i64>().unwrap();
            assert!(
                view.global.exclude_ids.contains(&original),
                "correction dropped the original exclusion {raw}"
            );
            if archive.len() == 1 {
                assert!(view.global.exclude_ids.contains(&first));
                assert_eq!(view.private.exclude_ids, Ids::from([first]));
            } else {
                assert_eq!(view.global.exclude_ids, Ids::from([original]));
            }
            assert_eq!(
                view.account.filters.global.exclude_ids,
                Ids::from([original])
            );
        }
    }
}
