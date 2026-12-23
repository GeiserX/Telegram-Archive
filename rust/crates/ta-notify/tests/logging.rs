//! Check the crate's diagnostic output in an isolated test process.
use std::sync::Mutex;

use log::{Level, Log, Metadata, Record};
use serde_json::json;
use ta_notify::{event_webhook::*, realtime::*};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

struct Capture(Mutex<Vec<(Level, String)>>);
static LOG: Capture = Capture(Mutex::new(Vec::new()));

impl Log for Capture {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target().starts_with("ta_notify")
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            self.0
                .lock()
                .unwrap()
                .push((record.level(), record.args().to_string()));
        }
    }

    fn flush(&self) {}
}

#[tokio::test]
async fn sanitized_failures_and_warning_recovery() {
    log::set_logger(&LOG).unwrap();
    log::set_max_level(log::LevelFilter::Trace);
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = server.local_addr().unwrap();
    let notifier = RealtimeNotifier::new(RealtimeConfig {
        viewer_host: addr.ip().to_string(),
        viewer_port: addr.port(),
        push_secret: Some("fixture-header".into()),
        ..Default::default()
    })
    .unwrap();
    let mut webhook = EventWebhookSender::new(WebhookConfig {
        url: format!("http://{addr}/fixture-path"),
        enabled: true,
        headers: [("Authorization".into(), "fixture-header".into())].into(),
        ..Default::default()
    })
    .unwrap();

    let mock = async {
        for status in [500, 500, 200, 500, 404] {
            let (mut peer, _) = server.accept().await.unwrap();
            // Read the whole request. Closing a socket with unread bytes
            // sends a reset, and Windows then drops the response unread.
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(peer.read_u8().await.unwrap());
            }
            let head = String::from_utf8_lossy(&request).to_ascii_lowercase();
            let length: usize = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let mut body = vec![0; length];
            peer.read_exact(&mut body).await.unwrap();
            let response = format!(
                "HTTP/1.1 {status} mock\r\nContent-Length: 7\r\nConnection: close\r\n\r\nfixture"
            );
            peer.write_all(response.as_bytes()).await.unwrap();
        }
    };
    let deliver = async {
        for _ in 0..4 {
            notifier
                .notify(
                    NotificationType::Edit,
                    -101,
                    None,
                    json!({"new_text":"fixture-text"}),
                )
                .await;
        }
        webhook.fire(&WebhookEvent {
            event: Event::MessageDeleted,
            account_id: 1,
            chat_id: -101,
            message_id: 2,
            chat_title: None,
            sender_id: None,
            sender_name: None,
            date: None,
            text: Some("fixture-text"),
            old_text: None,
            new_text: None,
            media_type: None,
            is_outgoing: false,
        });
        webhook.drain().await;
    };
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        tokio::join!(mock, deliver);
    })
    .await
    .unwrap();
    // realtime.py:453: this server ends the connection at once.
    let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = free.local_addr().unwrap().port();
    let options = sqlx::postgres::PgConnectOptions::new_without_pgpass()
        .host("127.0.0.1")
        .port(port)
        .username("fixture")
        .database("fixture-archive")
        .ssl_mode(sqlx::postgres::PgSslMode::Disable);
    let pool = sqlx::PgPool::connect_lazy_with(options);
    let mut listener = RealtimeNotifier::postgres(pool).listen(|_| async {});
    drop(free.accept().await.unwrap());
    let ended = |logs: &[(Level, String)]| logs.iter().any(|(level, _)| *level == Level::Error);
    // Without the line the test fails, and does not wait forever.
    let limit = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !ended(&LOG.0.lock().unwrap()) && std::time::Instant::now() < limit {
        tokio::task::yield_now().await;
    }
    listener.stop().await;
    let logs = LOG.0.lock().unwrap();
    let (_, last) = logs.last().unwrap();
    assert!(last.starts_with("PostgreSQL LISTEN error: "), "{last}");
    assert!(
        logs.iter().all(|(_, s)| !s.contains("fixture")
            && !s.contains("-101")
            && !s.contains("127.0.0.1"))
    );
    let levels: Vec<_> = logs.iter().map(|(level, _)| *level).collect();
    assert_eq!(
        levels,
        [
            Level::Warn,
            Level::Debug,
            Level::Info,
            Level::Warn,
            Level::Warn,
            Level::Error
        ]
    );
}
