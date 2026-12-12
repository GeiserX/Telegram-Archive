//! Grammers' normal sender pool stores keys in the account session and
//! recognizes only built-in RSA fingerprints. CDN keys are instead supplied
//! by help.getCdnConfig. Use a disposable sender with its own key exchange.
use super::{Backup, CdnFile, Error, GetCdnFile, Options, Reader, Result, tl};
use crate::mtproxy::{Bridge, Padded};
use grammers_client::{
    InvocationError,
    sender::{Sender, ServerAddr},
};
use grammers_crypto as crypto;
use grammers_mtproto::{
    mtp::{Encrypted, Plain},
    transport::{Abridged, Error as TransportError, Transport},
};
use num_bigint::BigUint;
use rsa::{PublicKey, pkcs1::DecodeRsaPublicKey, pkcs8::DecodePublicKey, traits::PublicKeyParts};
use sha1::{Digest, Sha1};
use std::{
    net::{IpAddr, SocketAddr},
    time::{SystemTime, UNIX_EPOCH},
};
use tl::{Deserializable, Serializable, enums as e, functions as f, types as t};

type Framing = Box<dyn Transport + Send>;

pub(super) struct Connection<'a> {
    options: &'a Options,
    address: SocketAddr,
    dc: i32,
    keys: Vec<(i64, crypto::rsa::Key)>,
    sender: Option<Sender<Framing, Encrypted>>,
    bridge: Option<Bridge>,
}

fn address(routes: &[e::DcOption], dc: i32) -> Result<SocketAddr> {
    let mut selected = None;
    for e::DcOption::Option(route) in routes {
        if route.id != dc {
            continue;
        }
        if !route.cdn {
            return Err(Error::Cdn);
        }
        if route.tcpo_only || route.secret.is_some() || !(1..=65535).contains(&route.port) {
            continue;
        }
        if let Ok(ip) = route.ip_address.parse::<IpAddr>()
            && ip.is_ipv6() == route.ipv6
            && !ip.is_unspecified()
            && (selected.is_none() || ip.is_ipv4())
        {
            selected = Some(SocketAddr::new(ip, route.port as u16));
        }
    }
    selected.ok_or(Error::Cdn)
}

fn public_key(pem: &str) -> Option<(i64, crypto::rsa::Key)> {
    let key = PublicKey::from_pkcs1_pem(pem)
        .or_else(|_| PublicKey::from_public_key_pem(pem))
        .ok()?;
    if key.n().bit_width() != 2048 {
        return None;
    }
    // TL encodes unsigned integers without the ASN.1 sign octet or limb padding.
    let n = key.n_bytes();
    let e = key.e_bytes();
    let mut bytes = n.as_ref().to_bytes();
    bytes.extend(e.as_ref().to_bytes());
    let fingerprint = i64::from_le_bytes(Sha1::digest(bytes)[12..].try_into().ok()?);
    // Grammers takes decimal inputs, independent of the bigint display format.
    let decimal = |value: &[u8]| BigUint::from_bytes_be(value).to_str_radix(10);
    Some((
        fingerprint,
        crypto::rsa::Key::new(&decimal(&n), &decimal(&e))?,
    ))
}

impl<'a> Connection<'a> {
    pub(super) async fn new(backup: &Backup<'_>, dc: i32, options: &'a Options) -> Result<Self> {
        if options.api_id <= 0 {
            return Err(Error::Invalid("API ID"));
        }
        let e::Config::Config(config) = backup.read(&f::help::GetConfig {}).await?;
        let address = address(&config.dc_options, dc)?;
        let e::CdnConfig::Config(config) = backup.read(&f::help::GetCdnConfig {}).await?;
        let keys: Vec<_> = config
            .public_keys
            .into_iter()
            .filter_map(|e::CdnPublicKey::Key(k)| {
                (k.dc_id == dc).then(|| public_key(&k.public_key)).flatten()
            })
            .collect();
        if keys.is_empty() {
            return Err(Error::Cdn);
        }
        Ok(Self {
            options,
            address,
            dc,
            keys,
            sender: None,
            bridge: options
                .bridge(move |target| (target == address).then_some(dc))
                .await?,
        })
    }

    fn route(&self) -> (Framing, ServerAddr) {
        let address = self.address;
        if let Some(bridge) = &self.bridge {
            return (
                if bridge.padded {
                    Box::new(Padded)
                } else {
                    Box::new(Abridged::new())
                },
                ServerAddr::Proxied {
                    address,
                    proxy: bridge.url.clone(),
                },
            );
        }
        let route = match &self.options.proxy_url {
            Some(proxy) => ServerAddr::Proxied {
                address,
                proxy: proxy.clone(),
            },
            None => ServerAddr::Tcp { address },
        };
        (Box::new(Abridged::new()), route)
    }

