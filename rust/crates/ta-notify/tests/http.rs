use std::{collections::HashMap, time::Duration};

use serde_json::{Value, json};
use ta_notify::{event_webhook::*, realtime::*};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::{Instant, timeout},
};

async fn bind() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

fn config(server: &TcpListener) -> WebhookConfig {
    WebhookConfig {
        enabled: true,
        url: format!("http://{}/event", server.local_addr().unwrap()),
        ..WebhookConfig::default()
    }
}

fn event() -> WebhookEvent<'static> {
    WebhookEvent {
        event: Event::MessageEdited,
        account_id: 1,
        chat_id: -2,
        message_id: 3,
        chat_title: Some("title\n\"A\""),
        sender_id: Some(4),
        sender_name: None,
        date: Some("2024-01-01T00:00:00"),
        text: Some("a&b = 🎉\n{event}"),
        old_text: Some("\\old"),
        new_text: Some("a&b = 🎉\n{event}"),
        media_type: None,
        is_outgoing: true,
    }
}

struct Request {
    line: String,
    headers: HashMap<String, String>,
    agents: Vec<String>,
    body: String,
    at: Instant,
}

// Each exchange gets a fresh connection. Status zero simulates a transport failure.
async fn exchange(server: &TcpListener, status: u16) -> Request {
    exchange_with_length(server, status, 0).await
}

async fn exchange_with_length(server: &TcpListener, status: u16, length: usize) -> Request {
    let (stream, _) = timeout(Duration::from_secs(8), server.accept())
        .await
        .unwrap()
        .unwrap();
    let at = Instant::now();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let mut headers = HashMap::new();
    let mut agents = Vec::new();
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).await.unwrap();
        if header == "\r\n" {
            break;
        }
        let (name, value) = header.split_once(':').unwrap();
        if name.eq_ignore_ascii_case("user-agent") {
            agents.push(value.trim().to_owned());
        }
        headers.insert(name.to_lowercase(), value.trim().to_owned());
    }
    let mut bytes = vec![0; headers["content-length"].parse().unwrap()];
    reader.read_exact(&mut bytes).await.unwrap();
    if status != 0 {
        let response = format!(
            "HTTP/1.1 {status} mock\r\nLocation: /again\r\nConnection: close\r\nContent-Length: {length}\r\n\r\n"
        );
        reader
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
    }
    Request {
        line,
        headers,
        agents,
        body: String::from_utf8(bytes).unwrap(),
        at,
    }
}

/// A web firewall often refuses a request that names no client. 9.x named its
/// HTTP library.
#[tokio::test]
async fn a_request_names_the_program_or_the_configured_agent_once() {
    let default = format!("Archive-TG/{}", ta_export::APP_VERSION);
    let own = |name: &str| HashMap::from([(name.to_owned(), "own/1".to_owned())]);
    for (headers, agent) in [
        (HashMap::new(), default.as_str()),
        (own("User-Agent"), "own/1"),
        (own("USER-AGENT"), "own/1"),
    ] {
        let server = bind().await;
        let mut sender = EventWebhookSender::new(WebhookConfig {
            headers,
            ..config(&server)
        })
        .unwrap();
        sender.fire(&event());
        let request = exchange(&server, 204).await;
        sender.drain().await;
        assert_eq!(request.agents, [agent]);
    }
}

/// The second event of a message waits while the first one is retried.
#[tokio::test]
async fn events_in_order_wait_for_the_retry_of_the_one_before() {
    let server = bind().await;
    let mut sender = EventWebhookSender::new(WebhookConfig {
        body_template: "{event}".into(),
        events: [Event::MessageNew, Event::MessageDeleted].into(),
        ..config(&server)
    })
    .unwrap();
    let kind = |event| WebhookEvent {
        event,
        ..self::event()
    };
    // Nobody asked for the edit.
    sender.fire_in_order(
        &[
            Event::MessageNew,
            Event::MessageEdited,
            Event::MessageDeleted,
        ]
        .map(kind),
        true,
    );
    let mut bodies = vec![];
    for status in [500, 204, 400] {
        bodies.push(exchange(&server, status).await.body);
    }
    sender.drain().await;
    assert_eq!(bodies, ["message_new", "message_new", "message_deleted"]);
    let stats = sender.stats();
    assert_eq!((stats.webhook_sent, stats.webhook_failed), (1, 1));
}

