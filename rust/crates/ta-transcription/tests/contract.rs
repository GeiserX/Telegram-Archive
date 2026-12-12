use serde_json::{Value, json};
use ta_transcription::*;

#[test]
fn provider_options_are_typed_and_validate_before_requests() {
    for invalid in [
        json!({"provider":"unsupported"}),
        json!({"preset":"guess"}),
        json!({"diarize":1}),
        json!({"model":false}),
        json!({"language":["en"]}),
        json!({"wait":true}),
        json!({"hotwords":"one"}),
    ] {
        assert!(serde_json::from_value::<ProviderOptions>(invalid).is_err())
    }
    for invalid in [
        "",
        "ftp://example.invalid",
        "file:///tmp",
        "https://user:pass@example.invalid",
        "audio",
    ] {
        assert!(matches!(
            TranscriptionClient::new(invalid, "", Default::default()),
            Err(ConfigError::InvalidUrl)
        ))
    }
    for invalid in [
        json!({"callback_url":"file://bad"}),
        json!({"model":"m\nx"}),
        json!({"language":"e\rs"}),
    ] {
        let options = serde_json::from_value::<ProviderOptions>(invalid).unwrap();
        assert!(options.validate().is_err())
    }
    assert!(matches!(
        TranscriptionClient::new("http://example.invalid", "a\nb", Default::default()),
        Err(ConfigError::InvalidKey)
    ));
    for name in [
        "openai",
        "auto",
        "akou",
        "assemblyai",
        "elevenlabs",
        "deepgram",
    ] {
        let provider: Provider = serde_json::from_value(json!(name)).unwrap();
        assert_eq!(provider.as_str(), name);
    }
}
#[test]
fn option_keys_match_python_including_non_ascii() {
    assert_eq!(
        options_tag(&json!({"prompt":"á🍎","language":"auto"})),
        "129fcb379fbb"
    );
    assert_eq!(
        attempt_key(
            "hash",
            0,
            Some(&json!(ProviderOptions::default().job_options()))
        ),
        "hash.004f8bdc16fb"
    );
    assert_eq!(attempt_key("hash", 2, None), "hash.2");
    assert_eq!(attempt_key("hash", 0, Some(&json!({}))), "hash");
    let c = TranscriptionClient::new(
        "https://EXAMPLE.invalid:8443/base?discard",
        "",
        ProviderOptions {
            diarize: true,
            preset: Preset::Fusion,
            ..Default::default()
        },
    )
    .unwrap();
    let mut server = ServerInfo {
        name: "deepgram".into(),
        ..Default::default()
    };
    assert_eq!(c.answer_source(&server), Provider::OpenAi);
    assert_eq!(
        c.request_options(&server),
        json!({"host":"example.invalid:8443","diarize":false,"prompt":"","language":"auto","provider":"openai","model":"whisper-1"})
    );
    server.name = "akou".into();
    assert_eq!(c.sync_model(&server), "fusion");
    server.jobs = true;
    assert_eq!(
        c.request_options(&server),
        json!({"diarize":true,"preset":"fusion","language":"auto"})
    );
}

#[test]
fn synchronous_copy_tags_preserve_the_configured_port() {
    let explicit = TranscriptionClient::new(
        "https://EXAMPLE.invalid:443/base?discard",
        "",
        Default::default(),
    )
    .unwrap();
    let implicit =
        TranscriptionClient::new("https://example.invalid/base", "", Default::default()).unwrap();
    let sync = ServerInfo::default();
    assert_eq!(
        explicit.request_options(&sync)["host"],
        "example.invalid:443"
    );
    assert_ne!(
        explicit.identity(&sync).options_tag,
        implicit.identity(&sync).options_tag
    );
    let jobs = ServerInfo {
        name: "akou".into(),
        jobs: true,
        ..Default::default()
    };
    assert_eq!(explicit.identity(&jobs), implicit.identity(&jobs));
}

#[test]
fn language_speaker_and_media_filters() {
    for (input, expected) in [
        (" Javanese ", "jv"),
        ("lao", "lo"),
        ("fra-FR", "fr-FR"),
        ("pt-BR", "pt-BR"),
        ("ger", "de"),
        ("yue", "yue"),
        ("mandarin", "zh"),
        ("ENG", "en"),
    ] {
        assert_eq!(language_tag(input).as_deref(), Some(expected));
    }
    for invalid in [
        "unknown",
        "en_US",
        "-",
        "abcdefgh",
        "en-123456789",
        "es-12345678-12345",
        "éé",
        "en ",
    ] {
        assert!(language_tag(invalid).is_none())
    }
    for invalid in ["unknown", "  null ", "None", "s?", " "] {
        assert!(real_speaker_label(invalid).is_none())
    }
    assert_eq!(real_speaker_label(" A "), Some("A"));
    assert!(is_transcribable("document", Some("VIDEO/mp4")));
    assert!(!is_transcribable("document", None));
    assert!(!is_transcribable("animation", Some("audio/ogg")));
    assert!(is_transcribable("video_note", None));
}

