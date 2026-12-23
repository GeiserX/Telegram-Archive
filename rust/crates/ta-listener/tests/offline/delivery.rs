// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use serde_json::json;
use std::time::Duration;
use ta_listener::{DisabledDelivery, RealtimeConfig};
use ta_notify::event_webhook::WebhookStats;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

pub(super) fn viewer(server: &MockServer) -> RealtimeConfig {
    RealtimeConfig {
        viewer_host: "127.0.0.1".into(),
        viewer_port: server.address().port(),
        ..Default::default()
    }
}

pub(super) async fn bodies(server: &MockServer, route: &str) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|req| req.url.path() == route)
        .map(|req| req.body_json().unwrap())
        .collect()
}

pub(super) async fn endpoints(push_status: u16) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/internal/push"))
        .respond_with(ResponseTemplate::new(push_status))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/events"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;
    server
}

fn hooks(server: &MockServer, mode: &str) -> Config {
    config(&[
        ("EVENT_WEBHOOK_ENABLED", "true"),
        ("EVENT_WEBHOOK_METHOD", "PUT"),
        ("EVENT_WEBHOOK_URL", &format!("{}/events", server.uri())),
        ("EVENT_WEBHOOK_CHAT_IDS", "7"),
        ("LISTEN_DELETIONS", "true"),
        ("DELETION_MODE", mode),
    ])
}

