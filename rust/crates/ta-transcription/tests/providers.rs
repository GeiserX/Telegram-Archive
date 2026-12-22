mod common;
use common::*;
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};
use ta_transcription::*;
use wiremock::{Mock, MockServer, Request, ResponseTemplate, matchers::any};

const AUDIO: &[u8] = b"synthetic-audio\0\xff";
fn audio() -> Upload {
    Upload::Bytes(AUDIO.into())
}

fn multipart(r: &Request) -> BTreeMap<String, Vec<String>> {
    let boundary = r.headers["content-type"]
        .to_str()
        .unwrap()
        .strip_prefix("multipart/form-data; boundary=")
        .unwrap();
    let body = String::from_utf8_lossy(&r.body);
    let mut fields = BTreeMap::<String, Vec<String>>::new();
    for part in body.split(&format!("--{boundary}")) {
        if let Some((header, body)) = part.split_once("\r\n\r\n") {
            let name = header
                .split_once("name=\"")
                .unwrap()
                .1
                .split('"')
                .next()
                .unwrap();
            if name == "file" {
                assert!(header.contains("filename=\"clip.ogg\""));
                assert!(header.contains("application/octet-stream"));
                assert_eq!(
                    body.trim_end_matches("\r\n"),
                    String::from_utf8_lossy(AUDIO)
                );
            }
            fields
                .entry(name.to_owned())
                .or_default()
                .push(body.trim_end_matches("\r\n").into());
        }
    }
    assert!(fields.remove("file").is_some());
    fields
}
async fn run(c: &mut TranscriptionClient) -> Result<Transcript, TranscriptionError> {
    run_upload(c, &audio()).await
}
async fn run_upload(
    c: &mut TranscriptionClient,
    upload: &Upload,
) -> Result<Transcript, TranscriptionError> {
    let server = c.detect_server().await?;
    c.transcribe(&server, upload, "clip.ogg").await
}

#[tokio::test]
async fn openai_verbose_nested_words_and_prompt() {
    let s = MockServer::start().await;
    reply(&s,"POST","/v1/audio/transcriptions",200,json!({"language":"Spanish","duration":4,"detected_language_probability":0.98,"text":"one",
        "segments":[{"start":0,"end":1.5,"text":"one","speaker_id":"A","words":[{"word":"one","start":0.2,"end":1,"probability":0.8}]}]})).await;
    let mut c = client(
        &s,
        json!({"provider":"openai","language":"es","diarize":true,"hotwords":[" one ","","two"]}),
    );
    let t = run(&mut c).await.unwrap();
    assert_eq!(t.language.as_deref(), Some("es"));
    assert_eq!(t.duration_s, Some(4.));
    assert_eq!(t.language_confidence, Some(0.98));
    assert_eq!(t.segments[0].speaker.as_deref(), Some("A"));
    assert_eq!(json!(t.words), json!([{"w":"one","s":0.2,"e":1.0,"c":0.8}]));
    let requests = s.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].headers["authorization"], "Bearer synthetic");
    assert_eq!(
        json!(multipart(&requests[0])),
        json!({"model":["whisper-1"],"response_format":["verbose_json"],
        "language":["es"],"prompt":["one, two"],"timestamp_granularities[]":["word","segment"]})
    );
}