#[tokio::test]
async fn default_payload_preserves_types_and_utf8() {
    let server = bind().await;
    let mut sender = EventWebhookSender::new(config(&server)).unwrap();
    sender.fire(&event());
    let request = exchange(&server, 201).await;
    sender.drain().await;
    assert_eq!(sender.stats().webhook_sent, 1);
    assert_eq!(request.line, "POST /event HTTP/1.1\r\n");
    assert_eq!(
        request.headers["content-type"],
        "application/json; charset=utf-8"
    );
    assert!(request.body.contains('🎉'));
    assert_eq!(
        serde_json::from_str::<Value>(&request.body).unwrap(),
        json!({
            "event": "message_edited", "account_id": 1, "chat_id": -2,
            "chat_title": "title\n\"A\"", "message_id": 3, "sender_id": "4", "sender_name": "",
            "date": "2024-01-01T00:00:00", "text":"a&b = 🎉\n{event}", "old_text": "\\old",
            "new_text":"a&b = 🎉\n{event}", "media_type": "", "is_outgoing": 1
        })
    );
}

#[tokio::test]
async fn new_messages_fire_only_when_selected() {
    let server = bind().await;
    let new_message = WebhookEvent {
        event: Event::MessageNew,
        old_text: None,
        new_text: None,
        is_outgoing: false,
        ..event()
    };
    let default = EventWebhookSender::new(config(&server)).unwrap();
    assert!(!default.wants(Event::MessageNew, -2));
    let mut sender = EventWebhookSender::new(WebhookConfig {
        events: [Event::MessageNew].into(),
        ..config(&server)
    })
    .unwrap();
    assert!(!sender.wants(Event::MessageEdited, -2));
    sender.fire(&new_message);
    let request = exchange(&server, 200).await;
    sender.drain().await;
    let body: Value = serde_json::from_str(&request.body).unwrap();
    assert_eq!(body["event"], "message_new");
    assert_eq!(body["is_outgoing"], 0);
    assert_eq!(body["new_text"], "");
    assert_eq!(sender.stats().webhook_sent, 1);
}

#[tokio::test]
async fn filtering_put_and_form_encoding() {
    let server = bind().await;
    for disabled in [
        WebhookConfig::default(),
        WebhookConfig {
            enabled: true,
            ..Default::default()
        },
    ] {
        assert!(
            !EventWebhookSender::new(disabled)
                .unwrap()
                .wants(Event::MessageDeleted, -2)
        );
    }
    let mut sender = EventWebhookSender::new(WebhookConfig {
        method: "PUT".into(),
        headers: [
            (
                "cONTENT-Type".into(),
                "application/x-www-form-urlencoded".into(),
            ),
            ("X-Fixture".into(), "test".into()),
        ]
        .into(),
        events: [Event::MessageDeleted].into(),
        chat_ids: [-2].into(),
        body_template: "kind={event}&v={text}".into(),
        ..config(&server)
    })
    .unwrap();
    assert!(!sender.wants(Event::MessageDeleted, 9));
    assert!(!sender.wants(Event::MessageEdited, -2));
    sender.fire(&event());
    sender.fire(&WebhookEvent {
        event: Event::MessageDeleted,
        ..event()
    });
    let request = exchange(&server, 204).await;
    sender.drain().await;
    assert_eq!(request.line, "PUT /event HTTP/1.1\r\n");
    assert_eq!(request.headers["x-fixture"], "test");
    assert_eq!(
        request.body,
        "kind=message_deleted&v=a%26b%20%3D%20%F0%9F%8E%89%0A%7Bevent%7D"
    );
    assert_eq!(
        sender.stats(),
        WebhookStats {
            webhook_sent: 1,
            ..Default::default()
        }
    );
}

