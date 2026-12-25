//! VAPID (RFC 8292) and the single-record aes128gcm encoding (RFC 8291).
use crate::App;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use hkdf::Hkdf;
use p256::{
    PublicKey, SecretKey,
    ecdh::EphemeralSecret,
    ecdsa::{Signature, SigningKey, signature::Signer},
    elliptic_curve::{Generate, sec1::ToSec1Point},
    pkcs8::{DecodePrivateKey, EncodePrivateKey, LineEnding},
};
use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use serde_json::json;
use sha2::Sha256;
use ta_db::{Database, viewer_log::PUSH};

pub struct Keys {
    private: SigningKey,
    pub public: String,
}

fn decode(encoded: &str) -> Option<Vec<u8>> {
    B64.decode(encoded.trim_end_matches('=')).ok()
}

impl Keys {
    fn from_secret(key: SecretKey) -> Self {
        let public = B64.encode(key.public_key().to_sec1_point(false));
        Self {
            private: key.into(),
            public,
        }
    }

    // Every private-key form 9.x accepts: PEM (PKCS#8 or SEC1), or base64 of
    // the raw scalar, PKCS#8 DER or SEC1 DER. As in 9.x, a key is PEM when
    // "-----BEGIN" occurs anywhere in it, and text around a stored key, such
    // as a leading newline, is ignored.
    fn secret(private: &str) -> Option<SecretKey> {
        let private = private.trim();
        if let Some(start) = private.find("-----BEGIN") {
            let pem = &private[start..];
            SecretKey::from_pkcs8_pem(pem)
                .or_else(|_| SecretKey::from_sec1_pem(pem))
                .ok()
        } else {
            let raw = decode(private)?;
            SecretKey::from_slice(&raw)
                .or_else(|_| SecretKey::from_pkcs8_der(&raw))
                .or_else(|_| SecretKey::from_sec1_der(&raw))
                .ok()
        }
    }

    pub fn parse(private: &str, public: &str) -> Option<Self> {
        let keys = Self::from_secret(Self::secret(private)?);
        (public.trim_end_matches('=') == keys.public).then_some(keys)
    }