    async fn connect(&mut self) -> Result<Sender<Framing, Encrypted>> {
        let (transport, route) = self.route();
        let mut plain = Sender::connect(transport, Plain::new(), route)
            .await
            .map_err(|_| Error::Disconnected)?;
        let nonce = random()?;
        let e::ResPq::Pq(reply) = plain.invoke(&f::ReqPqMulti { nonce }).await?;
        if reply.nonce != nonce {
            return Err(Error::Cdn);
        }
        let (fingerprint, key) = self
            .keys
            .iter()
            .find(|(fp, _)| reply.server_public_key_fingerprints.contains(fp))
            .ok_or(Error::Cdn)?;
        let server_nonce = reply.server_nonce;
        let new_nonce = random()?;
        let pq = u64::from_be_bytes(reply.pq.as_slice().try_into().map_err(|_| Error::Cdn)?);
        let (p, q) = tokio::task::spawn_blocking(move || factors(pq))
            .await
            .map_err(|_| Error::Cdn)??;
        let inner = e::PQInnerData::Dc(t::PQInnerDataDc {
            pq: reply.pq,
            p: p.clone(),
            q: q.clone(),
            nonce,
            server_nonce,
            new_nonce,
            dc: self.dc,
        });
        let request = f::ReqDhParams {
            nonce,
            server_nonce,
            p,
            q,
            public_key_fingerprint: *fingerprint,
            encrypted_data: crypto::rsa::encrypt_hashed(&inner.to_bytes(), key, &random()?),
        };
        let e::ServerDhParams::Ok(dh) = plain.invoke(&request).await? else {
            return Err(Error::Cdn);
        };
        if dh.nonce != nonce || dh.server_nonce != server_nonce {
            return Err(Error::Cdn);
        }
        let (encrypted_data, auth, time_offset) = tokio::task::spawn_blocking(move || {
            exchange(nonce, server_nonce, new_nonce, dh.encrypted_answer)
        })
        .await
        .map_err(|_| Error::Cdn)??;
        let answer = plain
            .invoke(&f::SetClientDhParams {
                nonce,
                server_nonce,
                encrypted_data,
            })
            .await?;
        let e::SetClientDhParamsAnswer::DhGenOk(done) = answer else {
            return Err(Error::Cdn);
        };
        if done.nonce != nonce
            || done.server_nonce != server_nonce
            || done.new_nonce_hash1 != auth.calc_new_nonce_hash(&new_nonce, 1)
        {
            return Err(Error::Cdn);
        }
        drop(plain);
        let salt = std::array::from_fn(|i| new_nonce[i] ^ server_nonce[i]);
        let mtp = Encrypted::build()
            .time_offset(time_offset)
            .first_salt(i64::from_le_bytes(salt))
            .finish(auth.to_bytes());
        let (transport, route) = self.route();
        Sender::connect(transport, mtp, route)
            .await
            .map_err(|_| Error::Disconnected)
    }
}

impl Reader for Connection<'_> {
    async fn get(&mut self, request: GetCdnFile) -> Result<CdnFile> {
        // A timeout drops the in-flight sender. Never reuse an interrupted stream.
        let (sender, result) = if let Some(mut sender) = self.sender.take() {
            let reply = sender.invoke(&request).await.map_err(page_error)?;
            (sender, reply)
        } else {
            let mut sender = self.connect().await?;
            let init = f::InvokeWithLayer {
                layer: tl::LAYER,
                query: f::InitConnection {
                    api_id: self.options.api_id,
                    device_model: self.options.device_model.clone(),
                    system_version: "1".into(),
                    app_version: env!("CARGO_PKG_VERSION").into(),
                    system_lang_code: "en".into(),
                    lang_pack: String::new(),
                    lang_code: "en".into(),
                    proxy: None,
                    params: None,
                    query: request,
                },
            };
            let reply = sender.invoke(&init).await.map_err(page_error)?;
            (sender, reply)
        };
        self.sender = Some(sender);
        Ok(result)
    }
}

// A CDN may discard its auth key mid-download and answer with transport
// status 404. The sender slot is already empty, so the bounded page retry
// reconnects with a new key at the same offset. Other failures stay fatal.
fn page_error(error: InvocationError) -> Error {
    match error {
        InvocationError::Transport(TransportError::BadStatus { status: 404 }) => {
            Error::Disconnected
        }
        error => error.into(),
    }
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut data = [0; N];
    getrandom::fill(&mut data).map_err(|_| Error::Cdn)?;
    Ok(data)
}

