//! Grammers 0.12 takes a SOCKS URL and a transport factory without a DC
//! argument. A private, authenticated loopback adapter receives the requested
//! socket address from grammers. It uses that address only to identify the DC.
//! Only the configured endpoint is dialled. SOCKS5 settings whose
//! user information cannot round-trip through grammers use the same
//! private adapter with a standard SOCKS5 client and unchanged framing.
//!
//! https://core.telegram.org/mtproto/mtproto-transports#transport-obfuscation
use crate::Error;
use ctr::cipher::{KeyIvInit, StreamCipher};
use grammers_mtproto::{
    DequeBuffer,
    transport::{Error as TransportError, Transport, UnpackedOffset},
};
use sha2::{Digest, Sha256};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use zeroize::Zeroizing;

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub(crate) struct Endpoint {
    host: String,
    port: u16,
    secret: Zeroizing<[u8; 16]>,
}

impl Endpoint {
    pub(crate) fn new(addr: &str, port: u16, secret: &str) -> crate::Result<Self> {
        let invalid = || Error::Invalid("MTProxy");
        let host = match addr.parse::<IpAddr>() {
            Ok(ip) => ip.to_string(),
            Err(_) => match url::Host::parse_opaque(addr).map_err(|_| invalid())? {
                url::Host::Ipv6(ip) => ip.to_string(),
                url::Host::Domain(name) if !name.is_empty() && !name.contains('%') => name,
                _ => return Err(invalid()),
            },
        };
        // ta-config has already removed exactly one optional dd prefix.
        if port == 0 || secret.len() != 32 || !secret.is_ascii() {
            return Err(invalid());
        }
        let mut bytes = Zeroizing::new([0; 16]);
        for (i, byte) in bytes.iter_mut().enumerate() {
            let pair = &secret[i * 2..i * 2 + 2];
            if !pair.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid());
            }
            *byte = u8::from_str_radix(pair, 16).map_err(|_| invalid())?;
        }
        Ok(Self {
            host,
            port,
            secret: bytes,
        })
    }
}

#[derive(Clone)]
pub(crate) struct Socks {
    pub host: String,
    pub port: u16,
    pub user: Zeroizing<String>,
    pub password: Zeroizing<String>,
}

pub(crate) enum Route {
    Mt(Endpoint),
    Socks(Socks),
}

pub(crate) struct Bridge {
    pub(crate) padded: bool,
    pub(crate) url: String,
    task: JoinHandle<()>,
    failure: Failure,
}

impl Bridge {
    /// Stop the accept loop and wait until it has ended, so no stream it ran
    /// still holds the store.
    pub(crate) async fn stop(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // Dropping the accept loop's JoinSet also cancels all its streams.
        self.task.abort();
    }
}

/// Why the last failed connection to the proxy was not made. grammers only sees
/// its loopback connection close.
type Failure = Arc<std::sync::Mutex<Option<String>>>;

type Resolve = dyn Fn(SocketAddr) -> Option<i32> + Send + Sync;

struct Adapter {
    endpoint: Route,
    password: String,
    resolve: Box<Resolve>,
    failure: Failure,
}

impl Bridge {
    pub(crate) async fn start(
        endpoint: Route,
        resolve: impl Fn(SocketAddr) -> Option<i32> + Send + Sync + 'static,
    ) -> crate::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|_| Error::Disconnected)?;
        let addr = listener.local_addr().map_err(|_| Error::Disconnected)?;
        let mut token = [0; 16];
        getrandom::fill(&mut token).map_err(|_| Error::Disconnected)?;
        let password = format!("{:032x}", u128::from_be_bytes(token));
        let url = format!("socks5://ta:{password}@{addr}");
        let padded = matches!(endpoint, Route::Mt(_));
        let failure = Failure::default();
        let adapter = Arc::new(Adapter {
            endpoint,
            password,
            resolve: Box::new(resolve),
            failure: failure.clone(),
        });
        let task = tokio::spawn(async move {
            let mut streams = JoinSet::new();
            loop {
                tokio::select! {
                    result = listener.accept(), if streams.len() < 32 => {
                        let Ok((socket, _)) = result else { break };
                        let adapter = adapter.clone();
                        streams.spawn(async move { let _ = adapter.serve(socket).await; });
                    }
                    _ = streams.join_next(), if !streams.is_empty() => {}
                }
            }
        });
        Ok(Self {
            url,
            task,
            failure,
            padded,
        })
    }

    pub(crate) fn failure(&self) -> Option<String> {
        self.failure.lock().ok()?.clone()
    }
}

