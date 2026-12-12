use super::*;
use grammers_client::sender::{Sender, ServerAddr};
use grammers_mtproto::mtp::Plain;

#[test]
fn openssl_header_and_continued_counter_vectors() {
    // SHA-256 and openssl enc -aes-256-ctr, seed 00..3f, secret 00..0f.
    let seed = std::array::from_fn(|i| i as u8);
    let secret = std::array::from_fn(|i| i as u8);
    let (wire, mut send, mut receive) = handshake(seed, 6, &secret).unwrap();
    assert_eq!(&wire[..56], &seed[..56]);
    assert_eq!(
        &wire[56..],
        &[0x7f, 0xb7, 0xa7, 0xad, 0xbf, 0x08, 0xad, 0xe4]
    );
    let mut data = [0; 16];
    send.apply_keystream(&mut data[..3]);
    send.apply_keystream(&mut data[3..]);
    assert_eq!(
        u128::from_be_bytes(data),
        0x56decc6a1a716c4ddc43210950313d5c
    );
    data.fill(0);
    receive.apply_keystream(&mut data);
    assert_eq!(
        u128::from_be_bytes(data),
        0xa009d788844755e13983ff70624a393b
    );
}

#[test]
fn padding_is_removed_from_plain_and_encrypted_messages_only() {
    let mut plain = vec![0; 28];
    plain[16] = 8;
    for payload in [plain, vec![0x55; 72]] {
        for pad in 0..=15 {
            let size = payload.len() + pad;
            let mut frame = (size as u32).to_le_bytes().to_vec();
            frame.extend_from_slice(&payload);
            frame.resize(4 + size, 0xfa);
            for n in 0..frame.len() {
                assert_eq!(
                    Padded.unpack(&mut frame[..n]),
                    Err(TransportError::MissingBytes)
                );
            }
            frame.extend_from_slice(&[4, 0, 0, 0]);
            let off = Padded.unpack(&mut frame).unwrap();
            assert_eq!(off.next_offset, 4 + size);
            assert_eq!(frame[off.data_range], payload);
        }
        let mut buf = DequeBuffer::with_capacity(100, 4);
        buf.extend_back(&payload);
        Padded.pack(&mut buf);
        let off = Padded.unpack(buf.as_mut()).unwrap();
        assert_eq!(off.next_offset, buf.len());
        assert_eq!(&buf[off.data_range], payload);
    }
}

#[test]
fn malformed_lengths_and_padded_transport_errors() {
    for size in [-1_i32, 0, 3, 1_048_577] {
        assert_eq!(
            Padded.unpack(&mut size.to_le_bytes()),
            Err(TransportError::BadLen { got: size })
        );
    }
    for size in [0, 1, 4, 24, u32::MAX] {
        let mut frame = [0; 44];
        frame[0] = 40;
        frame[20..24].copy_from_slice(&size.to_le_bytes());
        assert!(matches!(
            Padded.unpack(&mut frame),
            Err(TransportError::BadLen { .. })
        ));
    }
    let mut frame = [0; 23];
    frame[0] = 19;
    frame[4..8].copy_from_slice(&(-404_i32).to_le_bytes());
    assert_eq!(
        Padded.unpack(&mut frame),
        Err(TransportError::BadStatus { status: 404 })
    );
}

#[test]
fn malformed_or_conflicting_settings_are_redacted() {
    let key = "dd".repeat(16);
    for (addr, port, secret) in [
        ("", 443, key.as_str()),
        ("user@proxy.invalid", 443, &key),
        ("proxy.invalid/path", 443, &key),
        ("proxy.invalid:43", 443, &key),
        ("proxy.invalid", 0, &key),
        ("proxy.invalid", 443, "bad"),
        ("proxy.invalid", 443, "+a000000000000000000000000000000"),
    ] {
        let Err(e) = Endpoint::new(addr, port, secret) else {
            panic!("invalid endpoint accepted")
        };
        assert_eq!(e.to_string(), "invalid MTProxy");
    }
    assert_eq!(Endpoint::new("[::1]", 443, &key).unwrap().host, "::1");
    let mut options = crate::Options::new(1)
        .with_proxy(&ta_config::TelegramProxy::MtProxy {
            addr: "::1".into(),
            port: 443,
            secret: key,
        })
        .unwrap();
    options.proxy_url = Some("socks5://proxy.invalid:443".into());
    assert!(options.validate_proxy().is_err());
}

#[tokio::test]
async fn unauthorized_and_unmapped_sockets_never_reach_the_endpoint() {
    let peer = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let endpoint = Endpoint::new(
        "127.0.0.1",
        peer.local_addr().unwrap().port(),
        &"ab".repeat(16),
    )
    .unwrap();
    let bridge = Bridge::start(Route::Mt(endpoint), |_| None).await.unwrap();
    let mut wrong = url::Url::parse(&bridge.url).unwrap();
    wrong.set_password(Some(&"0".repeat(32))).unwrap();
    for proxy in [wrong.to_string(), bridge.url.clone()] {
        let route = ServerAddr::Proxied {
            address: peer.local_addr().unwrap(),
            proxy,
        };
        assert!(
            timeout(
                Duration::from_secs(3),
                Sender::connect(Padded, Plain::new(), route)
            )
            .await
            .unwrap()
            .is_err()
        );
    }
    assert!(
        timeout(Duration::from_millis(50), peer.accept())
            .await
            .is_err()
    );
}