#[tokio::test]
async fn openai_fallback_replays_file_and_remembers_only_success() {
    let s = MockServer::start().await;
    let mut c = client(&s, json!({"provider":"openai","model":"custom"}));
    for status in [400, 400, 400, 200, 200] {
        reply(
            &s,
            "POST",
            "/v1/audio/transcriptions",
            status,
            json!({"text":"ok"}),
        )
        .await;
    }
    // A disk-backed upload: every request, fallbacks included, must carry
    // the whole file, not a handle left at EOF by the request before it.
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), AUDIO).unwrap();
    let upload = Upload::File(file.path().into());
    assert_eq!(
        run_upload(&mut c, &upload).await.unwrap_err().status,
        Some(400)
    );
    for _ in 0..2 {
        assert_eq!(run_upload(&mut c, &upload).await.unwrap().text, "ok")
    }
    let requests = s.received_requests().await.unwrap();
    assert_eq!(requests.len(), 5);
    for (r, verbose) in requests.iter().zip([true, false, true, false, false]) {
        let fields = multipart(r);
        assert_eq!(
            fields["response_format"],
            [if verbose { "verbose_json" } else { "json" }]
        );
        assert_eq!(fields["model"], ["custom"]);
        assert_eq!(fields.contains_key("timestamp_granularities[]"), verbose);
    }
}

#[tokio::test]
async fn deepgram_stream_retries_and_uses_first_alternative() {
    let s = MockServer::start().await;
    let mut c = client(
        &s,
        json!({"provider":"deepgram","diarize":true,"hotwords":["ignore"]}),
    );
    for status in [429, 502] {
        reply(&s, "POST", "/v1/listen", status, json!({})).await;
    }
    reply(&s,"POST","/v1/listen",200,json!({"metadata":{"duration":5},"results":{"channels":[{"detected_language":"eng","language_confidence":0.95,
        "alternatives":[{"transcript":"One two three","confidence":0.9,"words":[
            {"word":"one","punctuated_word":"One","start":0,"end":1,"confidence":0.8,"speaker":0},
            {"word":"two","start":1,"end":2,"speaker":0},{"word":"three","start":2,"end":3,"speaker":1}]},{"transcript":"wrong"}]}]}})).await;
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), AUDIO).unwrap();
    let info = c.detect_server().await.unwrap();
    assert_eq!(c.request_options(&info)["prompt"], "");
    let t = c
        .transcribe(&info, &Upload::File(file.path().into()), "clip.ogg")
        .await
        .unwrap();
    assert_eq!(t.text, "One two three");
    assert_eq!(
        (t.duration_s, t.confidence, t.language_confidence),
        (Some(5.), Some(0.9), Some(0.95))
    );
    assert_eq!(t.language.as_deref(), Some("en"));
    assert_eq!(t.words[0].c, Some(0.8));
    assert_eq!(
        json!(t.segments),
        json!([{"s":0.0,"e":2.0,"text":"One two","speaker":"0"},{"s":2.0,"e":3.0,"text":"three","speaker":"1"}])
    );
    for r in s.received_requests().await.unwrap() {
        assert_eq!(r.headers["authorization"], "Token synthetic");
        assert_eq!(r.headers["content-type"], "audio/ogg");
        assert_eq!(r.headers["content-length"], AUDIO.len().to_string());
        assert_eq!(r.body, AUDIO);
        assert_eq!(
            r.url.query(),
            Some("model=nova-3&smart_format=true&detect_language=true&diarize_model=latest")
        );
    }
}

#[tokio::test]
async fn deepgram_hint_replaces_detection() {
    let s = MockServer::start().await;
    reply(&s, "POST", "/v1/listen", 200, json!({})).await;
    let mut c = client(
        &s,
        json!({"provider":"deepgram","model":"nova-2","language":"es"}),
    );
    assert_eq!(run(&mut c).await.unwrap().language.as_deref(), Some("es"));
    assert_eq!(
        s.received_requests().await.unwrap()[0].url.query(),
        Some("model=nova-2&smart_format=true&language=es")
    );
}

