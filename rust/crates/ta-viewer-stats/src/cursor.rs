//! Python-compatible, authenticated positions. A cursor only supplies a sort
//! boundary. Every request independently applies the current visibility rules.
use crate::{Error, INTERNAL, Result, Shared, parse_date};
use axum::http::StatusCode;
use base64::{
    Engine,
    engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD},
};
use chrono::NaiveDateTime;
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;

const AAD: &[u8] = b"telegram-archive/changes-cursor/v1";
const INVALID: Error = Error::new(
    StatusCode::BAD_REQUEST,
    "Invalid cursor. Pass next_cursor back as it came.",
);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Kind {
    Deleted,
    Edited,
    Transcript,
    Reaction,
}

impl Kind {
    pub fn width(self) -> usize {
        match self {
            Self::Deleted | Self::Transcript => 3,
            Self::Edited | Self::Reaction => 1,
        }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Position {
    pub date: NaiveDateTime,
    pub kind: Reverse<Kind>,
    pub keys: [i64; 3],
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    SystemRandom::new().fill(&mut bytes).map_err(|_| INTERNAL)?;
    Ok(bytes)
}

pub(crate) async fn key(state: &Shared) -> Result<&LessSafeKey> {
    state.cursor_key.get_or_try_init(|| async {
        let read = || async {
            with_pool!(&state.db, |pool| sqlx::query_scalar::<_, String>(
                "SELECT value FROM metadata WHERE key='changes_cursor_key'"
            ).fetch_optional(pool).await)
        };
        let stored = match read().await? {
            Some(text) => text,
            None => {
                let fresh = URL_SAFE.encode(random::<32>()?);
                with_pool!(&state.db, |pool| sqlx::query(
                    "INSERT INTO metadata (key,value) VALUES ('changes_cursor_key',$1) ON CONFLICT (key) DO NOTHING"
                ).bind(fresh).execute(pool).await.map(|_| ()))?;
                read().await?.ok_or(INTERNAL)?
            }
        };
        let bytes = URL_SAFE.decode(stored).map_err(|_| INTERNAL)?;
        Ok(LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &bytes).map_err(|_| INTERNAL)?))
    }).await
}

impl Position {
    pub fn seal(&self, key: &LessSafeKey) -> Result<String> {
        let kind = self.kind.0;
        // Python json.dumps inserts one space after each comma. Preserve
        // the encoded length as well as the authenticated tuple.
        let date = self.date.format("%FT%T%.6f");
        let label = serde_json::to_string(&kind).map_err(|_| INTERNAL)?;
        let values = self.keys[..kind.width()]
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        let mut payload = format!(r#"["{date}", {label}, [{values}]]"#).into_bytes();
        let nonce = random::<12>()?;
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(AAD),
            &mut payload,
        )
        .map_err(|_| INTERNAL)?;
        Ok(URL_SAFE_NO_PAD.encode([nonce.as_slice(), &payload].concat()))
    }

    pub fn open(key: &LessSafeKey, token: &str) -> Result<Self> {
        let mut bytes = URL_SAFE_NO_PAD
            .decode(token.trim_end_matches('='))
            .map_err(|_| INVALID)?;
        let (nonce, payload) = bytes.split_at_mut_checked(12).ok_or(INVALID)?;
        let raw = key
            .open_in_place(
                Nonce::try_assume_unique_for_key(nonce).map_err(|_| INVALID)?,
                Aad::from(AAD),
                payload,
            )
            .map_err(|_| INVALID)?;
        let (date, kind, values): (String, Kind, Vec<i64>) =
            serde_json::from_slice(raw).map_err(|_| INVALID)?;
        if values.len() != kind.width() {
            return Err(INVALID);
        }
        let mut keys = [0; 3];
        keys[..kind.width()].copy_from_slice(&values);
        Ok(Self {
            date: ta_db::parse_iso(&date).ok_or(INVALID)?,
            kind: Reverse(kind),
            keys,
        })
    }
}