#[tokio::test]
async fn retry_throttling_and_transport_with_backoffs() {
    let server = bind().await;
    let mut sender = EventWebhookSender::new(config(&server)).unwrap();
    sender.fire(&event());
    let a = exchange(&server, 429).await;
    let b = exchange(&server, 0).await;
    let c = exchange(&server, 200).await;
    sender.drain().await;
    assert!(b.at - a.at >= Duration::from_secs(1));
    assert!(c.at - b.at >= Duration::from_secs(4));
    assert_eq!(a.body, b.body);
    assert_eq!(b.body, c.body);
    assert_eq!(
        sender.stats(),
        WebhookStats {
            webhook_sent: 1,
            ..Default::default()
        }
    );
}

#[tokio::test]
async fn retry_budget_and_permanent_errors() {
    let server = bind().await;
    let mut sender = EventWebhookSender::new(config(&server)).unwrap();
    for statuses in [&[302][..], &[404], &[500, 600, 503]] {
        sender.fire(&event());
        for status in statuses {
            exchange(&server, *status).await;
        }
        timeout(Duration::from_millis(500), sender.drain())
            .await
            .unwrap();
    }
    assert_eq!(
        sender.stats(),
        WebhookStats {
            webhook_failed: 3,
            ..Default::default()
        }
    );
}

#[tokio::test]
async fn drops_newest_and_aborts_pending_deliveries() {
    let server = bind().await;
    let mut sender = EventWebhookSender::new(config(&server)).unwrap();
    for _ in 0..=MAX_IN_FLIGHT {
        sender.fire(&event());
    }
    assert_eq!(sender.stats().webhook_dropped, 1);
    timeout(Duration::from_secs(1), sender.close())
        .await
        .unwrap();
    assert_eq!(
        sender.stats(),
        WebhookStats {
            webhook_dropped: 1,
            ..Default::default()
        }
    );
}

/// Events that waited for a name have a bound of their own.
#[tokio::test]
async fn a_receiver_that_never_answers_fills_the_queue_only_to_its_bound() {
    let server = bind().await;
    let mut sender = EventWebhookSender::new(config(&server)).unwrap();
    let pair = [event(), event()];
    for _ in 0..MAX_WAITED / 2 {
        sender.fire_in_order(&pair, true);
    }
    assert_eq!(sender.stats().webhook_dropped, 0);
    sender.fire_in_order(&pair, true);
    assert_eq!(sender.stats().webhook_dropped, 2);
    // Each place is free again when its delivery ends.
    timeout(Duration::from_secs(5), sender.close())
        .await
        .unwrap();
    sender.fire_in_order(&pair, true);
    assert_eq!(sender.stats().webhook_dropped, 2);
}

#[tokio::test]
async fn sqlite_push_requires_200_and_passes_payload_to_viewer() {
    let server = bind().await;
    let notifier = RealtimeNotifier::new(RealtimeConfig {
        database_url: "sqlite:///:memory:".into(),
        db_type: "postgres".into(),
        viewer_host: "127.0.0.1".into(),
        viewer_port: server.local_addr().unwrap().port(),
        push_secret: Some("fixture".into()),
    })
    .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut listener = notifier.listen(move |payload| {
        let tx = tx.clone();
        async move { tx.send(payload).await.unwrap() }
    });
    for status in [0, 204, 302, 200, 500] {
        let data =
            json!({"new_text":"λ".repeat(501), "entities":[1], "date":"2024-01-01T00:00:00"});
        let (request, sent) = tokio::join!(
            exchange(&server, status),
            notifier.notify(NotificationType::Edit, -9, Some(2), data)
        );
        assert_eq!(sent, status == 200);
        assert_eq!(request.line, "POST /internal/push HTTP/1.1\r\n");
        assert_eq!(request.headers["content-type"], "application/json");
        assert_eq!(request.headers["authorization"], "Bearer fixture");
        if sent {
            listener
                .handle_http_push(serde_json::from_str(&request.body).unwrap())
                .await;
            assert_eq!(
                rx.recv().await.unwrap(),
                json!({
                    "type":"edit","account_id":2,"chat_id":-9,
                    "data":{"new_text":format!("{}…", "λ".repeat(500)), "date":"2024-01-01T00:00:00"}
                })
            );
        }
    }
    listener.stop().await;
}

