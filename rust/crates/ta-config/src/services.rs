use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv6Addr;

use crate::env::{Env, csv, integer};
use crate::{Ids, Result};

// Config checks scheme and hostname only. Leave port, path and query parsing
// to the HTTP client, and never include an endpoint in a diagnostic.
fn http_url(raw: &str) -> std::result::Result<bool, ()> {
    let Some((scheme, rest)) = raw.split_once("://") else {
        return Ok(false);
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    if host.contains(['[', ']']) {
        let (address, port) = host
            .strip_prefix('[')
            .and_then(|v| v.split_once(']'))
            .ok_or(())?;
        if !port.is_empty() && !port.starts_with(':') {
            return Err(());
        }
        address
            .split('%')
            .next()
            .unwrap_or("")
            .parse::<Ipv6Addr>()
            .map_err(|_| ())?;
    }
    Ok(
        (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
            && !host.is_empty()
            && !host.starts_with(':'),
    )
}

/// `message_new` is opt-in, so it is valid but never part of the default set.
const WEBHOOK_EVENTS: [&str; 3] = ["message_deleted", "message_edited", "message_new"];

#[derive(Clone)]
pub struct EventWebhook {
    pub enabled: bool,
    pub url: String,
    pub method: String,
    pub headers: BTreeMap<String, String>,
    pub events: BTreeSet<String>,
    pub chat_ids: Ids,
    pub body_template: String,
}

impl EventWebhook {
    pub(crate) fn parse(env: &Env, warnings: &mut Vec<&'static str>) -> Result<Self> {
        let mut hook = Self {
            enabled: env.flag("EVENT_WEBHOOK_ENABLED", false)?,
            url: env.trimmed("EVENT_WEBHOOK_URL").into(),
            method: env
                .get("EVENT_WEBHOOK_METHOD")
                .unwrap_or("POST")
                .trim()
                .to_uppercase(),
            headers: BTreeMap::new(),
            events: BTreeSet::from(["message_deleted".into(), "message_edited".into()]),
            chat_ids: Ids::new(),
            body_template: env.raw("EVENT_WEBHOOK_BODY_TEMPLATE").into(),
        };
        if hook.enabled {
            // Follow the documented warning policy even for malformed IPv6,
            // which can raise before Python's usual validation runs.
            let valid_url = http_url(&hook.url).unwrap_or(false);
            if let Err(warning) = hook.validate(env, valid_url) {
                warnings.push(warning);
                hook.enabled = false;
            }
        }
        Ok(hook)
    }

    fn validate(&mut self, env: &Env, valid_url: bool) -> std::result::Result<(), &'static str> {
        if !valid_url {
            return Err("EVENT_WEBHOOK_URL requires an HTTP(S) hostname - event webhook disabled");
        }
        if !matches!(self.method.as_str(), "POST" | "PUT") {
            return Err("EVENT_WEBHOOK_METHOD must be POST or PUT - event webhook disabled");
        }
        let headers = env.trimmed("EVENT_WEBHOOK_HEADERS");
        if !headers.is_empty() {
            self.headers = serde_json::from_str(headers)
                .map_err(|_| "EVENT_WEBHOOK_HEADERS must be a JSON object with string values - event webhook disabled")?;
        }
        if !self
            .headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("content-type"))
        {
            self.headers.insert(
                "Content-Type".into(),
                "application/json; charset=utf-8".into(),
            );
        }
        let events = env.trimmed("EVENT_WEBHOOK_EVENTS");
        if !events.is_empty() {
            let requested: BTreeSet<_> = csv(events).map(str::to_lowercase).collect();
            if requested.is_empty()
                || !requested
                    .iter()
                    .all(|event| WEBHOOK_EVENTS.contains(&event.as_str()))
            {
                return Err(
                    "EVENT_WEBHOOK_EVENTS requires message_new, message_edited or message_deleted - event webhook disabled",
                );
            }
            self.events = requested;
        }
        self.chat_ids = env
            .ids("EVENT_WEBHOOK_CHAT_IDS")
            .map_err(|_| "EVENT_WEBHOOK_CHAT_IDS requires integer IDs - event webhook disabled")?;
        Ok(())
    }
}

#[derive(Clone)]
pub struct Transcription {
    pub enabled: bool,
    pub url: String,
    pub api_key: String,
    pub preset: String,
    pub provider: String,
    pub model: String,
    pub hotwords: Vec<String>,
    pub types: BTreeSet<String>,
    pub max_seconds: i64,
    pub max_upload_mb: i64,
    pub max_upload_mb_set: bool,
    pub language: String,
    pub diarize: bool,
    pub callback_url: String,
    pub webhook_secret: String,
    pub backfill_per_run: i64,
    pub drain_interval_minutes: i64,
    pub ask_rate_limit: i64,
    pub ask_max_open: i64,
    pub priority_chat_ids: Vec<i64>,
}