#[tokio::test]
async fn elevenlabs_only_words_and_explicit_diarize() {
    let s = MockServer::start().await;
    for options in [
        json!({"provider":"elevenlabs","diarize":true}),
        json!({"provider":"elevenlabs","model":"scribe_v1","language":"es"}),
    ] {
        reply(&s,"POST","/v1/speech-to-text",200,json!({"text":"one two!","language_code":"eng","language_probability":0.99,"audio_duration_secs":3.2,
            "words":[{"text":"one","start":0,"end":1,"speaker_id":"x"},{"type":"spacing","text":" "},{"type":"audio_event"},
            {"type":"word","text":"two!","start":1,"end":2,"speaker_id":"y"}]})).await;
        let t = run(&mut client(&s, options)).await.unwrap();
        assert_eq!(t.language.as_deref(), Some("en"));
        assert_eq!(
            (t.language_confidence, t.duration_s),
            (Some(0.99), Some(3.2))
        );
        assert_eq!(t.words.len(), 2);
        assert_eq!(t.segments[1].speaker.as_deref(), Some("y"));
    }
    let requests = s.received_requests().await.unwrap();
    for r in &requests {
        assert_eq!(r.headers["xi-api-key"], "synthetic");
        assert!(!r.headers.contains_key("authorization"));
    }
    assert_eq!(
        json!(multipart(&requests[0])),
        json!({"model_id":["scribe_v2"],"diarize":["true"],"timestamps_granularity":["word"]})
    );
    assert_eq!(
        json!(multipart(&requests[1])),
        json!({"model_id":["scribe_v1"],"diarize":["false"],"language_code":["es"],"timestamps_granularity":["word"]})
    );
}

#[tokio::test]
async fn assemblyai_upload_submit_poll_and_milliseconds() {
    let s = MockServer::start().await;
    reply(
        &s,
        "POST",
        "/v2/upload",
        200,
        json!({"upload_url":"synthetic://clip"}),
    )
    .await;
    reply(
        &s,
        "POST",
        "/v2/transcript",
        200,
        json!({"id":"a/b","status":"queued"}),
    )
    .await;
    reply(
        &s,
        "GET",
        "/v2/transcript/a%2Fb",
        200,
        json!({"status":"processing"}),
    )
    .await;
    reply(&s,"GET","/v2/transcript/a%2Fb",200,json!({"status":"completed","text":"ok","audio_duration":5,"confidence":0.87,
        "language_code":"en_us","language_confidence":0.98,"words":[{"text":"ok","start":250,"end":800,"confidence":0.8}],
        "utterances":[{"speaker":"A","start":100,"end":1500,"text":"ok"}]})).await;
    let t = run(&mut client(
        &s,
        json!({"provider":"assemblyai","diarize":true}),
    ))
    .await
    .unwrap();
    assert!(t.models.is_empty());
    assert_eq!(t.language.as_deref(), Some("en-us"));
    assert_eq!(
        (t.duration_s, t.confidence, t.language_confidence),
        (Some(5.), Some(0.87), Some(0.98))
    );
    assert_eq!(json!(t.words), json!([{"w":"ok","s":0.25,"e":0.8,"c":0.8}]));
    assert_eq!(
        json!(t.segments),
        json!([{"text":"ok","s":0.1,"e":1.5,"speaker":"A"}])
    );
    let requests = s.received_requests().await.unwrap();
    for r in &requests {
        assert_eq!(r.headers["authorization"], "synthetic")
    }
    assert_eq!(
        requests[0].headers["content-type"],
        "application/octet-stream"
    );
    assert_eq!(requests[0].body, AUDIO);
    assert_eq!(
        requests[1].body_json::<Value>().unwrap(),
        json!({"audio_url":"synthetic://clip","speaker_labels":true,"language_detection":true})
    );
}

#[tokio::test]
async fn assemblyai_immediate_error_omits_message() {
    let s = MockServer::start().await;
    reply(&s, "POST", "/v2/upload", 200, json!({"upload_url":"u"})).await;
    reply(
        &s,
        "POST",
        "/v2/transcript",
        200,
        json!({"id":"a","status":"error","error":"private detail"}),
    )
    .await;
    let error = run(&mut client(
        &s,
        json!({"provider":"assemblyai","model":"custom","language":"es"}),
    ))
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "failed");
    assert_eq!(
        s.received_requests().await.unwrap()[1]
            .body_json::<Value>()
            .unwrap(),
        json!({"audio_url":"u","speaker_labels":false,"language_code":"es","speech_models":["custom"]})
    );
}