// Bound work on the unauthenticated pq response. The stock factorizer
// assumes a semiprime and can panic or loop on adversarial input.
fn factors(n: u64) -> Result<(Vec<u8>, Vec<u8>)> {
    if !(1 << 56..1 << 63).contains(&n) || n.is_multiple_of(2) {
        return Err(Error::Cdn);
    }
    for c in [1, 3, 5] {
        let step = |x: u64| ((x as u128 * x as u128 + c) % n as u128) as u64;
        let (mut x, mut y) = (2, 2);
        for _ in 0..150_000 {
            x = step(x);
            y = step(step(y));
            let (mut a, mut b) = (n, x.abs_diff(y));
            while b != 0 {
                (a, b) = (b, a % b);
            }
            if a == n {
                break;
            }
            if a > 1 {
                let other = n / a;
                let bytes = |v| BigUint::from(v).to_bytes_be();
                return Ok((bytes(a.min(other)), bytes(a.max(other))));
            }
        }
    }
    Err(Error::Cdn)
}

fn exchange(
    nonce: [u8; 16],
    server_nonce: [u8; 16],
    new_nonce: [u8; 32],
    mut answer: Vec<u8>,
) -> Result<(Vec<u8>, crypto::AuthKey, i32)> {
    if !(32..=1024).contains(&answer.len()) || !answer.len().is_multiple_of(16) {
        return Err(Error::Cdn);
    }
    let (key, iv) = crypto::generate_key_data_from_nonce(&server_nonce, &new_nonce);
    crypto::aes::ige_decrypt(&mut answer, &key, &iv);
    let (hash, body) = answer.split_at(20);
    let mut cursor = tl::Cursor::from_slice(body);
    let e::ServerDhInnerData::Data(dh) =
        e::ServerDhInnerData::deserialize(&mut cursor).map_err(|_| Error::Cdn)?;
    if dh.nonce != nonce
        || dh.server_nonce != server_nonce
        || body.len() - cursor.pos() >= 16
        || Sha1::digest(&body[..cursor.pos()])[..] != *hash
        || dh.dh_prime.len() != 256
        || dh.g_a.len() > 256
    {
        return Err(Error::Cdn);
    }
    let prime = BigUint::from_bytes_be(&dh.dh_prime);
    if !crypto::check_dh_prime(&prime, dh.g).map_err(|_| Error::Cdn)? {
        return Err(Error::Cdn);
    }
    let a = BigUint::from_bytes_be(&dh.g_a);
    let secret = BigUint::from_bytes_be(&random::<256>()?);
    let b = BigUint::from(dh.g as u32).modpow(&secret, &prime);
    let margin = BigUint::ONE << 1984;
    let safe = &margin..&(&prime - &margin);
    if !safe.contains(&&a) || !safe.contains(&&b) {
        return Err(Error::Cdn);
    }
    let shared = a.modpow(&secret, &prime).to_bytes_be();
    let mut material = [0; 256];
    material[256 - shared.len()..].copy_from_slice(&shared);
    let data = e::ClientDhInnerData::Data(t::ClientDhInnerData {
        nonce,
        server_nonce,
        retry_id: 0,
        g_b: b.to_bytes_be(),
    })
    .to_bytes();
    let mut encrypted = Sha1::digest(&data).to_vec();
    encrypted.extend(data);
    encrypted.extend_from_slice(
        &random::<16>()?[..encrypted.len().next_multiple_of(16) - encrypted.len()],
    );
    crypto::aes::ige_encrypt(&mut encrypted, &key, &iv);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Cdn)?
        .as_secs();
    let offset = i32::try_from(i64::from(dh.server_time) - now as i64).map_err(|_| Error::Cdn)?;
    Ok((encrypted, crypto::AuthKey::from_bytes(material), offset))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsa::{
        BoxedUint,
        pkcs1::{EncodeRsaPublicKey, LineEnding},
        pkcs8::EncodePublicKey,
    };

    #[tokio::test]
    async fn cdn_connect_and_reconnect_use_padded_proxy_route() {
        let options = Options::new(1)
            .with_proxy(&ta_config::TelegramProxy::MtProxy {
                addr: "proxy.invalid".into(),
                port: 443,
                secret: "aa".repeat(16),
            })
            .unwrap();
        let address = "192.0.2.1:443".parse().unwrap();
        let connection = Connection {
            options: &options,
            address,
            dc: 6,
            keys: vec![],
            sender: None,
            bridge: options
                .bridge(move |target| (target == address).then_some(6))
                .await
                .unwrap(),
        };
        for _ in 0..2 {
            let (mut framing, route) = connection.route();
            let ServerAddr::Proxied {
                address: target,
                proxy,
            } = route
            else {
                panic!("direct route")
            };
            assert_eq!(target, address);
            assert!(proxy.starts_with("socks5://ta:") && proxy.contains("@127.0.0.1:"));
            assert!(!proxy.contains("proxy.invalid"));
            let mut frame = grammers_mtproto::DequeBuffer::with_capacity(64, 4);
            frame.extend_back(&[1; 40]);
            framing.pack(&mut frame);
            assert_eq!(framing.unpack(frame.as_mut()).unwrap().data_range, 4..44);
        }
    }

    #[test]
    fn telegram_public_key_matches_the_wire_fingerprint_and_rsa_pad() {
        // Public server key selected in https://core.telegram.org/mtproto/samples-auth_key
        // (fingerprint bytes 85 FD 64 DE 85 1D 9D D0). This is test data, not a trust root.
        const PEM: &str = "-----BEGIN RSA PUBLIC KEY-----
MIIBCgKCAQEA6LszBcC1LGzyr992NzE0ieY+BSaOW622Aa9Bd4ZHLl+TuFQ4lo4g
5nKaMBwK/BIb9xUfg0Q29/2mgIR6Zr9krM7HjuIcCzFvDtr+L0GQjae9H0pRB2OO
62cECs5HKhT5DZ98K33vmWiLowc621dQuwKWSQKjWf50XYFw42h21P2KXUGyp2y/
+aEyZ+uVgLLQbRA1dEjSDZ2iGRy12Mk5gpYc397aYp438fsJoHIgJ2lgMv5h7WY9
t6N/byY9Nw9p21Og3AoXSL2q/2IJ1WRUhebgAdGVMlV1fkuOQoEzR7EdpqtQD9Cs
5+bfo3Nhmcyvk5ftB0WkJ9z6bNZ7yxrP8wIDAQAB
-----END RSA PUBLIC KEY-----";
        let key = PublicKey::from_pkcs1_pem(PEM).unwrap();
        let spki = key.to_public_key_pem(LineEnding::LF).unwrap();
        for pem in [PEM, &spki] {
            let (fingerprint, public) = public_key(pem).unwrap();
            assert_eq!(
                fingerprint.to_le_bytes(),
                [0x85, 0xfd, 0x64, 0xde, 0x85, 0x1d, 0x9d, 0xd0]
            );
            let inner = e::PQInnerData::Dc(t::PQInnerDataDc {
                pq: 3_358_800_871_349_344_843u64.to_be_bytes().to_vec(),
                p: 1_786_331_737u32.to_be_bytes().to_vec(),
                q: 1_880_278_339u32.to_be_bytes().to_vec(),
                nonce: [1; 16],
                server_nonce: [2; 16],
                new_nonce: [3; 32],
                dc: 2,
            });
            // Independent RSA_PAD vector using AES-IGE and Python pow with
            // synthetic nonces and fixed padding. Catches a wrong radix or byte order.
            let ciphertext = crypto::rsa::encrypt_hashed(&inner.to_bytes(), &public, &[0x42; 224]);
            assert_eq!(ciphertext.len(), 256);
            assert_eq!(
                sha2::Sha256::digest(ciphertext).as_slice(),
                &[
                    0x5c, 0xa5, 0x65, 0x9c, 0x9f, 0xa, 0xf2, 0x7d, 0xf7, 0x1, 0x0, 0x49, 0xf5,
                    0x9c, 0x9b, 0xe1, 0x56, 0x8e, 0xd2, 0xf8, 0xc, 0x95, 0xf8, 0xc4, 0xb, 0x78,
                    0x47, 0xaa, 0xe1, 0xc7, 0x49, 0xff
                ]
            );
        }
    }

    #[test]
    fn require_unambiguous_cdn_routes_and_synthetic_rsa_fingerprint() {
        let route = |cdn| {
            e::DcOption::Option(t::DcOption {
                cdn,
                ipv6: false,
                media_only: false,
                tcpo_only: false,
                r#static: false,
                this_port_only: false,
                id: 6,
                ip_address: "192.0.2.1".into(),
                port: 443,
                secret: None,
            })
        };
        assert!(address(&[route(true), route(false)], 6).is_err());
        assert!(address(&[route(true)], 7).is_err());
        assert_eq!(address(&[route(true)], 6).unwrap().port(), 443);
        assert!(public_key("invalid").is_none());
        // A 2047-bit modulus occupies the same number of octets and limbs.
        let mut short = [0xab; 256];
        short[0] = 0x7f;
        let short = PublicKey::new(
            BoxedUint::from_be_slice(&short, 2048).unwrap(),
            BoxedUint::from(65537u32),
        )
        .unwrap();
        assert!(public_key(&short.to_pkcs1_pem(LineEnding::LF).unwrap()).is_none());
        let n = BoxedUint::from_be_slice(&[0xab; 256], 2048).unwrap();
        let key = PublicKey::new(n, BoxedUint::from(65537u32)).unwrap();
        let pem = key.to_pkcs1_pem(LineEnding::LF).unwrap();
        let (fp, _) = public_key(&pem).unwrap();
        assert_eq!(fp, 2_265_901_369_017_291_202);
    }

    #[test]
    fn only_a_discarded_cdn_key_becomes_a_retryable_disconnect() {
        let status = |status| InvocationError::Transport(TransportError::BadStatus { status });
        assert!(matches!(page_error(status(404)), Error::Disconnected));
        for other in [403, 429, 444] {
            assert!(matches!(page_error(status(other)), Error::Protocol));
        }
        assert!(matches!(
            page_error(InvocationError::Transport(TransportError::BadLen {
                got: 3
            })),
            Error::Protocol
        ));
        let rpc = InvocationError::Rpc(
            t::RpcError {
                error_code: 400,
                error_message: "FILE_TOKEN_INVALID".into(),
            }
            .into(),
        );
        assert!(matches!(page_error(rpc), Error::Rpc { code: 400, .. }));
    }

    #[test]
    fn bounded_pq_and_invalid_encrypted_response() {
        let p = 1_000_000_007_u64;
        let q = 1_000_000_009_u64;
        let (a, b) = factors(p * q).unwrap();
        assert_eq!(a, BigUint::from(p).to_bytes_be());
        assert_eq!(b, BigUint::from(q).to_bytes_be());
        assert!(factors(0).is_err());
        assert!(exchange([0; 16], [1; 16], [2; 32], vec![0; 32]).is_err());
    }

    #[test]
    fn synthetic_dh_peer_derives_the_same_secret() {
        // RFC 3526 group 14 is a public mathematical parameter.
        let prime = BigUint::parse_bytes(
            concat!(
                "ffffffffffffffffc90fdaa22168c234c4c6628b80dc1cd129024e088a67cc74",
                "020bbea63b139b22514a08798e3404ddef9519b3cd3a431b302b0a6df25f1437",
                "4fe1356d6d51c245e485b576625e7ec6f44c42e9a637ed6b0bff5cb6f406b7ed",
                "ee386bfb5a899fa5ae9f24117c4b1fe649286651ece45b3dc2007cb8a163bf05",
                "98da48361c55d39a69163fa8fd24cf5f83655d23dca3ad961c62f356208552bb",
                "9ed529077096966d670c354e4abc9804f1746c08ca18217c32905e462e36ce3b",
                "e39e772c180e86039b2783a2ec07a28fb5c55df06f4c52c9de2bcbf695581718",
                "3995497cea956ae515d2261898fa051015728e5a8aacaa68ffffffffffffffff",
            )
            .as_bytes(),
            16,
        )
        .unwrap();
        let nonce = [1; 16];
        let server_nonce = [2; 16];
        let new_nonce = [3; 32];
        let exponent = BigUint::from_bytes_be(&[4; 256]);
        let public = BigUint::from(2_u32).modpow(&exponent, &prime);
        let inner = e::ServerDhInnerData::Data(t::ServerDhInnerData {
            nonce,
            server_nonce,
            g: 2,
            dh_prime: prime.to_bytes_be(),
            g_a: public.to_bytes_be(),
            server_time: 0,
        })
        .to_bytes();
        let mut reply = Sha1::digest(&inner).to_vec();
        reply.extend(inner);
        reply.resize(reply.len().next_multiple_of(16), 0);
        let (key, iv) = crypto::generate_key_data_from_nonce(&server_nonce, &new_nonce);
        crypto::aes::ige_encrypt(&mut reply, &key, &iv);
        let (mut encrypted, auth, _) = exchange(nonce, server_nonce, new_nonce, reply).unwrap();
        crypto::aes::ige_decrypt(&mut encrypted, &key, &iv);
        let e::ClientDhInnerData::Data(client) =
            e::ClientDhInnerData::from_bytes(&encrypted[20..]).unwrap();
        assert_eq!((client.nonce, client.server_nonce), (nonce, server_nonce));
        let peer = BigUint::from_bytes_be(&client.g_b).modpow(&exponent, &prime);
        assert!(BigUint::from_bytes_be(&auth.to_bytes()) == peer);
    }
}