#[tokio::test]
async fn stalled_request_times_out_then_retries() {
    let server = bind().await;
    let mut sender = EventWebhookSender::new(config(&server)).unwrap();
    let start = Instant::now();
    sender.fire(&event());
    let (_stalled, _) = timeout(Duration::from_secs(2), server.accept())
        .await
        .unwrap()
        .unwrap();
    let request = exchange(&server, 200).await;
    assert!(request.at - start >= Duration::from_secs(6));
    sender.drain().await;
    assert_eq!(sender.stats().webhook_sent, 1);
}

#[test]
fn no_runtime_counts_failure_without_panicking() {
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut sender = EventWebhookSender::new(WebhookConfig {
        enabled: true,
        url: format!("http://{}/event", server.local_addr().unwrap()),
        ..Default::default()
    })
    .unwrap();
    sender.fire(&event());
    assert_eq!(sender.stats().webhook_failed, 1);
}

#[tokio::test]
async fn accepted_webhook_ignores_incomplete_body() {
    let server = bind().await;
    let mut sender = EventWebhookSender::new(config(&server)).unwrap();
    sender.fire(&event());
    exchange_with_length(&server, 200, 10).await;
    timeout(Duration::from_millis(500), sender.drain())
        .await
        .unwrap();
    assert_eq!(sender.stats().webhook_sent, 1);
    assert_eq!(sender.stats().webhook_failed, 0);
}

#[tokio::test]
async fn disabled_and_ipv6_viewer_endpoints() {
    let disabled = RealtimeNotifier::disabled();
    assert!(
        !disabled
            .notify(NotificationType::Edit, 1, None, json!({}))
            .await
    );
    for (host, ok) in [
        ("::1", true),
        ("[::1]", true),
        ("", false),
        ("bad host", false),
    ] {
        let result = RealtimeNotifier::new(RealtimeConfig {
            viewer_host: host.into(),
            push_secret: Some("fixture".into()),
            ..Default::default()
        });
        assert_eq!(result.is_ok(), ok);
    }
}

#[tokio::test]
async fn external_webhook_uses_deployment_proxy() {
    // A subprocess isolates proxy settings from concurrently running tests.
    let server = bind().await;
    let port = server.local_addr().unwrap().port();
    let child = tokio::task::spawn_blocking(move || {
        bare(std::env::current_exe().unwrap())
            .env("HTTP_PROXY", format!("http://127.0.0.1:{port}"))
            .env("TA_NOTIFY_TEST_DELIVER", "1")
            .args(["--exact", "proxy_delivery_child"])
            .status()
            .unwrap()
    });
    let request = exchange(&server, 200).await;
    assert!(child.await.unwrap().success());
    assert_eq!(
        request.line,
        "POST http://recipient.invalid/event HTTP/1.1\r\n"
    );
}

