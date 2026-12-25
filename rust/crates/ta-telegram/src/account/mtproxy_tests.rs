use super::*;
use ctr::cipher::{KeyIvInit, StreamCipher};
use grammers_session::{Session, types::DcOption};
use sha2::{Digest, Sha256};
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::timeout,
};

// The peer accepts only the initial, unencrypted req_pq_multi exchange.
// No account credentials, session keys or external sockets are involved.
async fn synthetic_peer(listener: &TcpListener, dc: i16) -> [u8; 64] {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut wire = [0; 64];
    socket.read_exact(&mut wire).await.unwrap();
    let cipher = |key: &[u8], iv: &[u8]| {
        let key = Sha256::digest([key, &[0xab; 16]].concat());
        ctr::Ctr128BE::<aes::Aes256>::new_from_slices(&key, iv).unwrap()
    };
    let mut read = cipher(&wire[8..40], &wire[40..56]);
    let mut header = wire;
    read.apply_keystream(&mut header);
    assert_eq!(header[56..60], [0xdd; 4]);
    assert_eq!(header[60..62], dc.to_le_bytes());
    let mut size = [0; 4];
    socket.read_exact(&mut size).await.unwrap();
    read.apply_keystream(&mut size);
    let size = u32::from_le_bytes(size) as usize;
    assert!((40..56).contains(&size));
    let mut body = vec![0; size];
    socket.read_exact(&mut body).await.unwrap();
    read.apply_keystream(&mut body);
    assert_eq!(body[..8], [0; 8]);
    assert_eq!(body[16..20], 20_u32.to_le_bytes());
    assert_eq!(body[20..24], 0xbe7e8ef1_u32.to_le_bytes());

    let mut reverse = wire[8..56].to_vec();
    reverse.reverse();
    let mut write = cipher(&reverse[..32], &reverse[32..]);
    let mut reply = [0; 11];
    reply[0] = 7;
    reply[4..8].copy_from_slice(&(-444_i32).to_le_bytes());
    write.apply_keystream(&mut reply);
    socket.write_all(&reply[..3]).await.unwrap();
    socket.write_all(&reply[3..]).await.unwrap();
    wire
}

