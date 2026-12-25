//! Single-pass templates and bounded delivery for live new-message, edit and deletion events.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock},
    time::Duration,
};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use regex::{Captures, Regex};
use reqwest::{
    Method, StatusCode,
    header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, USER_AGENT},
};
use serde::{Serialize, Serializer};
use serde_json::Value;
use tokio::{
    sync::Semaphore,
    task::{JoinError, JoinSet},
};

use crate::{ConfigError, http::Endpoint};

pub const DEFAULT_BODY_TEMPLATE: &str = concat!(
    r#"{"event":"{event}","account_id":{account_id},"chat_id":{chat_id},"#,
    r#""chat_title":"{chat_title}","message_id":{message_id},"#,
    r#""sender_id":"{sender_id}","sender_name":"{sender_name}","date":"{date}","#,
    r#""text":"{text}","old_text":"{old_text}","new_text":"{new_text}","#,
    r#""media_type":"{media_type}","is_outgoing":{is_outgoing}}"#,
);
pub const MAX_IN_FLIGHT: usize = 100;
/// The events that waited for a name and are not delivered yet.
pub const MAX_WAITED: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    JsonEscape,
    UrlEncode,
    Raw,
}

pub fn auto_filter_for(content_type: &str) -> Filter {
    let mime = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "application/x-www-form-urlencoded" => Filter::UrlEncode,
        "application/json" => Filter::JsonEscape,
        _ if mime.ends_with("+json") => Filter::JsonEscape,
        _ => Filter::Raw,
    }
}

/// Replace only ASCII identifier tokens. Values and literal braces are never rescanned.
pub fn render_template(template: &str, context: &Value, auto: Filter) -> String {
    static TOKEN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\{([A-Za-z_][A-Za-z_0-9]*)(?:\|([A-Za-z_][A-Za-z_0-9]*))?\}").unwrap()
    });
    const ENCODE: &AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~');
    TOKEN
        .replace_all(template, |caps: &Captures<'_>| {
            let value = match &context[&caps[1]] {
                Value::Null => return String::new(),
                Value::String(s) => s.clone(),
                Value::Bool(true) => "True".to_owned(),
                Value::Bool(false) => "False".to_owned(),
                v => v.to_string(),
            };
            let filter = match caps.get(2).map(|m| m.as_str()) {
                Some("jsonescape") => Filter::JsonEscape,
                Some("urlencode") => Filter::UrlEncode,
                Some("raw") => Filter::Raw,
                _ => auto,
            };
            match filter {
                Filter::JsonEscape => {
                    let quoted = Value::String(value).to_string();
                    quoted[1..quoted.len() - 1].to_owned()
                }
                Filter::UrlEncode => utf8_percent_encode(&value, ENCODE).to_string(),
                Filter::Raw => value,
            }
        })
        .into_owned()
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// Opt-in: absent from the default event set.
    MessageNew,
    MessageEdited,
    MessageDeleted,
}

/// Templates render the flag as 0 or 1, never as a JSON or Python boolean.
fn zero_or_one<S: Serializer>(flag: &bool, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_u8(u8::from(*flag))
}

/// The caller supplies the prior snapshot for deletions and the new text for edits.
/// It fires `MessageNew` once, only for a row its live insert created.
#[derive(Serialize)]
pub struct WebhookEvent<'a> {
    pub event: Event,
    pub account_id: i64,
    pub chat_id: i64,
    pub message_id: i64,
    pub chat_title: Option<&'a str>,
    pub sender_id: Option<i64>,
    pub sender_name: Option<&'a str>,
    /// ISO-8601 event time.
    pub date: Option<&'a str>,
    pub text: Option<&'a str>,
    pub old_text: Option<&'a str>,
    pub new_text: Option<&'a str>,
    pub media_type: Option<&'a str>,
    #[serde(serialize_with = "zero_or_one")]
    pub is_outgoing: bool,
}

pub struct WebhookConfig {
    pub enabled: bool,
    pub url: String,
    pub method: String,
    pub headers: HashMap<String, String>,
    pub events: HashSet<Event>,
    pub chat_ids: HashSet<i64>,
    pub body_template: String,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: String::new(),
            method: "POST".into(),
            headers: HashMap::new(),
            events: HashSet::from([Event::MessageEdited, Event::MessageDeleted]),
            chat_ids: HashSet::new(),
            body_template: String::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WebhookStats {
    pub webhook_sent: u64,
    pub webhook_failed: u64,
    pub webhook_dropped: u64,
}

pub struct EventWebhookSender {
    endpoint: Option<Endpoint>,
    events: HashSet<Event>,
    chat_ids: HashSet<i64>,
    template: String,
    auto: Filter,
    /// Each task returns how many of its events arrived, and how many it had.
    tasks: JoinSet<(u64, u64)>,
    /// One place for each delivery that runs.
    places: Arc<Semaphore>,
    /// One place for each event that waited, until its delivery ends.
    waited: Arc<Semaphore>,
    stats: WebhookStats,
}

impl EventWebhookSender {
    pub fn new(config: WebhookConfig) -> Result<Self, ConfigError> {
        let mut auto = Filter::JsonEscape;
        let endpoint = if config.enabled && !config.url.is_empty() {
            let mut headers = HeaderMap::new();
            for (name, value) in config.headers {
                let name = HeaderName::try_from(name).map_err(|_| ConfigError::Header)?;
                let mut value = HeaderValue::try_from(value).map_err(|_| ConfigError::Header)?;
                value.set_sensitive(true);
                headers.insert(name, value);
            }
            // Mirror the application config default even for direct Rust callers.
            let ct = headers
                .entry(CONTENT_TYPE)
                .or_insert(HeaderValue::from_static("application/json; charset=utf-8"));
            auto = auto_filter_for(ct.to_str().map_err(|_| ConfigError::Header)?);
            headers
                .entry(USER_AGENT)
                .or_insert(HeaderValue::from_static(ta_http::USER_AGENT));
            let method = if config.method == "PUT" {
                Method::PUT
            } else {
                Method::POST
            };
            Some(Endpoint::webhook(method, &config.url, headers)?)
        } else {
            None
        };
        Ok(Self {
            endpoint,
            events: config.events,
            chat_ids: config.chat_ids,
            template: if config.body_template.is_empty() {
                DEFAULT_BODY_TEMPLATE.into()
            } else {
                config.body_template
            },
            auto,
            tasks: JoinSet::new(),
            places: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
            waited: Arc::new(Semaphore::new(MAX_WAITED)),
            stats: WebhookStats::default(),
        })
    }