#[tokio::test]
async fn dotenv_proxy_exclusions_apply_to_webhooks() {
    // The cached .env, not the process, holds both proxy settings here.
    for excluded in [false, true] {
        let server = bind().await;
        let port = server.local_addr().unwrap().port();
        let root = tempfile::tempdir().unwrap();
        let module = root.path().join("telegram_archive");
        std::fs::create_dir(&module).unwrap();
        std::fs::write(module.join("config.py"), "").unwrap();
        let mut dotenv = format!("HTTP_PROXY=http://127.0.0.1:{port}\n");
        if excluded {
            dotenv.push_str("NO_PROXY=recipient.invalid\n");
        }
        std::fs::write(module.join(".env"), dotenv).unwrap();
        // Copy the test binary beside the module so discovery finds this .env.
        let executable = root.path().join("synthetic-notify-test");
        copy_outside_this_process(&std::env::current_exe().unwrap(), &executable);
        let child = tokio::task::spawn_blocking(move || {
            bare(executable)
                .current_dir(root.path())
                .env("TA_NOTIFY_TEST_DELIVER", if excluded { "0" } else { "1" })
                .env("TA_NOTIFY_TEST_DOTENV", "1")
                .args(["--exact", "proxy_delivery_child"])
                .status()
                .unwrap()
        });
        if excluded {
            assert!(child.await.unwrap().success());
            let reached = tokio::time::timeout(Duration::from_millis(200), server.accept()).await;
            assert!(reached.is_err(), "the webhook went through the proxy");
        } else {
            let request = exchange(&server, 200).await;
            assert!(child.await.unwrap().success());
            assert_eq!(
                request.line,
                "POST http://recipient.invalid/event HTTP/1.1\r\n"
            );
        }
    }
}

/// Run the delivery child beside a `.env`, with `process` as its whole
/// environment. `install` loads the startup snapshot, as the binaries do;
/// otherwise the child reads the cached `.env` defaults.
async fn deliver_with(
    process: &[(&str, String)],
    dotenv: String,
    install: bool,
    proxied: bool,
) -> bool {
    let server = bind().await;
    let port = server.local_addr().unwrap().port();
    let proxy = format!("http://127.0.0.1:{port}");
    let root = tempfile::tempdir().unwrap();
    let module = root.path().join("telegram_archive");
    std::fs::create_dir(&module).unwrap();
    std::fs::write(module.join("config.py"), "").unwrap();
    let dotenv = dotenv.replace("PROXY_URL", &proxy);
    // Discovery starts beside the module; the snapshot reads the working directory.
    std::fs::write(module.join(".env"), &dotenv).unwrap();
    std::fs::write(root.path().join(".env"), &dotenv).unwrap();
    let executable = root.path().join("synthetic-notify-test");
    copy_outside_this_process(&std::env::current_exe().unwrap(), &executable);
    let mut command = bare(executable);
    command
        .current_dir(root.path())
        .env("TA_NOTIFY_TEST_DELIVER", if proxied { "1" } else { "0" })
        .env(
            if install {
                "TA_NOTIFY_TEST_INSTALL"
            } else {
                "TA_NOTIFY_TEST_DOTENV"
            },
            "1",
        )
        .args(["--exact", "proxy_delivery_child"]);
    for (key, value) in process {
        command.env(key, value.replace("PROXY_URL", &proxy));
    }
    let child = tokio::task::spawn_blocking(move || command.status().unwrap());
    let went = if proxied {
        // A wrong route never reaches this listener: give up instead of hanging.
        match tokio::time::timeout(Duration::from_secs(20), exchange(&server, 200)).await {
            Ok(request) => {
                assert_eq!(
                    request.line,
                    "POST http://recipient.invalid/event HTTP/1.1\r\n"
                );
                true
            }
            Err(_) => false,
        }
    } else {
        // Wait for the child first, so a late proxied request is still seen.
        let ok = child.await.unwrap().success();
        let went = tokio::time::timeout(Duration::from_millis(200), server.accept())
            .await
            .is_ok();
        drop(root);
        return ok && !went;
    };
    let ok = child.await.unwrap().success();
    drop(root);
    ok && went == proxied
}

