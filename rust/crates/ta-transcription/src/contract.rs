use crate::{Provider, languages};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fmt::Write};
use thiserror::Error;

pub const TRANSCRIBABLE_TYPES: [&str; 5] = ["voice", "video_note", "audio", "video", "document"];
pub fn is_transcribable(kind: &str, mime: Option<&str>) -> bool {
    TRANSCRIBABLE_TYPES.contains(&kind)
        && (kind != "document"
            || mime.is_some_and(|s| {
                let s = s.to_ascii_lowercase();
                s.starts_with("audio/") || s.starts_with("video/")
            }))
}

pub fn language_tag(value: &str) -> Option<String> {
    if let Some(code) = languages::whisper(&value.trim().to_lowercase()) {
        return Some(code.into());
    }
    let mut parts = value.split('-');
    let primary = parts.next()?;
    if value.len() > 16
        || !(2..=3).contains(&primary.len())
        || !primary.bytes().all(|b| b.is_ascii_alphabetic())
        || !parts
            .all(|p| (1..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return None;
    }
    let code = languages::short_code(&primary.to_ascii_lowercase()).unwrap_or(primary);
    Some(format!("{code}{}", &value[primary.len()..]))
}

pub fn real_speaker_label(label: &str) -> Option<&str> {
    let s = label.trim();
    (!s.is_empty()
        && !s.contains('?')
        && !matches!(s.to_ascii_lowercase().as_str(), "unknown" | "none" | "null"))
    .then_some(s)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Word {
    pub w: Option<String>,
    pub s: Option<f64>,
    pub e: Option<f64>,
    pub c: Option<f64>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Segment {
    pub s: Option<f64>,
    pub e: Option<f64>,
    pub text: String,
    pub speaker: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Transcript {
    pub text: String,
    pub language: Option<String>,
    pub language_confidence: Option<f64>,
    pub duration_s: Option<f64>,
    pub confidence: Option<f64>,
    pub words: Vec<Word>,
    pub segments: Vec<Segment>,
    pub models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum Outcome {
    Done {
        source: Provider,
        engine_name: String,
        engine_version: Option<String>,
        #[serde(flatten)]
        transcript: Transcript,
    },
    Failed {
        source: Provider,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        engine_version: Option<String>,
        error: String,
    },
}

pub(crate) fn objects(value: &Value) -> impl Iterator<Item = &Value> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| v.is_object())
}
pub(crate) fn string(v: &Value) -> Option<String> {
    v.as_str().map(str::to_owned)
}
pub(crate) fn safe_code(v: &Value) -> Option<&str> {
    let code = v.as_str().or_else(|| v["code"].as_str())?;
    (code.len() <= 64
        && code.as_bytes().first()?.is_ascii_lowercase()
        && code
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
    .then_some(code)
}

fn cursor(v: &Value) -> Option<String> {
    v.as_u64()
        .map(|n| n.to_string())
        .or_else(|| string(v).filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())))
}

#[derive(Debug, Clone, PartialEq)]
pub struct EventsPage {
    pub events: Vec<Value>,
    pub cursor: Option<String>,
}
pub fn parse_events_page(v: &Value) -> EventsPage {
    let events: Vec<_> = objects(&v["events"]).cloned().collect();
    let cursor = cursor(&v["cursor"]).or_else(|| cursor(&events.last()?["cursor"]));
    EventsPage { events, cursor }
}

pub fn flat_job(job: &Value) -> Value {
    let mut data = job["result"].as_object().cloned().unwrap_or_default();
    data.insert(
        "job_id".into(),
        if job["id"].is_string() {
            job["id"].clone()
        } else {
            job["job_id"].clone()
        },
    );
    data.insert("status".into(), job["status"].clone());
    for name in ["metadata", "error"] {
        if let Some(value) = job.get(name) {
            data.entry(name).or_insert_with(|| value.clone());
        }
    }
    Value::Object(data)
}

pub fn event_data(event: &Value) -> Option<Value> {
    let status = match event["type"].as_str()? {
        "transcription.completed" => "done",
        "transcription.failed" => "failed",
        "transcription.cancelled" => "cancelled",
        _ => return None,
    };
    let mut data = event["data"].clone();
    if !data.is_object() || data["deleted"] == true {
        return None;
    }
    data["status"] = json!(status);
    Some(data)
}

pub fn metadata_hash(data: &Value) -> Option<&str> {
    data["metadata"]["content_hash"]
        .as_str()
        .filter(|s| !s.is_empty())
}

pub fn job_outcome(data: &Value, version: Option<&str>) -> Option<Outcome> {
    let source = Provider::Akou;
    match data["status"].as_str()? {
        "failed" => Some(Outcome::Failed {
            source,
            engine_name: None,
            engine_version: None,
            error: safe_code(&data["error"]).unwrap_or("failed").into(),
        }),
        "cancelled" => Some(Outcome::Failed {
            source,
            engine_name: None,
            engine_version: None,
            error: "cancelled".into(),
        }),
        "done" => Some(Outcome::Done {
            source,
            engine_name: "akou".into(),
            engine_version: version.filter(|s| !s.is_empty()).map(str::to_owned),
            transcript: Transcript {
                text: string(&data["text"])?,
                language: data["language"].as_str().and_then(language_tag),
                language_confidence: data["language_confidence"].as_f64(),
                duration_s: data["duration_s"].as_f64(),
                confidence: data["confidence"].as_f64(),
                words: objects(&data["words"])
                    .map(|w| Word {
                        w: string(&w["w"]),
                        s: w["s"].as_f64(),
                        e: w["e"].as_f64(),
                        c: w["c"].as_f64(),
                    })
                    .collect(),
                segments: objects(&data["segments"])
                    .map(|s| Segment {
                        s: s["s"].as_f64(),
                        e: s["e"].as_f64(),
                        text: string(&s["text"]).unwrap_or_default(),
                        speaker: string(&s["speaker"]),
                    })
                    .collect(),
                models: data["engine"]["models"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(string)
                    .collect(),
            },
        }),
        _ => None,
    }
}

/// Match Python json.dumps(sort_keys=True, separators=(",", ":"), ensure_ascii=True)
/// for the flat string/boolean request options, even with serde_json/preserve_order.
pub fn options_tag(options: &Value) -> String {
    let sorted: BTreeMap<_, _> = options.as_object().into_iter().flatten().collect();
    let json = serde_json::to_string(&sorted).unwrap();
    let mut ascii = String::new();
    for unit in json.encode_utf16() {
        if unit < 127 {
            ascii.push(unit as u8 as char)
        } else {
            write!(ascii, "\\u{unit:04x}").unwrap()
        }
    }
    hex::encode(Sha256::digest(ascii.as_bytes()))[..12].to_owned()
}

pub fn attempt_key(hash: &str, earlier: usize, options: Option<&Value>) -> String {
    let mut key = hash.to_owned();
    if let Some(opts) = options.filter(|o| o.as_object().is_some_and(|m| !m.is_empty())) {
        key.push('.');
        key.push_str(&options_tag(opts));
    }
    if earlier > 0 {
        write!(key, ".{earlier}").unwrap()
    }
    key
}

pub const CALLBACK_MAX_BYTES: usize = 256 * 1024;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum WebhookError {
    #[error("missing webhook headers")]
    MissingHeaders,
    #[error("payload too large")]
    TooLarge,
    #[error("stale")]
    Stale,
    #[error("bad_signature")]
    BadSignature,
    #[error("invalid_json")]
    InvalidJson,
}

pub struct WebhookKey(Vec<u8>);
impl WebhookKey {
    pub fn parse(secret: &str) -> Option<Self> {
        let key = STANDARD.decode(secret.strip_prefix("whsec_")?).ok()?;
        (!key.is_empty()).then_some(Self(key))
    }

    /// Check the raw bytes before parsing. The route should also bound its streamed read.
    pub fn verify(
        &self,
        id: &str,
        timestamp: &str,
        signature: &str,
        body: &[u8],
        now: i64,
    ) -> Result<(), WebhookError> {
        if id.is_empty() || timestamp.is_empty() || signature.is_empty() {
            return Err(WebhookError::MissingHeaders);
        }
        if body.len() > CALLBACK_MAX_BYTES {
            return Err(WebhookError::TooLarge);
        }
        let digits = timestamp.strip_prefix('-').unwrap_or(timestamp);
        if digits.len() > 12
            || !digits.bytes().all(|b| b.is_ascii_digit())
            || timestamp
                .parse::<i64>()
                .map_or(true, |t| now.abs_diff(t) > 300)
        {
            return Err(WebhookError::Stale);
        }
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.0).unwrap();
        mac.update(id.as_bytes());
        mac.update(b".");
        mac.update(timestamp.as_bytes());
        mac.update(b".");
        mac.update(body);
        let mut matched = false;
        for part in signature.split_whitespace() {
            if let Some(encoded) = part.strip_prefix("v1,")
                && let Ok(bytes) = STANDARD.decode(encoded)
            {
                matched |= mac.clone().verify_slice(&bytes).is_ok();
            }
        }
        if matched {
            Ok(())
        } else {
            Err(WebhookError::BadSignature)
        }
    }
    pub fn callback(
        &self,
        id: &str,
        timestamp: &str,
        signature: &str,
        body: &[u8],
        now: i64,
    ) -> Result<Option<Value>, WebhookError> {
        self.verify(id, timestamp, signature, body, now)?;
        let event = serde_json::from_slice(body).map_err(|_| WebhookError::InvalidJson)?;
        Ok(event_data(&event))
    }
}