const INVALID: io::ErrorKind = io::ErrorKind::InvalidData;

impl Adapter {
    // Only the SOCKS5 password/CONNECT subset emitted by grammers. Never
    // accept an anonymous client, hostname target or arbitrary destination.
    async fn negotiate(&self, local: &mut TcpStream) -> io::Result<(i16, SocketAddr)> {
        let mut header = [0; 4];
        local.read_exact(&mut header).await?;
        if header != [5, 2, 0, 2] {
            return Err(INVALID.into());
        }
        local.write_all(&[5, 2]).await?;
        let mut auth = [0; 37];
        local.read_exact(&mut auth).await?;
        if auth[..5] != [1, 2, b't', b'a', 32] || &auth[5..] != self.password.as_bytes() {
            return Err(INVALID.into());
        }
        local.write_all(&[1, 0]).await?;
        local.read_exact(&mut header).await?;
        let ip = match header {
            [5, 1, 0, 1] => IpAddr::from(local.read_u32().await?.to_be_bytes()),
            [5, 1, 0, 4] => IpAddr::from(local.read_u128().await?.to_be_bytes()),
            _ => return Err(INVALID.into()),
        };
        let target = SocketAddr::new(ip, local.read_u16().await?);
        // The account pool selects regular endpoints, never media-only
        // endpoints. CDN IDs, too, use the positive production DC encoding.
        (self.resolve)(target)
            .and_then(|dc| i16::try_from(dc).ok())
            .filter(|&dc| dc > 0 && target.port() != 0 && !ip.is_unspecified())
            .map(|dc| (dc, target))
            .ok_or_else(|| INVALID.into())
    }

    async fn serve(&self, mut local: TcpStream) -> io::Result<()> {
        let text = |e: io::Error| crate::io_text(&e);
        let connected = timeout(Duration::from_secs(15), async {
            let (dc, target) = self.negotiate(&mut local).await.map_err(text)?;
            let connection = match &self.endpoint {
                Route::Mt(endpoint) => {
                    let (header, send, receive) = initialize(dc, &endpoint.secret).map_err(text)?;
                    let mut remote = TcpStream::connect((endpoint.host.as_str(), endpoint.port))
                        .await
                        .map_err(|e| crate::proxy_text(&e))?;
                    remote.write_all(&header).await.map_err(text)?;
                    (remote, Some((send, receive)))
                }
                Route::Socks(endpoint) => {
                    let remote = tokio_socks::tcp::Socks5Stream::connect_with_password(
                        (endpoint.host.as_str(), endpoint.port),
                        target,
                        &endpoint.user,
                        &endpoint.password,
                    )
                    .await
                    .map_err(|e| crate::socks_text(&e))?;
                    (remote.into_inner(), None)
                }
            };
            let connected = local.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await;
            connected.map_err(text).map(|()| connection)
        })
        .await
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.to_string()));
        let (mut remote, ciphers) = match connected {
            Ok(connection) => connection,
            Err(cause) => {
                // Every failure is recorded, and the loopback connection is
                // still open: grammers never reads the cause of an earlier one.
                if let Ok(mut failure) = self.failure.lock() {
                    *failure = Some(cause);
                }
                return Err(INVALID.into());
            }
        };
        let Some((send, receive)) = ciphers else {
            tokio::io::copy_bidirectional(&mut local, &mut remote).await?;
            return Ok(());
        };
        let (local_in, local_out) = local.split();
        let (remote_in, remote_out) = remote.split();
        tokio::select! {
            result = forward(local_in, remote_out, send) => result,
            result = forward(remote_in, local_out, receive) => result,
        }
    }
}

type Cipher = ctr::Ctr128BE<aes::Aes256>;