#[tokio::test]
async fn process_proxy_settings_win_over_dotenv_spellings() {
    let dead = "http://127.0.0.1:9".to_owned();
    // The process route wins over a lowercase spelling in the file.
    assert!(
        deliver_with(
            &[("HTTP_PROXY", "PROXY_URL".into())],
            format!("http_proxy={dead}\n"),
            false,
            true
        )
        .await
    );
    // An empty process exclusion still hides the file's other spelling,
    // with or without the startup snapshot.
    for install in [false, true] {
        assert!(
            deliver_with(
                &[
                    ("HTTP_PROXY", "PROXY_URL".into()),
                    ("NO_PROXY", String::new())
                ],
                "no_proxy=recipient.invalid\n".into(),
                install,
                true
            )
            .await,
            "install: {install}"
        );
    }
    // The process exclusion wins over an uppercase spelling in the file.
    assert!(
        deliver_with(
            &[
                ("HTTP_PROXY", "PROXY_URL".into()),
                ("no_proxy", "recipient.invalid".into())
            ],
            "NO_PROXY=other.invalid\n".into(),
            false,
            false
        )
        .await
    );
}

#[tokio::test]
async fn an_empty_lowercase_proxy_setting_means_no_proxy() {
    for install in [false, true] {
        // Two spellings exist only off Windows. There, environment names are
        // case-insensitive and both spellings are one variable, as CPython's
        // Lib/os.py:796-808 upper-cases every key on nt.
        #[cfg(not(windows))]
        {
            // A set but empty lowercase spelling wins and means no proxy, as in
            // Python's urllib, in the process and in the .env.
            assert!(
                deliver_with(
                    &[
                        ("http_proxy", String::new()),
                        ("HTTP_PROXY", "PROXY_URL".into())
                    ],
                    String::new(),
                    install,
                    false
                )
                .await,
                "process, install: {install}"
            );
            assert!(
                deliver_with(
                    &[],
                    "http_proxy=\nHTTP_PROXY=PROXY_URL\n".into(),
                    install,
                    false
                )
                .await,
                "file, install: {install}"
            );
            // So does an empty lowercase exclusion list: nothing is excluded.
            assert!(
                deliver_with(
                    &[
                        ("HTTP_PROXY", "PROXY_URL".into()),
                        ("no_proxy", String::new()),
                        ("NO_PROXY", "recipient.invalid".into())
                    ],
                    String::new(),
                    install,
                    true
                )
                .await,
                "no_proxy, install: {install}"
            );
        }
        // Control: an unset lowercase spelling still falls back to the uppercase one.
        assert!(
            deliver_with(
                &[("HTTP_PROXY", "PROXY_URL".into())],
                String::new(),
                install,
                true
            )
            .await,
            "fallback, install: {install}"
        );
    }
}

#[tokio::test]
async fn the_startup_snapshot_keeps_dotenv_transport_settings() {
    // Control: a process proxy alone still carries the webhook.
    assert!(
        deliver_with(
            &[("HTTP_PROXY", "PROXY_URL".into())],
            String::new(),
            true,
            true
        )
        .await
    );
    // An exclusion from the selected .env survives installation.
    assert!(
        deliver_with(
            &[("HTTP_PROXY", "PROXY_URL".into())],
            "NO_PROXY=recipient.invalid\n".into(),
            true,
            false
        )
        .await
    );
    // So does a proxy set only in the .env.
    assert!(deliver_with(&[], "HTTP_PROXY=PROXY_URL\n".into(), true, true).await);
    // The process spelling still beats the file's other spelling.
    assert!(
        deliver_with(
            &[("HTTP_PROXY", "PROXY_URL".into())],
            "http_proxy=http://127.0.0.1:9\n".into(),
            true,
            true
        )
        .await
    );
}

/// A child with an empty environment, except what Windows needs to start
/// its sockets: without SystemRoot every request fails before it is sent.
fn bare(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut command = std::process::Command::new(program);
    command.env_clear();
    if let Some(root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", root);
    }
    command
}

// As in ta-config's startup tests: a copy written by this process can still
// be open for writing in a child forked meanwhile, and running it then fails.
fn copy_outside_this_process(from: &std::path::Path, to: &std::path::Path) {
    if cfg!(unix) {
        let status = std::process::Command::new("cp")
            .arg(from)
            .arg(to)
            .status()
            .unwrap();
        assert!(status.success(), "cp exited with {status}");
    } else {
        std::fs::copy(from, to).unwrap();
    }
}