    pub fn wants(&self, event: Event, chat_id: i64) -> bool {
        self.endpoint.is_some()
            && self.events.contains(&event)
            && (self.chat_ids.is_empty() || self.chat_ids.contains(&chat_id))
    }

    /// Enqueue without waiting for network I/O. A missing Tokio runtime counts
    /// as a delivery failure, leaving the archive operation unaffected.
    pub fn fire(&mut self, event: &WebhookEvent<'_>) {
        self.fire_in_order(std::slice::from_ref(event), false);
    }

    /// Enqueue the events of one message as one delivery. Each event waits
    /// until the one before it has arrived or failed for good. Events that
    /// `waited` for a name can come all at once. Then they take turns, up to
    /// [`MAX_WAITED`] of them.
    pub fn fire_in_order(&mut self, events: &[WebhookEvent<'_>], waited: bool) {
        let wanted = |e: &&WebhookEvent<'_>| self.wants(e.event, e.chat_id);
        let events: Vec<_> = events.iter().filter(wanted).collect();
        if events.is_empty() {
            return;
        }
        let count = events.len() as u64;
        self.reap();
        let room = waited.then(|| self.waited.clone().try_acquire_many_owned(count as u32));
        let full = match &room {
            Some(room) => room.is_err(),
            None => self.tasks.len() >= MAX_IN_FLIGHT,
        };
        if full {
            self.stats.webhook_dropped += count;
            let flying = self.tasks.len();
            log::debug!("Event webhook dropped: {flying} deliveries already in flight");
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.stats.webhook_failed += count;
            return;
        };
        let Some(endpoint) = self.endpoint.clone() else {
            return;
        };
        let render = |event| {
            let context = serde_json::to_value(event).expect("only primitive event fields");
            let body = render_template(&self.template, &context, self.auto);
            let kind = context["event"].as_str().unwrap_or_default();
            (kind.to_owned(), body)
        };
        let bodies: Vec<_> = events.into_iter().map(render).collect();
        let places = self.places.clone();
        let delivery = async move {
            let _room = room;
            let _place = places.acquire().await;
            let mut sent = 0;
            for (event, body) in &bodies {
                sent += u64::from(deliver(&endpoint, event, body).await);
            }
            (sent, count)
        };
        self.tasks.spawn_on(delivery, &runtime);
    }

    fn record(&mut self, result: Result<(u64, u64), JoinError>) {
        match result {
            Ok((sent, count)) => {
                self.stats.webhook_sent += sent;
                self.stats.webhook_failed += count - sent;
            }
            Err(e) if e.is_cancelled() => (),
            Err(_) => {
                self.stats.webhook_failed += 1;
                log::warn!("Event webhook delivery task failed: panic");
            }
        }
    }

    fn reap(&mut self) {
        while let Some(result) = self.tasks.try_join_next() {
            self.record(result);
        }
    }

    pub fn stats(&mut self) -> WebhookStats {
        self.reap();
        self.stats
    }

    /// Wait for deliveries, including pending retries.
    pub async fn drain(&mut self) {
        while let Some(result) = self.tasks.join_next().await {
            self.record(result);
        }
    }

    /// Abort outstanding work without waiting out the backoffs.
    pub async fn close(&mut self) {
        self.tasks.abort_all();
        self.drain().await;
    }
}

async fn deliver(endpoint: &Endpoint, event: &str, body: &str) -> bool {
    let mut reason = String::new();
    for delay in [0, 1, 4] {
        if delay != 0 {
            tokio::time::sleep(Duration::from_secs(delay)).await;
        }
        match endpoint.send_headers(body).await {
            Ok(status) if status.is_success() => {
                log::debug!("Event webhook delivered ({event})");
                return true;
            }
            Ok(status) => {
                reason = format!("HTTP {}", status.as_u16());
                if status != StatusCode::TOO_MANY_REQUESTS && status.as_u16() < 500 {
                    break;
                }
            }
            Err(kind) => reason = kind.to_owned(),
        }
    }
    log::warn!("Event webhook delivery failed ({event}: {reason})");
    false
}
