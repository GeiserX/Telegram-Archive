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
    let account = Account::start(&dir, options, "123", false).await.unwrap();
    assert!(account.validate_cdn_route(&Options::new(1)).is_err());
    let backup = account.backup().with_retry(Retry::ONCE);
    let mut previous = None;
    for _ in 0..2 {
        let (result, header) = timeout(Duration::from_secs(5), async {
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
