use std::collections::BTreeMap;
use ta_config::{Config, Ids, LogLevel};

fn text(lines: Vec<(LogLevel, String)>) -> String {
    let lines: Vec<_> = lines.into_iter().map(|(_, line)| line).collect();
    lines.join(" ")
}

/// 9.16.0 shows these at LOG_LEVEL=WARNING too.
#[test]
fn start_lines_about_deletion_are_warnings() {
    let c = Config::from_map([
        ("SYNC_DELETIONS_EDITS", "true"),
        ("SYNC_DELETIONS_EDITS_DAYS", "7"),
        ("SYNC_DELETIONS_EDITS_OLDER_PER_RUN", "5"),
        ("LOG_CHAT_TITLES", "true"),
        ("EXCLUDE_DELETE_EXISTING", "true"),
        ("DOWNLOAD_YOUTUBE_VIDEOS", "true"),
        ("YOUTUBE_VIDEOS_DELETE_EXISTING", "true"),
        ("LISTEN_DELETIONS", "true"),
    ])
    .unwrap();
    let lines = c.summary().into_iter().chain(c.listener_summary());
    let (warnings, other): (Vec<_>, Vec<_>) = lines.partition(|l| l.0 == LogLevel::Warning);
    let names = [
        "SYNC_DELETIONS_EDITS checks",
        "SYNC_DELETIONS_EDITS_OLDER_PER_RUN",
        "LOG_CHAT_TITLES",
        "EXCLUDE_DELETE_EXISTING",
        "YOUTUBE_VIDEOS_DELETE_EXISTING ignored",
        "LISTEN_DELETIONS enabled",
    ];
    let shown = text(warnings.clone());
    assert!(names.iter().all(|name| shown.contains(name)), "{shown}");
    assert_eq!(warnings.len(), names.len(), "{shown}");
    assert!(other.iter().all(|l| l.0 == LogLevel::Info));
}

#[test]
fn webhook_validation_is_conditional_ordered_and_redacted() {
    let mut env = BTreeMap::from([
        ("EVENT_WEBHOOK_URL", "ftp://private.invalid/secret"),
        ("EVENT_WEBHOOK_METHOD", "secret-method"),
        ("EVENT_WEBHOOK_HEADERS", "secret-headers"),
        ("EVENT_WEBHOOK_EVENTS", "secret-event"),
        ("EVENT_WEBHOOK_CHAT_IDS", "secret-id"),
    ]);
    let disabled = Config::from_map(&env).unwrap();
    assert!(disabled.warnings.is_empty());
    assert!(disabled.event_webhook.headers.is_empty());
    env.insert("EVENT_WEBHOOK_ENABLED", "1");
    for (key, fix) in [
        ("EVENT_WEBHOOK_URL", "https://private.invalid/secret"),
        ("EVENT_WEBHOOK_METHOD", " put "),
        (
            "EVENT_WEBHOOK_HEADERS",
            r#"{"Authorization":"secret","content-TYPE":"custom"}"#,
        ),
        ("EVENT_WEBHOOK_EVENTS", " Message_Edited, "),
        ("EVENT_WEBHOOK_CHAT_IDS", "-2,1,-2"),
    ] {
        let c = Config::from_map(&env).unwrap();
        assert!(!c.event_webhook.enabled);
        assert_eq!(c.warnings.len(), 1);
        assert!(c.warnings[0].contains(key));
        assert!(!format!("{c:?}").contains("secret"));
        env.insert(key, fix);
    }
    env.insert("LISTEN_EDITS", "0");
    let c = Config::from_map(&env).unwrap();
    let hook = &c.event_webhook;
    assert!(hook.enabled);
    assert_eq!(hook.method, "PUT");
    assert_eq!(hook.headers.len(), 2);
    assert_eq!(hook.headers["content-TYPE"], "custom");
    assert_eq!(hook.chat_ids, Ids::from([-2, 1]));
    assert_eq!(hook.events.len(), 1);
    assert!(!text(c.summary()).contains("EVENT_WEBHOOK"));
    let summary = text(c.listener_summary());
    assert!(summary.contains("LISTEN_EDITS=false"));
    assert!(!summary.contains("secret") && !summary.contains("private.invalid"));
}