impl Transcription {
    pub(crate) fn parse(env: &Env, warnings: &mut Vec<&'static str>) -> Result<Self> {
        let choice = |key| match env.trimmed(key) {
            "" => "auto".to_owned(),
            v => v.to_lowercase(),
        };
        let mut t = Self {
            enabled: env.flag("TRANSCRIPTION_ENABLED", true)?,
            url: env.trimmed("TRANSCRIPTION_URL").into(),
            api_key: env.trimmed("TRANSCRIPTION_API_KEY").into(),
            preset: choice("TRANSCRIPTION_PRESET"),
            provider: choice("TRANSCRIPTION_PROVIDER"),
            model: env.trimmed("TRANSCRIPTION_MODEL").into(),
            hotwords: csv(env.raw("TRANSCRIPTION_HOTWORDS"))
                .map(str::to_owned)
                .collect(),
            types: BTreeSet::from(["voice".into()]),
            max_seconds: 1800,
            max_upload_mb: 500,
            max_upload_mb_set: false,
            language: env.trimmed("TRANSCRIPTION_LANGUAGE").into(),
            diarize: env.flag("TRANSCRIPTION_DIARIZE", false)?,
            callback_url: env.trimmed("TRANSCRIPTION_CALLBACK_URL").into(),
            webhook_secret: env.trimmed("TRANSCRIPTION_WEBHOOK_SECRET").into(),
            backfill_per_run: 50,
            drain_interval_minutes: 15,
            ask_rate_limit: 30,
            ask_max_open: 50,
            priority_chat_ids: vec![],
        };
        if !t.enabled {
            return Ok(t);
        }
        t.max_seconds = env.int("TRANSCRIPTION_MAX_SECONDS", t.max_seconds)?;
        t.max_upload_mb = env.int("TRANSCRIPTION_MAX_UPLOAD_MB", t.max_upload_mb)?;
        t.max_upload_mb_set = !env.trimmed("TRANSCRIPTION_MAX_UPLOAD_MB").is_empty();
        t.backfill_per_run = env
            .int("TRANSCRIPTION_BACKFILL_PER_RUN", t.backfill_per_run)?
            .max(1);
        t.drain_interval_minutes = env
            .int(
                "TRANSCRIPTION_DRAIN_INTERVAL_MINUTES",
                t.drain_interval_minutes,
            )?
            .max(0);
        t.ask_rate_limit = env
            .int("TRANSCRIPTION_ASK_RATE_LIMIT", t.ask_rate_limit)?
            .max(0);
        t.ask_max_open = env
            .int("TRANSCRIPTION_ASK_MAX_OPEN", t.ask_max_open)?
            .max(0);
        let mut seen = Ids::new();
        let key = "TRANSCRIPTION_PRIORITY_CHAT_IDS";
        for value in csv(env.raw(key)) {
            let id = integer(key, value)?;
            if seen.insert(id) {
                t.priority_chat_ids.push(id);
            }
        }
        if !t.url.is_empty() && http_url(&t.url) != Ok(true) {
            warnings.push("TRANSCRIPTION_URL requires an HTTP(S) hostname, transcription disabled");
            t.url.clear();
            t.enabled = false;
            return Ok(t);
        }
        if !matches!(
            t.preset.as_str(),
            "auto" | "fast" | "lite" | "best" | "fusion"
        ) {
            warnings.push("Unknown TRANSCRIPTION_PRESET, using auto");
            t.preset = "auto".into();
        }
        if !matches!(
            t.provider.as_str(),
            "auto" | "akou" | "openai" | "deepgram" | "assemblyai" | "elevenlabs"
        ) {
            warnings.push("Unknown TRANSCRIPTION_PROVIDER, using auto");
            t.provider = "auto".into();
        }
        let mut requested: BTreeSet<_> = csv(env.raw("TRANSCRIPTION_TYPES"))
            .map(str::to_lowercase)
            .collect();
        let count = requested.len();
        requested.retain(|s| {
            matches!(
                s.as_str(),
                "voice" | "video_note" | "audio" | "video" | "document"
            )
        });
        if requested.len() != count {
            warnings.push("Ignored unknown TRANSCRIPTION_TYPES entries");
        }
        if !requested.is_empty() {
            t.types = requested;
        }
        if t.max_upload_mb < 0 {
            warnings.push("Negative TRANSCRIPTION_MAX_UPLOAD_MB, using no limit");
            t.max_upload_mb = 0;
        }
        if !t.webhook_secret.is_empty() && !t.webhook_secret.starts_with("whsec_") {
            warnings.push("Invalid TRANSCRIPTION_WEBHOOK_SECRET ignored");
            t.webhook_secret.clear();
        }
        if !t.callback_url.is_empty() && http_url(&t.callback_url) != Ok(true) {
            warnings.push("Invalid TRANSCRIPTION_CALLBACK_URL, using polling");
            t.callback_url.clear();
        }
        Ok(t)
    }

    pub fn effective_max_upload_mb(&self) -> i64 {
        if self.provider == "openai" && !self.max_upload_mb_set {
            25
        } else {
            self.max_upload_mb
        }
    }
}
