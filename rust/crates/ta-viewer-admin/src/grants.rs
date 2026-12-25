use std::{collections::BTreeSet, num::NonZeroU32};

use ring::{
    pbkdf2,
    rand::{SecureRandom, SystemRandom},
};
use serde_json::Value;
use ta_scope::ChatScope;

use crate::{Result, bad, internal, object};

pub fn payload(body: &[u8]) -> Result<Value> {
    let data = object(body)?;
    if data.get("allowed_chat_ids").is_some() {
        return Err(bad(
            "allowed_chat_ids is no longer accepted; send allowed_chat_refs",
        ));
    }
    Ok(data)
}

pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub fn flag(v: &Value) -> i32 {
    i32::from(truthy(v))
}

pub fn accounts(value: &Value) -> Result<Option<String>> {
    if value.is_null() {
        return Ok(None);
    }
    let invalid = || bad("Invalid account id format");
    let ids = value
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|v| match v {
            Value::String(s) => s.trim().parse::<i64>().ok(),
            Value::Bool(b) => Some(i64::from(*b)),
            Value::Number(n) if n.is_f64() => n
                .as_f64()
                .filter(|f| *f >= i64::MIN as f64 && *f < -(i64::MIN as f64))
                .map(|f| f as i64),
            _ => v.as_i64(),
        })
        .collect::<Option<BTreeSet<_>>>()
        .ok_or_else(invalid)?;
    Ok(Some(serde_json::to_string(&ids).map_err(|_| internal())?))
}

pub fn refs(value: &Value) -> Result<Option<String>> {
    if value.is_null() {
        return Ok(None);
    }
    let invalid = || bad("Invalid chat ref format");
    let refs = value
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|v| v.as_str().filter(|s| (1..=64).contains(&s.chars().count())))
        .collect::<Option<BTreeSet<_>>>()
        .ok_or_else(invalid)?;
    Ok(Some(serde_json::to_string(&refs).map_err(|_| internal())?))
}

// Render each column independently. Unreadable stored grants deny all.
pub fn read(accounts: &Option<String>, refs: &Option<String>) -> ChatScope {
    ChatScope::from_columns([], accounts.as_deref(), refs.as_deref(), false)
}

pub fn random_bytes() -> Result<[u8; 32]> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| internal())?;
    Ok(bytes)
}

pub async fn hash(value: String, token: bool) -> Result<(String, String)> {
    let bytes = random_bytes()?;
    let salt = hex::encode(bytes);
    tokio::task::spawn_blocking(move || {
        // Python feeds the hex text to PBKDF2 for passwords and the decoded
        // bytes for shares. Both store the salt as hex.
        let mut digest = [0; 32];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            NonZeroU32::new(600_000).unwrap(),
            if token { &bytes } else { salt.as_bytes() },
            value.as_bytes(),
            &mut digest,
        );
        (hex::encode(digest), salt)
    })
    .await
    .map_err(|_| internal())
}