#[tokio::test]
async fn account_pool_reconnects_through_mtproxy_and_never_dials_dc() {
    let endpoint = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let direct = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("synthetic");
    let store = crate::store::open(&dir, true).await.unwrap();
    store
        .set_dc_option(&DcOption {
            id: 42,
            ipv4: SocketAddrV4::new(Ipv4Addr::LOCALHOST, direct.local_addr().unwrap().port()),
            ipv6: "[::1]:443".parse().unwrap(),
            auth_key: None,
        })
        .await
        .unwrap();
    drop(store);
    let port = endpoint.local_addr().unwrap().port().to_string();
    let key = format!("dd{}", "ab".repeat(16));
    let cfg = ta_config::Config::from_map([
        ("TELEGRAM_PROXY_TYPE", "mtproxy"),
        ("TELEGRAM_PROXY_ADDR", "127.0.0.1"),
        ("TELEGRAM_PROXY_PORT", &port),
        ("TELEGRAM_PROXY_SECRET", &key),
    ])
    .unwrap();
    let options = Options::new(1)
        .with_proxy(cfg.telegram_proxy.as_ref().unwrap())
        .unwrap();
    let account = Account::start(&dir, &options, false).await.unwrap();
    assert!(account.validate_cdn_route(&Options::new(1)).is_err());
    let backup = account.backup().with_retry(Retry::ONCE);
    let mut previous = None;
    for _ in 0..2 {
        let (result, header) = timeout(crate::HANG_GUARD, async {
            tokio::join!(
                backup.read_in(42, &tl::functions::help::GetConfig {}),
                synthetic_peer(&endpoint, 42)
            )
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(Error::Protocol)));
        assert_ne!(previous.replace(header), Some(header));
    }
    account.shutdown().await.unwrap();
    assert!(
        timeout(Duration::from_millis(50), direct.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn configured_socks_keeps_literal_delimiters_and_unicode() {
    let endpoint = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let target: std::net::SocketAddr = "192.0.2.1:443".parse().unwrap();
    let options = Options::new(1)
        .with_proxy(&ta_config::TelegramProxy::Socks5 {
            addr: "127.0.0.1".into(),
            port: endpoint.local_addr().unwrap().port(),
            rdns: false,
            auth: Some(("sample@host".into(), "a/λ%40:b".into())),
        })
        .unwrap();
    assert!(options.proxy_url.is_none());
    assert!(options.params(None).is_err());
    let bridge = options
        .bridge(move |addr| (addr == target).then_some(1))
        .await
        .unwrap()
        .unwrap();
    assert!(!bridge.padded);
    let url = url::Url::parse(&options.params(Some(&bridge)).unwrap().proxy_url.unwrap()).unwrap();
    let connect = tokio_socks::tcp::Socks5Stream::connect_with_password(
        ("127.0.0.1", url.port().unwrap()),
        target,
        url.username(),
        url.password().unwrap(),
    );
    let peer = async {
        let (mut stream, _) = endpoint.accept().await.unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), 5);
        let count = stream.read_u8().await.unwrap();
        let mut offered = vec![0; count.into()];
        stream.read_exact(&mut offered).await.unwrap();
        assert!(offered.contains(&2));
        stream.write_all(&[5, 2]).await.unwrap();
        assert_eq!(stream.read_u8().await.unwrap(), 1);
        for expected in ["sample@host", "a/λ%40:b"] {
            let len = stream.read_u8().await.unwrap();
            let mut field = vec![0; len.into()];
            stream.read_exact(&mut field).await.unwrap();
            assert_eq!(field, expected.as_bytes());
        }
        stream.write_all(&[1, 0]).await.unwrap();
        let mut request = [0; 10];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(request, [5, 1, 0, 1, 192, 0, 2, 1, 1, 187]);
        stream
            .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
            .await
            .unwrap();
        stream.write_all(b"ok").await.unwrap();
    };
    timeout(Duration::from_secs(5), async {
        let (conn, ()) = tokio::join!(connect, peer);
        let mut bytes = [0; 2];
        conn.unwrap().read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"ok");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn closing_an_account_behind_a_proxy_releases_its_store_folder() {
    let endpoint = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("staged");
    let port = endpoint.local_addr().unwrap().port().to_string();
    let key = format!("dd{}", "ab".repeat(16));
    let cfg = ta_config::Config::from_map([
        ("TELEGRAM_PROXY_TYPE", "mtproxy"),
        ("TELEGRAM_PROXY_ADDR", "127.0.0.1"),
        ("TELEGRAM_PROXY_PORT", &port),
        ("TELEGRAM_PROXY_SECRET", &key),
    ])
    .unwrap();
    let options = Options::new(1)
        .with_proxy(cfg.telegram_proxy.as_ref().unwrap())
        .unwrap();
    let account = Account::start(&dir, &options, true).await.unwrap();
    assert!(account.bridge.is_some());
    account.shutdown_and_close().await.unwrap();
    let moved = root.path().join("published");
    std::fs::rename(&dir, &moved).unwrap();
    std::fs::remove_dir_all(&moved).unwrap();
}

/// An account behind a proxy. Telegram's address is a closed local port, so
/// nothing leaves this machine.
async fn behind(root: &std::path::Path, proxy: Option<ta_config::TelegramProxy>) -> Account {
    let dir = root.join("synthetic");
    let store = crate::store::open(&dir, true).await.unwrap();
    let dc = DcOption {
        id: 42,
        ipv4: SocketAddrV4::new(Ipv4Addr::LOCALHOST, closed_port().await),
        ipv6: "[::1]:443".parse().unwrap(),
        auth_key: None,
    };
    store.set_dc_option(&dc).await.unwrap();
    store.close().await.unwrap();
    let mut options = Options::new(1);
    if let Some(proxy) = &proxy {
        options = options.with_proxy(proxy).unwrap();
    }
    Account::start(&dir, &options, false).await.unwrap()
}

/// One attempt, whose failure is logged.
fn logged_once() -> Retry {
    Retry {
        retries: 0,
        ..Retry::default()
    }
}

/// Connects once through a proxy and returns the log.
async fn log_of_a_failed_connection(proxy: Option<ta_config::TelegramProxy>) -> Vec<String> {
    let root = tempfile::tempdir().unwrap();
    let account = behind(root.path(), proxy).await;
    let backup = account.backup().with_retry(logged_once());
    let log = ta_say::capture();
    let request = tl::functions::help::GetConfig {};
    let result = timeout(crate::HANG_GUARD, backup.read_in(42, &request)).await;
    assert!(matches!(result.unwrap(), Err(Error::Disconnected)));
    account.shutdown().await.unwrap();
    log.take()
}

async fn closed_port() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    listener.local_addr().unwrap().port()
}

const GAVE_UP: &str = "ERROR - telegram_archive.telegram_backup - Transient Error: exceeded 0 retries on get_config, giving up: Telegram connection interrupted: ";

#[tokio::test]
async fn a_failed_connection_says_why_and_whether_it_was_the_proxy() {
    let refused = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, closed_port().await));
    let refused = refused.unwrap_err().to_string();
    assert_eq!(
        log_of_a_failed_connection(None).await,
        [format!("{GAVE_UP}{refused}")]
    );
    let socks = |user: &str, password: &str, port| ta_config::TelegramProxy::Socks5 {
        addr: "127.0.0.1".into(),
        port,
        rdns: false,
        auth: Some((user.into(), password.into())),
    };
    let port = closed_port().await;
    // The SOCKS client keeps no more than this of a refused connection.
    let unreachable = "Proxy server unreachable";
    for (proxy, cause) in [
        (socks("proxyuser", "proxypass", port), unreachable),
        // These go through our own adapter.
        (socks("proxyuser@x", "proxypass%40", port), unreachable),
        (mtproxy(port), refused.as_str()),
    ] {
        let log = log_of_a_failed_connection(Some(proxy)).await;
        assert_eq!(log, [format!("{GAVE_UP}proxy connection failed: {cause}")]);
    }
}