async fn forward(
    mut input: tokio::net::tcp::ReadHalf<'_>,
    mut output: tokio::net::tcp::WriteHalf<'_>,
    mut cipher: Cipher,
) -> io::Result<()> {
    let mut bytes = vec![0; 16 * 1024];
    loop {
        let n = input.read(&mut bytes).await?;
        if n == 0 {
            return Ok(());
        }
        cipher
            .try_apply_keystream(&mut bytes[..n])
            .map_err(|_| INVALID)?;
        output.write_all(&bytes[..n]).await?;
    }
}

fn initialize(dc: i16, secret: &[u8; 16]) -> io::Result<([u8; 64], Cipher, Cipher)> {
    let mut seed = [0; 64];
    loop {
        getrandom::fill(&mut seed).map_err(|_| INVALID)?;
        if seed[0] != 0xef
            && seed[4..8] != [0; 4]
            && !matches!(
                &seed[..4],
                b"HEAD"
                    | b"POST"
                    | b"GET "
                    | b"OPTI"
                    | b"\x16\x03\x01\x02"
                    | b"\xdd\xdd\xdd\xdd"
                    | b"\xee\xee\xee\xee"
            )
        {
            break;
        }
    }
    handshake(seed, dc, secret)
}

fn handshake(
    mut seed: [u8; 64],
    dc: i16,
    secret: &[u8; 16],
) -> io::Result<([u8; 64], Cipher, Cipher)> {
    let cipher = |bytes: &[u8]| {
        let key = Sha256::new()
            .chain_update(&bytes[8..40])
            .chain_update(secret)
            .finalize();
        Cipher::new_from_slices(&key, &bytes[40..56]).map_err(|_| INVALID)
    };
    let mut send = cipher(&seed)?;
    let mut reversed = seed;
    reversed.reverse();
    let receive = cipher(&reversed)?;
    seed[56..60].fill(0xdd);
    seed[60..62].copy_from_slice(&dc.to_le_bytes());
    // Advance the outbound stream by the entire header. Only the last
    // eight bytes are transmitted encrypted. Inbound starts at byte zero.
    let mut wire = seed;
    send.try_apply_keystream(&mut seed).map_err(|_| INVALID)?;
    wire[56..].copy_from_slice(&seed[56..]);
    Ok((wire, send, receive))
}

/// The transport identifier is already inside the MTProxy header.
pub(crate) struct Padded;

impl Transport for Padded {
    fn pack(&mut self, buffer: &mut DequeBuffer<u8>) {
        let mut random = [0; 16];
        // A zero-length pad is valid. Transport::pack has no error channel.
        if getrandom::fill(&mut random).is_ok() {
            buffer.extend_back(&random[1..][..usize::from(random[0] & 15)]);
        }
        buffer.extend_front(&(buffer.len() as u32).to_le_bytes());
    }

    fn unpack(&mut self, buffer: &mut [u8]) -> Result<UnpackedOffset, TransportError> {
        use TransportError::{BadLen, BadStatus, MissingBytes};
        let Some(header) = buffer.first_chunk::<4>() else {
            return Err(MissingBytes);
        };
        let got = i32::from_le_bytes(*header);
        if !(4..=1_048_576).contains(&got) {
            return Err(BadLen { got });
        }
        let next_offset = 4 + got as usize;
        let data = buffer.get(4..next_offset).ok_or(MissingBytes)?;
        if data.len() < 20 {
            let code = i32::from_le_bytes(data[..4].try_into().unwrap());
            return Err(if code < -1 {
                BadStatus {
                    status: code.unsigned_abs(),
                }
            } else {
                BadLen { got }
            });
        }
        // An unencrypted envelope includes the message size. Encrypted
        // envelopes start with 8+16 bytes, followed by whole AES blocks.
        let len = if data[..8] == [0; 8] {
            let body = u32::from_le_bytes(data[16..20].try_into().unwrap());
            if body == 0 || !body.is_multiple_of(4) || body > got as u32 {
                return Err(BadLen { got });
            }
            20 + body as usize
        } else {
            if data.len() < 40 {
                return Err(BadLen { got });
            }
            24 + (data.len() - 24) / 16 * 16
        };
        if len > data.len() || data.len() - len > 15 {
            return Err(BadLen { got });
        }
        Ok(UnpackedOffset {
            data_range: 4..4 + len,
            next_offset,
        })
    }
}