#[tokio::test]
async fn stalled_post_is_sent_once_and_assembly_wait_includes_upload() {
    for provider in [Provider::AssemblyAi, Provider::Deepgram] {
        let s = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(2)))
            .expect(1)
            .mount(&s)
            .await;
        let mut c = TranscriptionClient::with_timing(
            &s.uri(),
            "",
            ProviderOptions {
                provider,
                ..Default::default()
            },
            Timing {
                sync: Duration::from_millis(100),
                backoffs: [Duration::ZERO; 2],
                ..Timing::default()
            },
        )
        .unwrap();
        let e = run(&mut c).await.unwrap_err();
        assert!(e.stalled && e.transient);
    }
}

#[tokio::test]
async fn no_redirect_and_safe_refusals() {
    let s = MockServer::start().await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(307).insert_header("Location", format!("{}/other", s.uri())),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(&s)
        .await;
    let mut c = client(&s, json!({"provider":"deepgram"}));
    assert_eq!(run(&mut c).await.unwrap_err().reason, "HTTP 307");
    for (code, body, reason) in [
        (402, json!({"error":"private text"}), "HTTP 402"),
        (403, json!({"error":{"code":"key_denied"}}), "key_denied"),
        (200, json!([]), "invalid_json"),
    ] {
        reply(&s, "POST", "/v1/listen", code, body).await;
        let e = run(&mut c).await.unwrap_err();
        assert_eq!(e.reason, reason);
        assert_eq!(e.refused(), code != 200);
    }
    for _ in 0..3 {
        reply(&s, "POST", "/v1/listen", 503, json!({"error":"private"})).await;
    }
    assert_eq!(run(&mut c).await.unwrap_err().reason, "HTTP 503");
}

#[tokio::test]
async fn akou_detect_and_submit_exact_fields() {
    let s = MockServer::start().await;
    reply(
        &s,
        "GET",
        "/v1/server",
        200,
        json!({"name":"akou","version":7,"capabilities":{"jobs":true},"retain_days":3}),
    )
    .await;
    reply(
        &s,
        "POST",
        "/v1/jobs",
        202,
        json!({"id":"j","status":"queued"}),
    )
    .await;
    let c = client(
        &s,
        json!({"preset":"fast","language":"es","diarize":true,"callback_url":"https://callback.invalid/h","hotwords":["omit"]}),
    );
    let server = c.detect_server().await.unwrap();
    assert!(server.job_path());
    assert_eq!(server.version, "7");
    assert_eq!(server.retain_days, 3);
    let key = attempt_key("upload", 2, Some(&c.request_options(&server)));
    assert_eq!(key, "upload.2ac0061d53ad.2");
    let job = c
        .submit_job(&audio(), "clip.ogg", "stored", Some(&key))
        .await
        .unwrap();
    assert_eq!(job["id"], "j");
    let requests = s.received_requests().await.unwrap();
    for r in &requests {
        assert_eq!(r.headers["authorization"], "Bearer synthetic");
        assert!(r.url.query().is_none())
    }
    assert_eq!(requests[1].headers["idempotency-key"], key);
    assert_eq!(
        json!(multipart(&requests[1])),
        json!({"language":["es"],"preset":["fast"],"diarize":["true"],
        "metadata":["{\"content_hash\":\"stored\"}"],"callback_url":["https://callback.invalid/h"]})
    );
}