fn mtproxy(port: u16) -> ta_config::TelegramProxy {
    ta_config::TelegramProxy::MtProxy {
        addr: "127.0.0.1".into(),
        port,
        secret: "ab".repeat(16),
    }
}

/// An open connection that breaks has its own cause, not that of another
/// connection that failed before.
#[tokio::test]
async fn an_old_proxy_failure_is_not_the_cause_of_a_later_reset() {
    let endpoint = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = endpoint.local_addr().unwrap().port();
    let root = tempfile::tempdir().unwrap();
    let account = behind(root.path(), Some(mtproxy(port))).await;
    let backup = account.backup().with_retry(logged_once());
    let log = ta_say::capture();
    let request = tl::functions::help::GetConfig {};
    let peer = async {
        let (mut open, _) = endpoint.accept().await.unwrap();
        // The header and the first bytes of the request: grammers is connected.
        open.read_exact(&mut [0; 70]).await.unwrap();
        drop(endpoint);
        let bridge = account.bridge.as_ref().unwrap();
        let url = url::Url::parse(&bridge.url).unwrap();
        let dc = account.store.as_ref().unwrap().dc_option(42).unwrap();
        let second = tokio_socks::tcp::Socks5Stream::connect_with_password(
            ("127.0.0.1", url.port().unwrap()),
            std::net::SocketAddr::from(dc.unwrap().ipv4),
            url.username(),
            url.password().unwrap(),
        );
        assert!(second.await.is_err());
    };
    let both = async { tokio::join!(backup.read_in(42, &request), peer) };
    let (result, ()) = timeout(crate::HANG_GUARD, both).await.unwrap();
    assert!(matches!(result, Err(Error::Disconnected)));
    let log = log.take();
    assert_eq!(log.len(), 1, "{log:?}");
    assert!(log[0].starts_with(GAVE_UP), "{log:?}");
    assert!(!log[0].contains("proxy"), "{log:?}");
    // The old failure is still there.
    assert!(account.proxy_failure().is_some());
    account.shutdown().await.unwrap();
}