#[tokio::test]
async fn proxy_delivery_child() {
    let Some(expected) = std::env::var_os("TA_NOTIFY_TEST_DELIVER") else {
        return;
    };
    // As the program does at startup, load the .env defaults first.
    if std::env::var_os("TA_NOTIFY_TEST_DOTENV").is_some() {
        ta_config::environment::load().unwrap();
    }
    if std::env::var_os("TA_NOTIFY_TEST_INSTALL").is_some() {
        let loaded = ta_config::v10::Loaded::process(ta_config::v10::Role::Backup, None, false);
        assert_eq!(loaded.report.errors, Vec::<String>::new());
        loaded.install().unwrap();
    }
    let mut sender = EventWebhookSender::new(WebhookConfig {
        enabled: true,
        url: "http://recipient.invalid/event".into(),
        ..Default::default()
    })
    .unwrap();
    sender.fire(&event());
    sender.drain().await;
    let expected = if expected == "0" { 0 } else { 1 };
    assert_eq!(sender.stats().webhook_sent, expected);
}

/// Regression cover: the client's 5 s total timeout, as in 9.x
/// (`ClientTimeout(total=5)`), also bounds connect and the body read.
#[tokio::test]
async fn sqlite_push_times_out_when_viewer_never_answers() {
    let server = bind().await;
    let notifier = RealtimeNotifier::new(RealtimeConfig {
        database_url: "sqlite:///:memory:".into(),
        viewer_host: "127.0.0.1".into(),
        viewer_port: server.local_addr().unwrap().port(),
        push_secret: Some("fixture".into()),
        ..Default::default()
    })
    .unwrap();
    let peer = tokio::spawn(async move {
        let (_stalled, _) = server.accept().await.unwrap();
        std::future::pending::<()>().await;
    });
    let sent = timeout(
        Duration::from_secs(7),
        notifier.notify(NotificationType::Edit, -9, Some(2), json!({})),
    )
    .await
    .expect("HTTP push hung on a dead viewer endpoint");
    assert!(!sent);
    peer.abort();
}

/// Regression cover: the client's 5 s total timeout, as in 9.x
/// (`ClientTimeout(total=5)`), also bounds connect and the body read.
#[tokio::test]
async fn sqlite_push_times_out_when_viewer_stalls_response_body() {
    let server = bind().await;
    let notifier = RealtimeNotifier::new(RealtimeConfig {
        database_url: "sqlite:///:memory:".into(),
        viewer_host: "127.0.0.1".into(),
        viewer_port: server.local_addr().unwrap().port(),
        push_secret: Some("fixture".into()),
        ..Default::default()
    })
    .unwrap();
    let peer = tokio::spawn(async move {
        let (stream, _) = server.accept().await.unwrap();
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            if line == "\r\n" {
                break;
            }
        }
        let response = "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n";
        reader
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
        std::future::pending::<()>().await;
    });
    let sent = timeout(
        Duration::from_secs(7),
        notifier.notify(NotificationType::Edit, -9, Some(2), json!({})),
    )
    .await
    .expect("HTTP push hung on a stalled response body");
    assert!(!sent);
    peer.abort();
}

/// What the archive prints about webhooks. The test runs itself again as a
/// child process, because the program's logger belongs to one process.
mod lines {
    use std::process::{Command, Stdio};
    use ta_notify::event_webhook::*;
    use tokio::{io::AsyncWriteExt, net::TcpListener};

    const NAME: &str = "lines::the_program_prints_each_webhook_outcome";
    const LEVEL: &str = "TA_TEST_LINES_LEVEL";