#[tokio::test]
async fn auto_app_mode_uses_preset_and_empty_key_omits_auth() {
    let s = MockServer::start().await;
    let mut c = TranscriptionClient::new(
        &format!("{}/base", s.uri()),
        "",
        ProviderOptions {
            preset: Preset::Best,
            model: "override".into(),
            ..Default::default()
        },
    )
    .unwrap();
    reply(
        &s,
        "GET",
        "/v1/server",
        200,
        json!({"name":"akou","capabilities":{"jobs":false},"retain_days":true}),
    )
    .await;
    reply(
        &s,
        "POST",
        "/v1/audio/transcriptions",
        200,
        json!({"text":"ok"}),
    )
    .await;
    assert_eq!(run(&mut c).await.unwrap().models, ["best"]);
    let requests = s.received_requests().await.unwrap();
    for r in &requests {
        assert!(!r.headers.contains_key("authorization"));
    }
    assert_eq!(multipart(&requests[1])["model"], ["best"]);
}

#[tokio::test]
async fn akou_mismatch_missing_id_and_late_result() {
    let s = MockServer::start().await;
    let c = client(&s, json!({"provider":"akou","preset":"lite"}));
    let info = ServerInfo {
        name: "akou".into(),
        jobs: true,
        ..Default::default()
    };
    for (job, reason) in [
        (json!({"id":"j","preset":"fast"}), "options_mismatch"),
        (json!({"status":"running"}), "invalid_job"),
        // Polling refuses these locally, so the row could never be polled.
        (json!({"id":".","status":"queued"}), "invalid_job"),
        (json!({"id":"..","status":"queued"}), "invalid_job"),
    ] {
        reply(&s, "POST", "/v1/jobs", 200, job).await;
        assert_eq!(
            c.submit_attempt(&info, &audio(), "clip.ogg", "h", "h", 0)
                .await
                .unwrap_err()
                .reason,
            reason
        );
    }
    reply(
        &s,
        "POST",
        "/v1/jobs",
        200,
        json!({"id":"j","status":"done"}),
    )
    .await;
    reply(&s, "GET", "/v1/jobs/j/result", 404, json!({})).await;
    assert_eq!(
        c.submit_attempt(&info, &audio(), "clip.ogg", "h", "h", 0)
            .await
            .unwrap(),
        Submission::Pending {
            job_id: "j".into(),
            status: OpenStatus::Running
        }
    );
    reply(
        &s,
        "POST",
        "/v1/jobs",
        400,
        json!({"error":"callback_not_allowed"}),
    )
    .await;
    assert!(
        c.submit_attempt(&info, &audio(), "clip.ogg", "h", "h", 0)
            .await
            .unwrap_err()
            .refused()
    );
}
#[tokio::test]
async fn stalled_get_retries_and_keeps_opaque_id_one_segment() {
    let s = MockServer::start().await;
    let c = TranscriptionClient::with_timing(
        &format!("{}/base", s.uri()),
        "",
        ProviderOptions::default(),
        Timing {
            poll: Duration::from_millis(100),
            backoffs: [Duration::ZERO; 2],
            ..Default::default()
        },
    )
    .unwrap();
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(1)))
        .up_to_n_times(1)
        .expect(1)
        .mount(&s)
        .await;
    reply(
        &s,
        "GET",
        "/v1/jobs/one%2Ftwo%3Fx%23y",
        200,
        json!({"status":"done"}),
    )
    .await;
    assert_eq!(c.get_job("one/two?x#y").await.unwrap()["status"], "done");
}

/// Every request does it: the server question, the upload and the fallback.
#[tokio::test]
async fn each_request_names_the_program_once() {
    let s = MockServer::start().await;
    reply(&s, "GET", "/v1/server", 404, json!({})).await;
    for status in [400, 200] {
        let route = "/v1/audio/transcriptions";
        reply(&s, "POST", route, status, json!({"text":"ok"})).await;
    }
    let mut c = client(&s, json!({}));
    assert_eq!(run(&mut c).await.unwrap().text, "ok");
    let requests = s.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    for r in requests {
        let agents: Vec<_> = r.headers.get_all("user-agent").iter().collect();
        assert_eq!(agents, [ta_http::USER_AGENT]);
    }
}