#[tokio::test]
async fn delivery_uses_archived_identity_and_first_tombstone_only() {
    let server = endpoints(200).await;
    let cfg = hooks(&server, "soft");
    let (mut first, p) = setup(&cfg).await;
    // Offline apply never consults real endpoints, even with hooks configured.
    first
        .apply(
            &mut Offline,
            &batch(vec![
                new(msg(7, 2, "other")),
                edit(msg(7, 2, "other edit"), 50),
            ]),
        )
        .await
        .unwrap();
    let mut live = Listener::open(
        Database::Sqlite(p.clone()),
        cfg.for_account(1).unwrap(),
        200,
    )
    .await
    .unwrap()
    .with_delivery(viewer(&server))
    .unwrap();
    assert!(live.disabled_delivery().is_empty());
    live.apply(
        &mut Offline,
        &batch(vec![new(msg(7, 2, "old")), edit(msg(8, 3, "quiet"), 50)]),
    )
    .await
    .unwrap();
    sqlx::query("UPDATE chats SET first_name='Test',last_name='Chat',username='sample' WHERE account_id=2 AND id=7")
        .execute(&p).await.unwrap();
    sqlx::query("UPDATE messages SET sender_name='Archived',sender_id=42 WHERE account_id=2 AND chat_id=7 AND id=2")
        .execute(&p).await.unwrap();
    let pins = t::UpdatePinnedMessages {
        pinned: true,
        peer: t::PeerUser { user_id: 7 }.into(),
        messages: vec![2],
        pts: 4,
        pts_count: 1,
    }
    .into();
    live.apply(
        &mut Offline,
        &batch(vec![
            edit(msg(7, 2, "new"), 55),
            edit(msg(7, 2, "stale"), 54),
            edit(msg(7, 2, "new"), 55),
            edit(msg(8, 3, "filtered hook"), 55),
            pins,
            react(2, false),
        ]),
    )
    .await
    .unwrap();
    live.apply(&mut Offline, &batch(vec![delete(&[2, 2])]))
        .await
        .unwrap();
    live.close_delivery().await;
    assert_eq!(live.webhook_stats().webhook_sent, 2);
    let frames = bodies(&server, "/internal/push").await;
    assert_eq!(
        frames
            .iter()
            .map(|f| f["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "new_message",
            "edit",
            "edit",
            "pin",
            "reaction",
            "delete",
            "delete"
        ]
    );
    for (i, frame) in frames.iter().enumerate() {
        assert_eq!(frame["account_id"], 2);
        assert_eq!(frame["chat_id"], if i == 2 { 8 } else { 7 });
    }
    let events = bodies(&server, "/events").await;
    assert_eq!(events.len(), 2);
    for event in &events {
        assert_eq!(event["account_id"], 2);
        assert_eq!(event["chat_id"], 7);
        assert_eq!(event["message_id"], 2);
        assert_eq!(event["sender_id"], "42");
        assert_eq!(event["sender_name"], "Archived");
        assert_eq!(event["chat_title"], "Test Chat (@sample)");
        assert_eq!(event["text"], "new");
    }
    let edited = events
        .iter()
        .find(|e| e["event"] == "message_edited")
        .unwrap();
    assert_eq!(edited["old_text"], "old");
    assert_eq!(edited["new_text"], "new");
    // 9.x sends the edit time with its UTC offset, as the webhook docs promise.
    assert_eq!(edited["date"], "1970-01-01T00:00:55+00:00");
    let deleted = events
        .iter()
        .find(|e| e["event"] == "message_deleted")
        .unwrap();
    assert_eq!(deleted["date"], frames[5]["data"]["deleted_at"]);
    assert_eq!(
        scalar(
            &p,
            "SELECT is_deleted FROM messages WHERE account_id=1 AND chat_id=7 AND id=2"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn failed_writes_cannot_publish_or_checkpoint_and_viewer_errors_are_isolated() {
    let server = endpoints(503).await;
    let cfg = hooks(&server, "hard");
    let (mut listener, p) = setup(&cfg).await;
    listener
        .apply(&mut Offline, &batch(vec![new(msg(7, 2, "original"))]))
        .await
        .unwrap();
    let mut live = listener.with_delivery(viewer(&server)).unwrap();
    let mut local = live.subscribe();
    for (operation, update) in [
        ("UPDATE OF text ON messages", edit(msg(7, 2, "wrong"), 50)),
        ("INSERT ON messages", new(msg(7, 3, "wrong"))),
        ("INSERT ON reaction_history", react(1, false)),
        ("DELETE ON messages", delete(&[2])),
    ] {
        let ddl = format!(
            "CREATE TRIGGER reject_write BEFORE {operation} BEGIN SELECT RAISE(ABORT,'retry'); END"
        );
        sqlx::query(sqlx::AssertSqlSafe(ddl))
            .execute(&p)
            .await
            .unwrap();
        let mut feed = Feed {
            queue: VecDeque::from([batch(vec![update])]),
            acks: 0,
            fail_ack: false,
            held: None,
        };
        assert!(
            live.drive(&mut feed, &mut Offline, pending())
                .await
                .is_err()
        );
        assert_eq!(feed.acks, 0);
        assert!(local.try_recv().is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
        sqlx::query("DROP TRIGGER reject_write")
            .execute(&p)
            .await
            .unwrap();
    }
    assert_eq!(scalar(&p, "SELECT count(*) FROM message_versions").await, 0);
    let mut feed = Feed {
        queue: VecDeque::from([batch(vec![delete(&[2])])]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    // End of this synthetic feed is a transport stop after the successful ack.
    assert!(matches!(
        live.drive(&mut feed, &mut Offline, pending()).await,
        Err(ta_listener::Error::Telegram(ta_telegram::Error::Stopped))
    ));
    assert_eq!(feed.acks, 1);
    assert_eq!(scalar(&p, "SELECT count(*) FROM messages").await, 0);
    let events = bodies(&server, "/events").await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["text"], "original");
    assert_eq!(
        bodies(&server, "/internal/push").await[0]["data"]["deletion_mode"],
        "hard"
    );
}

fn voice() -> t::Message {
    let mut m = doc(12345);
    let Some(e::MessageMedia::Document(media)) = &mut m.media else {
        unreachable!()
    };
    let Some(e::Document::Document(d)) = &mut media.document else {
        unreachable!()
    };
    d.mime_type = "audio/ogg".into();
    d.attributes = vec![
        t::DocumentAttributeAudio {
            voice: true,
            duration: 1,
            title: None,
            performer: None,
            waveform: None,
        }
        .into(),
    ];
    m
}

#[tokio::test]
async fn current_voice_download_enqueues_once_for_the_resolved_account() {
    let dir = tempfile::tempdir().unwrap();
    let server = endpoints(200).await;
    Mock::given(method("POST"))
        .and(path("/v1/audio/transcriptions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"text":"example","language":"eng"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    let cfg = config(&[
        ("BACKUP_PATH", dir.path().to_str().unwrap()),
        ("TRANSCRIPTION_PROVIDER", "openai"),
        ("TRANSCRIPTION_URL", &server.uri()),
    ]);
    let (mut first, p) = setup(&cfg).await;
    let packet = batch(vec![new(voice())]);
    first.apply(&mut Offline, &packet).await.unwrap();
    let mut live = Listener::open(
        Database::Sqlite(p.clone()),
        cfg.for_account(1).unwrap(),
        200,
    )
    .await
    .unwrap()
    .with_delivery(viewer(&server))
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_media BEFORE INSERT ON media BEGIN SELECT RAISE(ABORT,'retry'); END",
    )
    .execute(&p)
    .await
    .unwrap();
    assert!(live.apply(&mut Offline, &packet).await.is_err());
    live.close_delivery().await;
    assert!(server.received_requests().await.unwrap().is_empty());
    sqlx::query("DROP TRIGGER fail_media")
        .execute(&p)
        .await
        .unwrap();
    live.apply(&mut Offline, &packet).await.unwrap();
    live.apply(&mut Offline, &packet).await.unwrap();
    live.close_delivery().await;
    assert_eq!(
        scalar(
            &p,
            "SELECT count(*) FROM media WHERE type='voice' AND downloaded=1"
        )
        .await,
        2
    );
    assert_eq!(
        scalar(&p, "SELECT count(*) FROM media_transcripts").await,
        1
    );
    assert_eq!(
        scalar(
            &p,
            "SELECT account_id FROM media_transcripts WHERE status='done'"
        )
        .await,
        2
    );
    let frames = bodies(&server, "/internal/push").await;
    let transcript = frames.iter().find(|f| f["type"] == "transcript").unwrap();
    assert_eq!(transcript["account_id"], 2);
    assert_eq!(transcript["chat_id"], 7);
    assert_eq!(transcript["data"]["media_id"], "7_2_voice");
    assert!(transcript["data"].get("text").is_none());
}

#[tokio::test]
async fn shutdown_finishes_the_started_envelope_and_bounds_stalled_hooks() {
    let server = MockServer::start().await;
    Mock::given(path("/events"))
        .respond_with(ResponseTemplate::new(204).set_delay(Duration::from_secs(30)))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/internal/push"))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let cfg = hooks(&server, "soft");
    let (mut listener, p) = setup(&cfg).await;
    listener
        .apply(&mut Offline, &batch(vec![new(msg(7, 2, "original"))]))
        .await
        .unwrap();
    let mut live = listener.with_delivery(viewer(&server)).unwrap();
    let mut local = live.subscribe();
    let mut feed = Feed {
        queue: VecDeque::from([
            batch(vec![edit(msg(7, 2, "saved"), 50)]),
            batch(vec![delete(&[2])]),
        ]),
        acks: 0,
        fail_ack: false,
        held: None,
    };
    let stop = async {
        local.recv().await.unwrap();
    };
    tokio::time::timeout(
        Duration::from_secs(6),
        live.drive(&mut feed, &mut Offline, stop),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(feed.acks, 1);
    assert_eq!(live.webhook_stats().webhook_sent, 0);
    assert_eq!(
        scalar(
            &p,
            "SELECT count(*) FROM messages WHERE text='saved' AND is_deleted=0"
        )
        .await,
        1
    );
    assert_eq!(meta(&p, "listener_active_since").await, "");
}

// The viewer answers late, or never within the test. The listener stores every
// update meanwhile and ends within its bound. What the viewer gets is in order.
#[tokio::test]
async fn a_slow_viewer_delays_no_update_and_gets_its_events_in_order() {
    for (delay, received) in [(100, 3), (30_000, 1)] {
        let server = MockServer::start().await;
        Mock::given(path("/internal/push"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(delay)))
            .mount(&server)
            .await;
        let cfg = config(&[("LISTEN_DELETIONS", "true")]);
        let (listener, p) = setup(&cfg).await;
        let mut live = listener.with_delivery(viewer(&server)).unwrap();
        let mut feed = Feed {
            queue: VecDeque::from([
                batch(vec![new(msg(7, 2, "first"))]),
                batch(vec![edit(msg(7, 2, "second"), 50)]),
                batch(vec![delete(&[2])]),
            ]),
            acks: 0,
            fail_ack: false,
            held: None,
        };
        // The feed ends after its last update. A push in turn waits 5 seconds
        // for each of the three.
        let mut client = Offline;
        let drive = live.drive(&mut feed, &mut client, pending());
        let ended = tokio::time::timeout(Duration::from_secs(4), drive).await;
        assert!(ended.expect("no update waits for the viewer").is_err());
        assert_eq!(feed.acks, 3);
        let q = "SELECT count(*) FROM messages WHERE text='second' AND is_deleted=1";
        assert_eq!(scalar(&p, q).await, 1);
        let frames = bodies(&server, "/internal/push").await;
        let kinds: Vec<_> = frames.iter().map(|f| f["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["new_message", "edit", "delete"][..received]);
    }
}

// Each value passes config validation but cannot build an HTTP client. The
// optional part turns off and archive capture continues.
#[tokio::test]
async fn invalid_optional_delivery_settings_never_block_capture() {
    for (key, value) in [
        ("EVENT_WEBHOOK_URL", "http://127.0.0.1:99999/x"),
        ("EVENT_WEBHOOK_URL", "http://exa mple/x"),
        ("EVENT_WEBHOOK_HEADERS", r#"{"X Token":"a"}"#),
        ("EVENT_WEBHOOK_HEADERS", r#"{"Authorization":"a\nb"}"#),
    ] {
        let mut pairs = vec![
            ("EVENT_WEBHOOK_ENABLED", "true"),
            ("EVENT_WEBHOOK_URL", "http://127.0.0.1:9/x"),
            ("LISTEN_DELETIONS", "true"),
            ("TRANSCRIPTION_PROVIDER", "openai"),
            ("TRANSCRIPTION_URL", "http://127.0.0.1:99999"),
        ];
        pairs.retain(|(k, _)| *k != key);
        pairs.push((key, value));
        let cfg = config(&pairs);
        assert!(cfg.event_webhook.enabled, "{key}");
        assert!(cfg.transcription.enabled, "{key}");
        let (mut listener, p) = setup(&cfg).await;
        listener
            .apply(&mut Offline, &batch(vec![new(msg(7, 2, "original"))]))
            .await
            .unwrap();
        let mut live = listener
            .with_delivery(RealtimeConfig {
                viewer_host: "exa mple".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            live.disabled_delivery(),
            [
                DisabledDelivery::ViewerPush,
                DisabledDelivery::EventWebhook,
                DisabledDelivery::Transcription,
            ],
            "{key}"
        );
        for part in live.disabled_delivery() {
            let text = part.to_string();
            assert!(!text.contains("99999") && !text.contains("mple") && !text.contains("Token"));
        }
        live.apply(&mut Offline, &batch(vec![edit(msg(7, 2, "edited"), 50)]))
            .await
            .unwrap();
        assert_eq!(
            scalar(&p, "SELECT count(*) FROM messages WHERE text='edited'").await,
            1
        );
        live.apply(&mut Offline, &batch(vec![delete(&[2])]))
            .await
            .unwrap();
        assert_eq!(
            scalar(&p, "SELECT count(*) FROM messages WHERE is_deleted=0").await,
            0
        );
        live.close_delivery().await;
        assert_eq!(live.webhook_stats(), WebhookStats::default());
    }
}
