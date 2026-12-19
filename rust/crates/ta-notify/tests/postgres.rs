//! Minimal PostgreSQL v3 loopback peer. No database, authentication or catalog.
use std::{net::Ipv4Addr, sync::Arc, time::Duration};

use serde_json::{Value, json};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};
use ta_notify::realtime::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Notify, mpsc},
    time::{sleep, timeout},
};

async fn setup() -> (TcpListener, RealtimeNotifier) {
    let (server, pool) = setup_pool(PgPoolOptions::new()).await;
    (server, RealtimeNotifier::postgres(pool))
}

async fn setup_pool(options: PgPoolOptions) -> (TcpListener, PgPool) {
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let opts = PgConnectOptions::new_without_pgpass()
        .host("127.0.0.1")
        .hostaddr(Ipv4Addr::LOCALHOST)
        .port(server.local_addr().unwrap().port())
        .ssl_mode(PgSslMode::Disable)
        .username("fixture")
        .database("fixture")
        .application_name("fixture");
    (server, options.connect_lazy_with(opts))
}

/// The fake peers never answer UNLISTEN, so stop() waits out its 5 s teardown.
const STOP_BOUND: Duration = Duration::from_secs(6);

/// A stalled listener handshake: its 30 s bound, the 5 s retry delay and slack.
const HANDSHAKE_BOUND: Duration = Duration::from_secs(45);

async fn read_frame(peer: &mut TcpStream, tag: Option<u8>) -> Vec<u8> {
    if let Some(tag) = tag {
        assert_eq!(peer.read_u8().await.unwrap(), tag);
    }
    let size = peer.read_u32().await.unwrap() - 4;
    assert!(size < 16384);
    let mut body = vec![0; size as usize];
    peer.read_exact(&mut body).await.unwrap();
    body
}

async fn write_frame(peer: &mut TcpStream, tag: u8, body: &[u8]) {
    peer.write_u8(tag).await.unwrap();
    peer.write_u32(body.len() as u32 + 4).await.unwrap();
    peer.write_all(body).await.unwrap();
}

async fn startup(server: &TcpListener) -> TcpStream {
    let (mut peer, _) = server.accept().await.unwrap();
    peer.set_nodelay(true).unwrap();
    read_frame(&mut peer, None).await;
    write_frame(&mut peer, b'R', &[0; 4]).await;
    write_frame(&mut peer, b'Z', b"I").await;
    peer
}

async fn notify_peer(server: &TcpListener) -> Value {
    let mut peer = startup(server).await;
    let parse = read_frame(&mut peer, Some(b'P')).await;
    let statement = parse.split(|b| *b == 0).nth(1).unwrap();
    assert_eq!(statement, b"SELECT pg_notify($1, $2)");
    read_frame(&mut peer, Some(b'D')).await;
    read_frame(&mut peer, Some(b'S')).await;
    write_frame(&mut peer, b'1', &[]).await;
    // ParameterDescription with two text OIDs, NoData, ReadyForQuery.
    write_frame(&mut peer, b't', &[0, 2, 0, 0, 0, 25, 0, 0, 0, 25]).await;
    write_frame(&mut peer, b'n', &[]).await;
    write_frame(&mut peer, b'Z', b"I").await;

    let bind = read_frame(&mut peer, Some(b'B')).await;
    let mut args = bind.splitn(3, |b| *b == 0).nth(2).unwrap();
    let formats = args.read_u16().await.unwrap();
    args = &args[formats as usize * 2..];
    assert_eq!(args.read_u16().await.unwrap(), 2);
    let len = args.read_u32().await.unwrap() as usize;
    assert_eq!(&args[..len], b"telegram_updates");
    args = &args[len..];
    let len = args.read_u32().await.unwrap() as usize;
    let payload = serde_json::from_slice(&args[..len]).unwrap();
    for tag in b"ECS" {
        read_frame(&mut peer, Some(*tag)).await;
    }
    write_frame(&mut peer, b'2', &[]).await;
    write_frame(&mut peer, b'C', b"SELECT 1\0").await;
    write_frame(&mut peer, b'3', &[]).await;
    write_frame(&mut peer, b'Z', b"I").await;
    payload
}

#[tokio::test]
async fn notify_binds_channel_and_payload_separately() {
    let (server, notifier) = setup().await;
    let data = json!({"message":{"text":"$1 $D 'quoted' 🎉"}});
    let (sent, payload) = timeout(Duration::from_secs(3), async {
        tokio::join!(
            notifier.notify(NotificationType::NewMessage, -8, None, data.clone()),
            notify_peer(&server)
        )
    })
    .await
    .unwrap();
    assert!(sent);
    assert_eq!(
        payload,
        json!({"type":"new_message", "chat_id":-8, "account_id":null, "data":data})
    );
    let oversized = json!({"other":"x".repeat(8000)});
    assert!(
        !notifier
            .notify(NotificationType::Edit, 1, None, oversized)
            .await
    );
}