#[test]
fn page_and_outcomes_tolerate_bad_types() {
    let page =
        parse_events_page(&json!({"cursor":true,"events":[5,{"cursor":"23","id":"msg_1"},null]}));
    assert_eq!(page.cursor.as_deref(), Some("23"));
    assert_eq!(page.events.len(), 1);
    assert_eq!(
        parse_events_page(&json!({"cursor":0,"events":[{"cursor":3}]}))
            .cursor
            .as_deref(),
        Some("0")
    );
    for invalid in [
        json!(-3),
        json!(false),
        json!("msg_id"),
        json!("1.0"),
        json!(null),
    ] {
        assert_eq!(
            parse_events_page(&json!({"cursor":invalid,"events":[{"id":"msg_1"}]})).cursor,
            None
        )
    }
    assert!(event_data(&json!({"type":[],"data":{}})).is_none());
    assert!(
        event_data(&json!({"type":"transcription.completed","data":{"deleted":true}})).is_none()
    );
    assert!(job_outcome(&json!({"status":"done","result_url":"ignored"}), None).is_none());
    let data = flat_job(
        &json!({"id":"j","status":"done","metadata":{"content_hash":"h"},"result":{"text":"ok","language":"castilian","confidence":0.8,
        "words":[5,{"w":"ok","s":true,"e":1.2}],"segments":3,"engine":{"models":[false,"model"]}}}),
    );
    assert_eq!(metadata_hash(&data), Some("h"));
    assert_eq!(data["job_id"], "j");
    let out = job_outcome(&data, Some("v")).unwrap();
    let serialized = json!(out);
    assert_eq!(
        serialized["words"],
        json!([{"w":"ok","s":null,"e":1.2,"c":null}])
    );
    assert_eq!(serialized["segments"], json!([]));
    assert_eq!(serialized["models"], json!(["model"]));
    assert_eq!(serialized["engine_version"], "v");
    assert_eq!(serialized["language"], "es");
    assert_eq!(serde_json::from_value::<Outcome>(serialized).unwrap(), out);
}
#[test]
fn failure_codes_are_sanitized_and_event_type_wins() {
    for (kind, code, expected) in [
        ("failed", json!("bad text"), "failed"),
        ("failed", json!({"code":"audio_missing"}), "audio_missing"),
        ("cancelled", Value::Null, "cancelled"),
        ("failed", json!("x".repeat(65)), "failed"),
    ] {
        let data = event_data(
            &json!({"type":format!("transcription.{kind}"),"data":{"status":"done","error":code}}),
        )
        .unwrap();
        assert_eq!(
            json!(job_outcome(&data, None)),
            json!({"status":"failed","error":expected,"source":"akou"})
        );
    }
}

#[test]
fn standard_webhooks_known_vector_rotation_and_time_window() {
    for s in ["", "whsec_", "x_c3ludGhldGlj", "whsec_?!"] {
        assert!(WebhookKey::parse(s).is_none())
    }
    let key = WebhookKey::parse("whsec_c3ludGhldGlj").unwrap();
    let raw=br#"{"type":"transcription.completed","data":{"text":"ok","metadata":{"content_hash":"h"}}}"#;
    let sig = "v1,AAAA v1,0SEJIEXl1Ujlcglee4Wuyf8zm+FAYwdmQCzvUp3q4hU=";
    for now in [700, 1000, 1300] {
        assert_eq!(
            key.callback("msg", "1000", sig, raw, now).unwrap().unwrap()["status"],
            "done"
        );
    }
    for now in [699, 1301] {
        assert_eq!(
            key.verify("msg", "1000", sig, raw, now),
            Err(WebhookError::Stale)
        )
    }
    for time in ["+1000", "1000.0", "99999999999999999999999999"] {
        assert_eq!(
            key.verify("msg", time, sig, raw, 1000),
            Err(WebhookError::Stale)
        )
    }
    assert_eq!(
        key.verify("msg", "1000", sig, b"changed", 1000),
        Err(WebhookError::BadSignature)
    );
    assert_eq!(
        key.verify("msg", "1000", &sig.replace("v1", "v2"), raw, 1000),
        Err(WebhookError::BadSignature)
    );
    assert_eq!(
        key.verify("", "1000", sig, raw, 1000),
        Err(WebhookError::MissingHeaders)
    );
    assert_eq!(
        key.verify("msg", "1000", sig, &vec![0; CALLBACK_MAX_BYTES + 1], 1000),
        Err(WebhookError::TooLarge)
    );
}
#[test]
fn retry_caps_probes_and_upload_defaults() {
    assert_eq!(
        retry_decision("expired", 3, 0, false),
        RetryDecision::ProbeAfter(7200)
    );
    assert_eq!(
        retry_decision("file_missing", 3, 0, false),
        RetryDecision::FileCheck
    );
    assert_eq!(retry_decision("expired", 3, 0, true), RetryDecision::Retry);
    assert_eq!(retry_decision("failed", 3, 3, true), RetryDecision::Retire);
    assert_eq!(
        retry_decision("expired", 10, 0, true),
        RetryDecision::Retire
    );
    let mut settings = DrainSettings::default();
    assert_eq!(
        settings.upload_limit(Provider::OpenAi),
        Some(25 * 1024 * 1024)
    );
    assert_eq!(
        settings.upload_limit(Provider::Auto),
        Some(500 * 1024 * 1024)
    );
    settings.max_upload_mb = Some(0);
    assert_eq!(settings.upload_limit(Provider::OpenAi), None);
}