    async fn child(level: &str) {
        ta_say::log_archive(level);
        log::warn!(target: "hyper::client", "a library line with http://fixture.invalid/");
        log::error!(target: "ta_export", "a fixture line of a part that is not printed");
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let mut webhook = EventWebhookSender::new(WebhookConfig {
            url: format!("http://{addr}/fixture-path"),
            enabled: true,
            headers: [("Authorization".into(), "fixture-header".into())].into(),
            ..Default::default()
        })
        .unwrap();
        tokio::spawn(async move {
            let mut refusals = 3;
            loop {
                let (mut peer, _) = server.accept().await.unwrap();
                let status = if refusals > 0 { 500 } else { 204 };
                refusals -= i32::from(refusals > 0);
                tokio::spawn(async move {
                    let head = format!("HTTP/1.1 {status} x\r\nConnection: close\r\n\r\n");
                    // Read first: a close with unread bytes sends a reset.
                    peer.readable().await.unwrap();
                    let _ = peer.try_read(&mut [0; 4096]);
                    let _ = peer.write_all(head.as_bytes()).await;
                    // Then stay until the client has the answer and leaves.
                    let _ = tokio::io::copy(&mut peer, &mut tokio::io::sink()).await;
                });
            }
        });
        let event = WebhookEvent {
            event: Event::MessageDeleted,
            account_id: 1,
            chat_id: -987654,
            message_id: 2,
            chat_title: Some("fixture-title"),
            sender_id: None,
            sender_name: Some("fixture-name"),
            date: None,
            text: Some("fixture-text"),
            old_text: None,
            new_text: None,
            media_type: None,
            is_outgoing: false,
        };
        // The first is refused three times, the second arrives.
        for _ in 0..2 {
            webhook.fire(&event);
            webhook.drain().await;
        }
        for _ in 0..=MAX_IN_FLIGHT {
            webhook.fire(&event);
        }
        webhook.close().await;
        let unreachable = WebhookConfig {
            url: "http://127.0.0.1:1/fixture-path".into(),
            enabled: true,
            ..Default::default()
        };
        let mut webhook = EventWebhookSender::new(unreachable).unwrap();
        webhook.fire(&event);
        webhook.drain().await;
    }

    #[tokio::test]
    async fn the_program_prints_each_webhook_outcome() {
        if let Ok(level) = std::env::var(LEVEL) {
            return child(&level).await;
        }
        let start = |level| {
            let mut again = Command::new(std::env::current_exe().unwrap());
            again.args(["--exact", NAME, "--nocapture"]);
            let again = again.env(LEVEL, level).stderr(Stdio::piped());
            again.stdout(Stdio::null()).spawn().unwrap()
        };
        let children = ["", "DEBUG", "ERROR"].map(start);
        let failed = [
            "WARNING - Event webhook delivery failed (message_deleted: HTTP 500)",
            "WARNING - Event webhook delivery failed (message_deleted: ConnectError)",
        ];
        let dropped = "DEBUG - Event webhook dropped: 100 deliveries already in flight";
        let expected = [failed.to_vec(), vec![failed[0], dropped, failed[1]], vec![]];
        for (child, expected) in children.into_iter().zip(expected) {
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success());
            let text = String::from_utf8(output.stderr).unwrap();
            for private in ["fixture", "127.0.0.1", "-987654", "hyper"] {
                assert!(!text.contains(private), "{text}");
            }
            let name = " - telegram_archive.event_webhook - ";
            let lines: Vec<_> = text.lines().filter_map(|l| l.split_once(name)).collect();
            assert_eq!(lines.len(), text.lines().count(), "{text}");
            assert!(
                lines
                    .iter()
                    .all(|l| l.0.len() == "2026-01-01 00:00:00".len())
            );
            let lines: Vec<_> = lines.iter().map(|l| l.1).collect();
            let delivered = "DEBUG - Event webhook delivered (message_deleted)";
            let arrived = lines.contains(&delivered);
            assert_eq!(arrived, expected.contains(&dropped), "{text}");
            let rest: Vec<_> = lines.into_iter().filter(|l| *l != delivered).collect();
            assert_eq!(rest, expected, "{text}");
        }
    }
}