async fn subscribe(server: &TcpListener) -> TcpStream {
    let mut peer = startup(server).await;
    let query = read_frame(&mut peer, Some(b'Q')).await;
    assert_eq!(query, b"LISTEN \"telegram_updates\"\0");
    write_frame(&mut peer, b'C', b"LISTEN\0").await;
    write_frame(&mut peer, b'Z', b"I").await;
    peer
}

async fn send(peer: &mut TcpStream, payload: &str) {
    let body = format!("\0\0\0\x01telegram_updates\0{payload}\0");
    write_frame(peer, b'A', body.as_bytes()).await;
}

#[tokio::test]
async fn listen_resubscribes_skips_invalid_json_and_stops_on_stalled_socket() {
    let (server, notifier) = setup().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut listener = notifier.listen(move |payload| {
        let tx = tx.clone();
        async move {
            tx.send(payload).unwrap();
        }
    });
    timeout(Duration::from_secs(15), async {
        for n in 0..2 {
            let mut peer = subscribe(&server).await;
            send(&mut peer, "{").await;
            send(&mut peer, &json!({"n": n}).to_string()).await;
            assert_eq!(rx.recv().await.unwrap(), json!({"n": n}));
            if n == 1 {
                timeout(STOP_BOUND, listener.stop()).await.unwrap();
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn listener_caps_callbacks_before_parsing() {
    let (server, notifier) = setup().await;
    let mut listener = notifier.listen(|_| std::future::pending());
    timeout(Duration::from_secs(9), async {
        let mut peer = subscribe(&server).await;
        for _ in 0..MAX_CALLBACK_TASKS {
            send(&mut peer, "{}").await;
        }
        send(&mut peer, "{").await;
        while listener.callbacks_dropped() == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(listener.callbacks_dropped(), 1);
        listener.stop().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stop_on_a_stalled_socket_leaves_the_callers_pool_free() {
    let (server, pool) = setup_pool(
        PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(1)),
    )
    .await;
    let mut listener = RealtimeNotifier::postgres(pool.clone()).listen(|_| async {});
    let _stalled = timeout(Duration::from_secs(3), subscribe(&server))
        .await
        .unwrap();
    // The peer keeps the socket open and never answers the UNLISTEN.
    timeout(STOP_BOUND, listener.stop()).await.unwrap();
    // The stalled LISTEN connection was never one of the caller's. This does
    // not check that the listener's own socket closes: sqlx cannot force that.
    assert_eq!(pool.size(), 0);
    timeout(Duration::from_secs(1), pool.close()).await.unwrap();
}

struct DropFlag(mpsc::UnboundedSender<String>, i64);

impl Drop for DropFlag {
    fn drop(&mut self) {
        let _ = self.0.send(format!("dropped {}", self.1));
    }
}

/// Callback 0 waits for the gate, callback 99 never finishes, the rest return.
fn ordered(
    notifier: &RealtimeNotifier,
) -> (
    RealtimeListener,
    mpsc::UnboundedReceiver<String>,
    Arc<Notify>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let gate = Arc::new(Notify::new());
    let release = gate.clone();
    let listener = notifier.listen_ordered(move |payload| {
        let (tx, gate) = (tx.clone(), gate.clone());
        async move {
            let n = payload["n"].as_i64().unwrap();
            tx.send(format!("start {n}")).unwrap();
            let _flag = (n == 99).then(|| DropFlag(tx.clone(), n));
            match n {
                0 => gate.notified().await,
                99 => std::future::pending().await,
                _ => (),
            }
            tx.send(format!("end {n}")).unwrap();
        }
    });
    (listener, rx, release)
}

#[tokio::test]
async fn listen_ordered_waits_for_a_slow_callback_and_stops_inside_one() {
    let (server, notifier) = setup().await;
    let (mut listener, mut rx, release) = ordered(&notifier);
    timeout(Duration::from_secs(9), async {
        let mut peer = subscribe(&server).await;
        send(&mut peer, "{").await;
        for n in [0, 1, 99] {
            send(&mut peer, &json!({"n": n}).to_string()).await;
        }
        assert_eq!(rx.recv().await.unwrap(), "start 0");
        // Notification 1 is already on the socket; per-task delivery would start it now.
        sleep(Duration::from_millis(200)).await;
        assert!(rx.try_recv().is_err());
        release.notify_one();
        for want in ["end 0", "start 1", "end 1", "start 99"] {
            assert_eq!(rx.recv().await.unwrap(), want);
        }
        timeout(STOP_BOUND, listener.stop()).await.unwrap();
        assert_eq!(rx.recv().await.unwrap(), "dropped 99");
        assert!(rx.try_recv().is_err());
        assert_eq!(listener.callbacks_dropped(), 0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn listen_ordered_keeps_order_across_a_reconnect() {
    let (server, notifier) = setup().await;
    let (mut listener, mut rx, release) = ordered(&notifier);
    timeout(Duration::from_secs(15), async {
        let mut old = subscribe(&server).await;
        send(&mut old, &json!({"n": 0}).to_string()).await;
        send(&mut old, &json!({"n": 1}).to_string()).await;
        assert_eq!(rx.recv().await.unwrap(), "start 0");
        // Close the connection while callback 0 still runs and 1 is unread.
        old.shutdown().await.unwrap();
        sleep(Duration::from_millis(200)).await;
        assert!(rx.try_recv().is_err());
        release.notify_one();
        for want in ["end 0", "start 1", "end 1"] {
            assert_eq!(rx.recv().await.unwrap(), want);
        }
        let mut peer = subscribe(&server).await;
        send(&mut peer, &json!({"n": 2}).to_string()).await;
        for want in ["start 2", "end 2"] {
            assert_eq!(rx.recv().await.unwrap(), want);
        }
        timeout(STOP_BOUND, listener.stop()).await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn notify_times_out_when_postgres_never_answers() {
    let (server, notifier) = setup().await;
    let peer = tokio::spawn(async move {
        let (_stalled, _) = server.accept().await.unwrap();
        std::future::pending::<()>().await;
    });
    let sent = timeout(
        Duration::from_secs(7),
        notifier.notify(NotificationType::NewMessage, -8, None, json!({"ok": true})),
    )
    .await
    .expect("notify hung on a dead PostgreSQL endpoint");
    assert!(!sent);
    peer.abort();
}

#[tokio::test]
async fn notify_times_out_when_postgres_stalls_after_startup() {
    let (server, notifier) = setup().await;
    let peer = tokio::spawn(async move {
        let _stalled = startup(&server).await;
        std::future::pending::<()>().await;
    });
    let sent = timeout(
        Duration::from_secs(7),
        notifier.notify(NotificationType::NewMessage, -8, None, json!({"ok": true})),
    )
    .await
    .expect("notify hung on a PostgreSQL server that stalled mid-query");
    assert!(!sent);
    peer.abort();
}

#[tokio::test]
async fn listen_retries_after_stalled_handshake() {
    let (server, notifier) = setup().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut listener = notifier.listen(move |payload| {
        let tx = tx.clone();
        async move {
            tx.send(payload).unwrap();
        }
    });
    timeout(HANDSHAKE_BOUND, async {
        // First connection stalls during startup; listener must time out and reconnect.
        let (_stalled, _) = server.accept().await.unwrap();
        let mut peer = subscribe(&server).await;
        send(&mut peer, &json!({"n": 1}).to_string()).await;
        assert_eq!(rx.recv().await.unwrap(), json!({"n": 1}));
    })
    .await
    .expect("listener hung on a stalled PostgreSQL handshake");
    timeout(STOP_BOUND, listener.stop()).await.unwrap();
}

#[tokio::test]
async fn listen_retries_after_a_stall_during_listen() {
    let (server, notifier) = setup().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut listener = notifier.listen(move |payload| {
        let tx = tx.clone();
        async move {
            tx.send(payload).unwrap();
        }
    });
    timeout(HANDSHAKE_BOUND, async {
        // Startup completes, then LISTEN never gets an answer. The dropped
        // attempt's UNLISTEN stays stuck on this socket; the retry must not
        // wait for it.
        let _stalled = startup(&server).await;
        let mut peer = subscribe(&server).await;
        send(&mut peer, &json!({"n": 2}).to_string()).await;
        assert_eq!(rx.recv().await.unwrap(), json!({"n": 2}));
    })
    .await
    .expect("listener never reconnected after a stall during LISTEN");
    timeout(STOP_BOUND, listener.stop()).await.unwrap();
}

/// Wait until the server side of `peer` reads end of file, dropping any frame
/// the client still sends (its UNLISTEN). False when it stays open.
async fn closes_within(peer: &mut TcpStream, bound: Duration) -> bool {
    let mut sink = [0; 256];
    timeout(bound, async {
        loop {
            match peer.read(&mut sink).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    })
    .await
    .is_ok()
}

#[tokio::test]
async fn stalled_listen_attempts_close_their_sockets() {
    let (server, notifier) = setup().await;
    let mut listener = notifier.listen(|_| async {});
    // Each attempt finishes startup, then never gets an answer to LISTEN.
    let mut first = timeout(Duration::from_secs(3), startup(&server))
        .await
        .unwrap();
    let mut second = timeout(HANDSHAKE_BOUND, startup(&server))
        .await
        .expect("listener never retried after a stall during LISTEN");
    // The abandoned attempt holds no socket: at most one stays open.
    assert!(
        closes_within(&mut first, Duration::from_secs(3)).await,
        "the abandoned attempt kept its socket open"
    );
    timeout(STOP_BOUND, listener.stop()).await.unwrap();
    // stop() leaves none.
    assert!(
        closes_within(&mut second, Duration::from_secs(1)).await,
        "stop() left the running attempt's socket open"
    );
}