#[test]
fn webhook_defaults_and_malformed_options() {
    let env = BTreeMap::from([
        ("EVENT_WEBHOOK_ENABLED", "yes"),
        ("EVENT_WEBHOOK_URL", "https://example.invalid/path"),
    ]);
    let hook = Config::from_map(&env).unwrap().event_webhook;
    assert!(hook.enabled);
    assert_eq!(hook.method, "POST");
    assert_eq!(
        hook.events.iter().map(String::as_str).collect::<Vec<_>>(),
        ["message_deleted", "message_edited"]
    );
    assert_eq!(
        hook.headers["Content-Type"],
        "application/json; charset=utf-8"
    );
    for (key, bad) in [
        ("EVENT_WEBHOOK_URL", "https:///path"),
        ("EVENT_WEBHOOK_URL", "https://[bad"),
        ("EVENT_WEBHOOK_URL", "http://:123"),
        ("EVENT_WEBHOOK_HEADERS", r#"{"x":2}"#),
        ("EVENT_WEBHOOK_HEADERS", "[]"),
        ("EVENT_WEBHOOK_EVENTS", ",,"),
        ("EVENT_WEBHOOK_EVENTS", "message_new,message_pinned"),
    ] {
        let mut invalid = env.clone();
        invalid.insert(key, bad);
        let c = Config::from_map(invalid).unwrap();
        assert!(!c.event_webhook.enabled);
        assert!(c.warnings[0].contains(key));
    }
}

#[test]
fn webhook_new_messages_are_opt_in_and_need_their_listener_switch() {
    let mut env = BTreeMap::from([
        ("EVENT_WEBHOOK_ENABLED", "yes"),
        ("EVENT_WEBHOOK_URL", "https://example.invalid/path"),
        ("EVENT_WEBHOOK_EVENTS", " Message_New "),
    ]);
    let c = Config::from_map(&env).unwrap();
    assert!(c.event_webhook.enabled && c.warnings.is_empty());
    assert_eq!(
        c.event_webhook.events.iter().collect::<Vec<_>>(),
        ["message_new"]
    );
    assert!(!text(c.listener_summary()).contains("cannot fire"));
    env.insert("LISTEN_NEW_MESSAGES", "false");
    let summary = text(Config::from_map(&env).unwrap().listener_summary());
    assert!(summary.contains("message_new webhooks cannot fire with LISTEN_NEW_MESSAGES=false"));
}

/// The start line of 9.x, without the URL.
#[test]
fn the_webhook_start_line_names_the_method_events_and_chat_count() {
    let mut env = BTreeMap::from([
        ("EVENT_WEBHOOK_ENABLED", "true"),
        ("EVENT_WEBHOOK_URL", "https://private.invalid/secret"),
    ]);
    let line = |env: &BTreeMap<_, _>| {
        let lines = Config::from_map(env).unwrap().listener_summary();
        assert!(!text(lines.clone()).contains("private.invalid"));
        let mut lines = lines.into_iter().map(|(_, line)| line);
        lines.find(|l| l.starts_with("EVENT_WEBHOOK enabled"))
    };
    let all = "EVENT_WEBHOOK enabled - POST on message_deleted, message_edited";
    assert_eq!(line(&env).unwrap(), all);
    env.insert("EVENT_WEBHOOK_METHOD", "put");
    env.insert("EVENT_WEBHOOK_EVENTS", "message_new,message_deleted");
    env.insert("EVENT_WEBHOOK_CHAT_IDS", "-2,1,-2");
    let some =
        "EVENT_WEBHOOK enabled - PUT on message_deleted, message_new, restricted to 2 chat(s)";
    assert_eq!(line(&env).unwrap(), some);
}

#[test]
fn each_bad_webhook_setting_says_that_the_event_webhook_is_disabled() {
    for (key, bad) in [
        ("EVENT_WEBHOOK_URL", "ftp://private.invalid/secret"),
        ("EVENT_WEBHOOK_METHOD", "secret"),
        ("EVENT_WEBHOOK_HEADERS", "secret"),
        ("EVENT_WEBHOOK_EVENTS", "secret"),
        ("EVENT_WEBHOOK_CHAT_IDS", "secret"),
    ] {
        let mut env = BTreeMap::from([
            ("EVENT_WEBHOOK_ENABLED", "true"),
            ("EVENT_WEBHOOK_URL", "https://private.invalid/secret"),
        ]);
        env.insert(key, bad);
        let warnings = Config::from_map(&env).unwrap().warnings;
        let [warning] = &warnings[..] else {
            panic!("{warnings:?}")
        };
        assert!(warning.starts_with(key), "{warning}");
        assert!(warning.ends_with(" - event webhook disabled"), "{warning}");
        assert!(!warning.contains("secret") && !warning.contains("private.invalid"));
    }
}

#[test]
fn transcription_defaults_deferred_checks_and_bad_url_ordering() {
    let mut env = BTreeMap::new();
    let t = Config::from_map(&env).unwrap().transcription;
    assert!(t.enabled && t.url.is_empty() && t.types.contains("voice"));
    assert_eq!(
        (
            t.max_seconds,
            t.max_upload_mb,
            t.backfill_per_run,
            t.drain_interval_minutes,
            t.ask_rate_limit,
            t.ask_max_open
        ),
        (1800, 500, 50, 15, 30, 50)
    );
    env.extend([
        ("TRANSCRIPTION_ENABLED", "off"),
        ("TRANSCRIPTION_URL", "https://[bad"),
        ("TRANSCRIPTION_PRIORITY_CHAT_IDS", "bad"),
        ("TRANSCRIPTION_MAX_SECONDS", "bad"),
        ("TRANSCRIPTION_PRESET", "unknown"),
        ("TRANSCRIPTION_DIARIZE", "yes"),
    ]);
    let t = Config::from_map(&env).unwrap().transcription;
    assert!(!t.enabled && t.diarize && t.priority_chat_ids.is_empty());
    assert_eq!(t.max_seconds, 1800);
    assert_eq!(t.preset, "unknown");
    env.insert("TRANSCRIPTION_DIARIZE", "typo");
    assert!(Config::from_map(&env).is_err());
    env.remove("TRANSCRIPTION_DIARIZE");
    env.remove("TRANSCRIPTION_ENABLED");
    for key in [
        "TRANSCRIPTION_MAX_SECONDS",
        "TRANSCRIPTION_PRIORITY_CHAT_IDS",
    ] {
        assert!(
            Config::from_map(&env)
                .unwrap_err()
                .to_string()
                .contains(key)
        );
        env.remove(key);
    }
    let c = Config::from_map(env).unwrap();
    assert!(!c.transcription.enabled && c.transcription.url.is_empty());
    assert_eq!(c.transcription.preset, "unknown");
    assert_eq!(c.warnings.len(), 1);
}

#[test]
fn transcription_provider_limits_ordered_ids_and_independent_fallbacks() {
    let mut env = BTreeMap::from([
        ("TRANSCRIPTION_PROVIDER", " OpenAI "),
        ("TRANSCRIPTION_MAX_UPLOAD_MB", " "),
        ("TRANSCRIPTION_URL", "https://example.invalid/private-path"),
        ("TRANSCRIPTION_API_KEY", "private-key"),
        ("TRANSCRIPTION_PRESET", "unknown"),
        ("TRANSCRIPTION_TYPES", "Video_Note, document, Animation"),
        ("TRANSCRIPTION_HOTWORDS", " A , b, A, "),
        ("TRANSCRIPTION_PRIORITY_CHAT_IDS", "-2, 1, -2, 0"),
        ("TRANSCRIPTION_BACKFILL_PER_RUN", "0"),
        ("TRANSCRIPTION_DRAIN_INTERVAL_MINUTES", "-1"),
        ("TRANSCRIPTION_ASK_RATE_LIMIT", "-1"),
        ("TRANSCRIPTION_ASK_MAX_OPEN", "-1"),
        ("TRANSCRIPTION_CALLBACK_URL", "https://[bad"),
        ("TRANSCRIPTION_WEBHOOK_SECRET", "whsec_private"),
    ]);
    let c = Config::from_map(&env).unwrap();
    let t = &c.transcription;
    assert!(t.enabled && t.callback_url.is_empty() && !t.max_upload_mb_set);
    assert_eq!(t.effective_max_upload_mb(), 25);
    assert_eq!(t.webhook_secret, "whsec_private");
    assert_eq!(t.preset, "auto");
    assert_eq!(
        t.types.iter().map(String::as_str).collect::<Vec<_>>(),
        ["document", "video_note"]
    );
    assert_eq!(t.hotwords, ["A", "b", "A"]);
    assert_eq!(t.priority_chat_ids, [-2, 1, 0]);
    assert_eq!(
        (
            t.backfill_per_run,
            t.drain_interval_minutes,
            t.ask_rate_limit,
            t.ask_max_open
        ),
        (1, 0, 0, 0)
    );
    assert_eq!(c.warnings.len(), 3);
    assert!(!format!("{c:?} {:?}", c.summary()).contains("private"));
    env.insert("TRANSCRIPTION_CALLBACK_URL", "http://[::1]/callback");
    env.insert("TRANSCRIPTION_WEBHOOK_SECRET", "private-key");
    env.insert("TRANSCRIPTION_MAX_UPLOAD_MB", "-1");
    env.insert("TRANSCRIPTION_TYPES", "unknown");
    let t = Config::from_map(env).unwrap().transcription;
    assert!(t.max_upload_mb_set && t.webhook_secret.is_empty() && !t.callback_url.is_empty());
    assert!(t.types.contains("voice"));
    assert_eq!(t.effective_max_upload_mb(), 0);
}