/// Both requests have failed before the first one asks for the cause.
#[tokio::test]
async fn requests_that_fail_together_all_name_the_proxy() {
    let port = closed_port().await;
    let refused = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port));
    let refused = format!("proxy connection failed: {}", refused.unwrap_err());
    let root = tempfile::tempdir().unwrap();
    let account = behind(root.path(), Some(mtproxy(port))).await;
    let backup = account.backup();
    let both = async { tokio::join!(backup.wire.send(42, vec![]), backup.wire.send(42, vec![])) };
    let (first, second) = timeout(crate::HANG_GUARD, both).await.unwrap();
    for error in [first.unwrap_err(), second.unwrap_err()] {
        assert_eq!(backup.cause(&error).as_ref(), Some(&refused));
    }
    account.shutdown().await.unwrap();
}

/// grammers looks up the host name of a proxy only when it has one and grammers
/// connects to the proxy itself.
#[tokio::test]
async fn only_a_proxy_with_a_host_name_can_fail_its_lookup() {
    let lookup = "proxy connection failed: its host name was not found";
    for (addr, user, expected) in [
        ("proxy.invalid", "proxyuser", Some(lookup)),
        // Through our own adapter.
        ("proxy.invalid", "proxyuser@x", None),
        ("127.0.0.1", "proxyuser", None),
        ("::1", "proxyuser", None),
    ] {
        let root = tempfile::tempdir().unwrap();
        let proxy = ta_config::TelegramProxy::Socks5 {
            addr: addr.into(),
            port: 1080,
            rdns: false,
            auth: Some((user.into(), "proxypass".into())),
        };
        let account = behind(root.path(), Some(proxy)).await;
        let error = grammers_client::InvocationError::Io(std::io::Error::other("synthetic"));
        let cause = account.backup().cause(&error);
        assert_eq!(cause.as_deref(), expected, "{addr} {user}");
        account.shutdown().await.unwrap();
    }
}

/// A proxy that refuses the login gives its answer, never the login itself.
#[tokio::test]
async fn a_proxy_that_refuses_the_login_is_named_without_it() {
    for (user, password) in [("proxyuser", "proxypass"), ("proxyuser@x", "proxypass%40")] {
        let endpoint = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let proxy = ta_config::TelegramProxy::Socks5 {
            addr: "127.0.0.1".into(),
            port: endpoint.local_addr().unwrap().port(),
            rdns: false,
            auth: Some((user.into(), password.into())),
        };
        let refuse = async {
            let (mut stream, _) = endpoint.accept().await.unwrap();
            let mut offer = [0; 4];
            stream.read_exact(&mut offer).await.unwrap();
            stream.write_all(&[5, 2]).await.unwrap();
            let mut login = vec![0; 3 + user.len() + password.len()];
            stream.read_exact(&mut login).await.unwrap();
            stream.write_all(&[1, 1]).await.unwrap();
        };
        let (log, ()) = tokio::join!(log_of_a_failed_connection(Some(proxy)), refuse);
        assert_eq!(
            log,
            [format!(
                "{GAVE_UP}proxy connection failed: Password auth failure, code: 1"
            )]
        );
    }
}

/// grammers puts the whole proxy URL into some of its texts. Only the kind of
/// such an error is shown.
#[test]
fn a_text_with_a_proxy_url_is_never_shown() {
    let url = "socks5://proxyuser:proxypass@proxy.example";
    for kind in [
        std::io::ErrorKind::NotFound,
        std::io::ErrorKind::Other,
        std::io::ErrorKind::ConnectionAborted,
    ] {
        let error = std::io::Error::new(kind, format!("proxy port is missing from url: {url}"));
        for text in [crate::proxy_text(&error), crate::io_text(&error)] {
            assert!(!text.contains("proxy.example"), "{text}");
            assert!(!text.contains("proxypass"), "{text}");
        }
    }
}