    // A database error is transient and returns Err, so the caller retries.
    // Keys that fail to parse are a stable outcome and return Ok(None).
    async fn load(app: &App) -> sqlx::Result<Option<Self>> {
        if let Some((secret, public)) = &app.settings.keys {
            PUSH.info("Using VAPID keys from environment variables");
            return Ok(Self::parse(secret, public));
        }
        let pair = query!(&app.db, fetch_optional, (String,String),
            "SELECT a.value,b.value FROM metadata a CROSS JOIN metadata b
             WHERE a.key='vapid_private_key' AND b.key='vapid_public_key' AND a.value IS NOT NULL AND b.value IS NOT NULL")?;
        const STORED: &str = "Loaded VAPID keys from database";
        if let Some((secret, public)) = pair {
            PUSH.info(STORED);
            return Ok(Self::parse(&secret, &public));
        }
        let key = SecretKey::generate();
        let Ok(pem) = key.to_pkcs8_pem(LineEnding::LF) else {
            return Ok(None);
        };
        // Serialize first initialization on the private key. Concurrent routers
        // derive the same public key from the winning row.
        macro_rules! initialize {
            ($pool:expr) => {{
                let mut tx = $pool.begin().await?;
                let private: String = sqlx::query_scalar(
                    "INSERT INTO metadata (key,value) VALUES ('vapid_private_key',$1)
                     ON CONFLICT(key) DO UPDATE SET value=COALESCE(metadata.value,excluded.value) RETURNING value")
                    .bind(pem.as_str()).fetch_one(&mut *tx).await?;
                let Some(secret) = Self::secret(&private) else {
                    return Ok(None);
                };
                let keys = Self::from_secret(secret);
                sqlx::query("INSERT INTO metadata (key,value) VALUES ('vapid_public_key',$1)
                             ON CONFLICT(key) DO UPDATE SET value=excluded.value")
                    .bind(&keys.public).execute(&mut *tx).await?;
                tx.commit().await?;
                // Another viewer, or an older one, can have stored its key.
                PUSH.info(if private == pem.as_str() {
                    "Generated and stored new VAPID keys"
                } else {
                    STORED
                });
                keys
            }};
        }
        Ok(Some(match &app.db {
            Database::Sqlite(pool) => initialize!(pool),
            Database::Postgres(pool) => initialize!(pool),
        }))
    }

    pub fn authorization(&self, audience: &str, contact: &str) -> String {
        let header = B64.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = B64.encode(
            json!({"sub":contact,"aud":audience,"exp":ta_clock::now().timestamp()+43200})
                .to_string(),
        );
        let token = format!("{header}.{claims}");
        let signature: Signature = self.private.sign(token.as_bytes());
        format!(
            "vapid t={token}.{}, k={}",
            B64.encode(signature.to_bytes()),
            self.public
        )
    }
}

impl App {
    pub async fn try_keys(&self) -> sqlx::Result<Option<&Keys>> {
        if self.settings.mode != "full" {
            return Ok(None);
        }
        // Cache a loaded or rejected key, never a database failure.
        Ok(self
            .signing
            .get_or_try_init(async || {
                let keys = Keys::load(self).await?;
                if keys.is_none() {
                    PUSH.error(
                        "Failed to initialize VAPID: the private key is not readable or does not belong to the public key",
                    );
                }
                Ok::<_, sqlx::Error>(keys)
            })
            .await?
            .as_ref())
    }

    pub async fn keys(&self) -> Option<&Keys> {
        match self.try_keys().await {
            Ok(keys) => keys,
            Err(err) => {
                PUSH.error(format_args!(
                    "viewer push keys unavailable: {}",
                    ta_db::describe_sqlx_error(&err)
                ));
                None
            }
        }
    }
}

/// The browser keys `encrypt` can use: `p256dh` an uncompressed P-256 point
/// (65 octets) and `auth` 16 octets, both base64url as the browser sends them.
pub fn valid_keys(p256dh: &str, auth: &str) -> bool {
    let (Some(client), Some(auth)) = (decode(p256dh), decode(auth)) else {
        return false;
    };
    client.len() == 65
        && client[0] == 4
        && auth.len() == 16
        && PublicKey::from_sec1_bytes(&client).is_ok()
}

pub fn encrypt(p256dh: &str, auth: &str, data: &[u8]) -> Option<Vec<u8>> {
    // 86 octets of record header, one delimiter and a 16-octet GCM tag.
    if data.len() > 3993 {
        return None;
    }
    let client = decode(p256dh)?;
    let auth = decode(auth)?;
    if client.len() != 65 || auth.len() != 16 {
        return None;
    }
    let peer = PublicKey::from_sec1_bytes(&client).ok()?;
    let ephemeral = EphemeralSecret::generate();
    let server = ephemeral.public_key().to_sec1_point(false);
    let secret = ephemeral.diffie_hellman(&peer);
    let mut ikm = [0; 32];
    Hkdf::<Sha256>::new(Some(&auth), secret.raw_secret_bytes())
        .expand_multi_info(&[b"WebPush: info\0", &client, server.as_bytes()], &mut ikm)
        .ok()?;
    let salt = <[u8; 16]>::generate();
    let hkdf = Hkdf::<Sha256>::new(Some(&salt), &ikm);
    let mut cek = [0; 16];
    let mut nonce = [0; 12];
    hkdf.expand(b"Content-Encoding: aes128gcm\0", &mut cek)
        .ok()?;
    hkdf.expand(b"Content-Encoding: nonce\0", &mut nonce).ok()?;
    let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &cek).ok()?);
    let mut record = data.to_vec();
    record.push(2);
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::empty(),
        &mut record,
    )
    .ok()?;
    Some(
        [
            &salt[..],
            &4096u32.to_be_bytes(),
            &[65],
            server.as_bytes(),
            &record,
        ]
        .concat(),
    )
}
