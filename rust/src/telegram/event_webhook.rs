//! Outbound event webhook for listener-applied message edits and deletions.
//!
//! Mirrors `telegram_archive/event_webhook.py`: a small, non-recursive template
//! engine (`{placeholder}` / `{placeholder|filter}`), Content-Type-driven
//! automatic escaping, an event/chat filter, and fire-and-forget delivery.
//!
//! PII rule: the URL is a capability secret and headers may carry tokens, so
//! neither they nor the rendered body or response body is ever logged. A
//! failed delivery logs the event name and a transport class or HTTP status.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, StatusCode};

use crate::config::Config;

/// The built-in JSON body; empty `EVENT_WEBHOOK_BODY_TEMPLATE` selects it.
pub const DEFAULT_BODY_TEMPLATE: &str = concat!(
    r#"{"event":"{event}","account_id":{account_id},"chat_id":{chat_id},"#,
    r#""chat_title":"{chat_title}","message_id":{message_id},"#,
    r#""sender_id":"{sender_id}","sender_name":"{sender_name}","date":"{date}","#,
    r#""text":"{text}","old_text":"{old_text}","new_text":"{new_text}","#,
    r#""media_type":"{media_type}"}"#
);

/// The only events Python's sender accepts.
pub const VALID_EVENTS: [&str; 2] = ["message_edited", "message_deleted"];

const MAX_IN_FLIGHT: usize = 100;
const ATTEMPTS: usize = 3;
const BACKOFFS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(4)];
const TIMEOUT_SECONDS: u64 = 5;

/// Per-placeholder escaping rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Filter {
    JsonEscape,
    UrlEncode,
    Raw,
}

impl Filter {
    /// Python's filter name.
    pub fn as_str(self) -> &'static str {
        match self {
            Filter::JsonEscape => "jsonescape",
            Filter::UrlEncode => "urlencode",
            Filter::Raw => "raw",
        }
    }

    fn apply(self, value: &str) -> String {
        match self {
            Filter::JsonEscape => json_escape(value),
            Filter::UrlEncode => url_encode(value),
            Filter::Raw => value.to_string(),
        }
    }
}

/// Map a declared Content-Type to the default per-placeholder filter.
pub fn auto_filter_for(content_type: Option<&str>) -> Filter {
    let content_type = content_type
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if content_type == "application/json" || content_type.ends_with("+json") {
        Filter::JsonEscape
    } else if content_type == "application/x-www-form-urlencoded" {
        Filter::UrlEncode
    } else {
        Filter::Raw
    }
}

/// `json.dumps(value)[1:-1]` without ASCII-escaping non-ASCII characters.
fn json_escape(value: &str) -> String {
    let mut quoted = serde_json::to_string(value).unwrap_or_default();
    if quoted.len() >= 2 {
        quoted.remove(0);
        quoted.pop();
    }
    quoted
}

/// `urllib.parse.quote(value, safe="")`: preserve only RFC 3986 unreserved
/// characters and percent-encode UTF-8 bytes with uppercase hex.
fn url_encode(value: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Render one template in a single pass.
///
/// Only `{name}` and `{name|filter}` with `[A-Za-z_][A-Za-z0-9_]*` identifiers
/// are tokens; every other brace passes through untouched. Missing keys render
/// blank and an unknown filter falls back to `auto`.
pub fn render_template(template: &str, context: &HashMap<String, String>, auto: Filter) -> String {
    let bytes = template.as_bytes();
    let mut out = String::with_capacity(template.len());
    let mut copied = 0;
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] != b'{' {
            index += 1;
            continue;
        }
        let Some((name, filter, end)) = parse_token(bytes, index) else {
            index += 1;
            continue;
        };
        out.push_str(&template[copied..index]);
        let value = context.get(name).map(String::as_str).unwrap_or("");
        let filter = filter.and_then(Filter::from_name).unwrap_or(auto);
        out.push_str(&filter.apply(value));
        index = end;
        copied = end;
    }
    out.push_str(&template[copied..]);
    out
}

impl Filter {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "jsonescape" => Some(Filter::JsonEscape),
            "urlencode" => Some(Filter::UrlEncode),
            "raw" => Some(Filter::Raw),
            _ => None,
        }
    }
}

/// Parse a token at `start` (which must point at `{`).
/// Returns `(placeholder, filter, index_after_closing_brace)`.
fn parse_token(bytes: &[u8], start: usize) -> Option<(&str, Option<&str>, usize)> {
    let mut index = start + 1;
    let name_start = index;
    index = parse_identifier(bytes, index)?;
    let name = std::str::from_utf8(&bytes[name_start..index]).ok()?;

    let mut filter = None;
    if bytes.get(index) == Some(&b'|') {
        index += 1;
        let filter_start = index;
        index = parse_identifier(bytes, index)?;
        filter = Some(std::str::from_utf8(&bytes[filter_start..index]).ok()?);
    }
    if bytes.get(index) != Some(&b'}') {
        return None;
    }
    Some((name, filter, index + 1))
}

fn parse_identifier(bytes: &[u8], start: usize) -> Option<usize> {
    let first = *bytes.get(start)?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let mut index = start + 1;
    while let Some(byte) = bytes.get(index) {
        if byte.is_ascii_alphanumeric() || *byte == b'_' {
            index += 1;
        } else {
            break;
        }
    }
    Some(index)
}

/// Parse `EVENT_WEBHOOK_HEADERS`: a JSON object of string values, or
/// newline-separated `KEY=VALUE` lines. `None` means malformed; the caller
/// disables the webhook rather than echoing the value in a warning.
pub fn parse_headers(raw: &str) -> Option<HashMap<String, String>> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Some(HashMap::new());
    }
    if raw.starts_with('{') {
        return serde_json::from_str::<HashMap<String, String>>(raw).ok();
    }
    let mut headers = HashMap::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (key, value) = line.split_once('=')?;
        let key = key.trim();
        if key.is_empty() {
            return None;
        }
        headers.insert(key.to_string(), value.trim().to_string());
    }
    if headers.is_empty() {
        None
    } else {
        Some(headers)
    }
}

/// The sender-relevant slice of `Config`, so tests can build one without a
/// fully parsed environment.
#[derive(Debug, Clone, Default)]
pub struct WebhookSettings {
    pub enabled: bool,
    pub url: String,
    pub method: String,
    pub headers: HashMap<String, String>,
    pub events: BTreeSet<String>,
    pub chat_ids: HashSet<i64>,
    pub body_template: String,
}

impl WebhookSettings {
    pub fn from_config(cfg: &Config) -> Self {
        Self {
            enabled: cfg.event_webhook_enabled,
            url: cfg.event_webhook_url.clone(),
            method: cfg.event_webhook_method.clone(),
            headers: cfg.event_webhook_headers.clone(),
            events: cfg.event_webhook_events.clone(),
            chat_ids: cfg.event_webhook_chat_ids.clone(),
            body_template: cfg.event_webhook_body_template.clone(),
        }
    }
}

struct Inner {
    url: String,
    method: Method,
    headers: HeaderMap,
    events: HashSet<String>,
    chat_ids: HashSet<i64>,
    template: String,
    auto: Filter,
    client: reqwest::Client,
    in_flight: AtomicUsize,
}

impl Inner {
    fn wants(&self, event: &str, chat_id: i64) -> bool {
        self.events.contains(event)
            && (self.chat_ids.is_empty() || self.chat_ids.contains(&chat_id))
    }

    fn reserve(&self) -> bool {
        let mut current = self.in_flight.load(Ordering::Relaxed);
        loop {
            if current >= MAX_IN_FLIGHT {
                return false;
            }
            match self.in_flight.compare_exchange_weak(
                current,
                current + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    async fn deliver(&self, event: &str, body: &str) {
        let mut reason = "unknown";
        for attempt in 0..ATTEMPTS {
            match self
                .client
                .request(self.method.clone(), &self.url)
                .headers(self.headers.clone())
                .body(body.to_string())
                .send()
                .await
            {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        tracing::debug!("Event webhook delivered ({event})");
                        return;
                    }
                    reason = status_reason(status);
                    if status != StatusCode::TOO_MANY_REQUESTS && !status.is_server_error() {
                        break;
                    }
                }
                Err(error) => reason = transport_reason(&error),
            }
            if attempt + 1 < ATTEMPTS {
                if let Some(delay) = BACKOFFS.get(attempt) {
                    tokio::time::sleep(*delay).await;
                }
            }
        }
        // PII: never the URL (request errors embed it), headers or body.
        tracing::warn!("Event webhook delivery failed ({event}: {reason})");
    }
}

fn status_reason(status: StatusCode) -> &'static str {
    match status.as_u16() {
        429 => "HTTP 429",
        300..=399 => "redirect",
        400..=499 => "HTTP 4xx",
        500..=599 => "HTTP 5xx",
        _ => "HTTP error",
    }
}

fn transport_reason(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "timeout"
    } else if error.is_connect() {
        "connect"
    } else if error.is_body() {
        "body"
    } else if error.is_redirect() {
        "redirect"
    } else {
        "request"
    }
}

/// Renders and delivers event webhooks fire-and-forget.
#[derive(Clone, Default)]
pub struct WebhookSender {
    inner: Option<Arc<Inner>>,
}

impl WebhookSender {
    pub fn from_config(cfg: &Config) -> Self {
        Self::new(WebhookSettings::from_config(cfg))
    }

    pub fn new(settings: WebhookSettings) -> Self {
        Self {
            inner: build_inner(settings).map(Arc::new),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    /// Cheap pre-check so callers skip context building when disabled/filtered.
    pub fn wants(&self, event: &str, chat_id: i64) -> bool {
        self.inner
            .as_ref()
            .is_some_and(|inner| inner.wants(event, chat_id))
    }

    /// Render and dispatch one webhook. Never blocks and never raises.
    pub fn fire(&self, event: &str, context: &HashMap<String, String>) {
        let Some(inner) = self.inner.as_ref() else {
            return;
        };
        let Some(chat_id) = context.get("chat_id").and_then(|value| value.parse().ok()) else {
            return;
        };
        if !inner.wants(event, chat_id) {
            return;
        }
        if !inner.reserve() {
            tracing::debug!("Event webhook dropped: {MAX_IN_FLIGHT} deliveries already in flight");
            return;
        }

        let body = render_template(&inner.template, context, inner.auto);
        let event = event.to_string();
        let task_inner = Arc::clone(inner);
        let spawned = tokio::runtime::Handle::try_current().map(|handle| {
            handle.spawn(async move {
                task_inner.deliver(&event, &body).await;
                task_inner.in_flight.fetch_sub(1, Ordering::Relaxed);
            })
        });
        if spawned.is_err() {
            inner.in_flight.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn build_inner(settings: WebhookSettings) -> Option<Inner> {
    if !settings.enabled || settings.url.trim().is_empty() {
        return None;
    }
    let parsed = url::Url::parse(settings.url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        tracing::warn!(
            "EVENT_WEBHOOK_URL must be an http:// or https:// URL with a hostname - event webhook disabled"
        );
        return None;
    }

    let method = match settings.method.trim().to_ascii_uppercase().as_str() {
        "POST" => Method::POST,
        "PUT" => Method::PUT,
        _ => {
            tracing::warn!("EVENT_WEBHOOK_METHOD must be POST or PUT - event webhook disabled");
            return None;
        }
    };

    let events: HashSet<String> = if settings.events.is_empty() {
        VALID_EVENTS
            .iter()
            .map(|event| (*event).to_string())
            .collect()
    } else {
        settings.events.iter().cloned().collect()
    };
    if events
        .iter()
        .any(|event| !VALID_EVENTS.contains(&event.as_str()))
    {
        tracing::warn!(
            "EVENT_WEBHOOK_EVENTS entries must be message_edited and/or message_deleted - event webhook disabled"
        );
        return None;
    }

    let template = if settings.body_template.is_empty() {
        DEFAULT_BODY_TEMPLATE.to_string()
    } else {
        settings.body_template
    };

    let mut headers = HeaderMap::new();
    let mut content_type = None;
    for (key, value) in &settings.headers {
        let Ok(name) = HeaderName::from_bytes(key.as_bytes()) else {
            tracing::warn!(
                "EVENT_WEBHOOK_HEADERS contains an invalid header name - event webhook disabled"
            );
            return None;
        };
        let Ok(value) = HeaderValue::from_str(value) else {
            tracing::warn!(
                "EVENT_WEBHOOK_HEADERS contains an invalid header value - event webhook disabled"
            );
            return None;
        };
        if name.as_str().eq_ignore_ascii_case("content-type") {
            content_type = value.to_str().ok().map(str::to_string);
        }
        headers.insert(name, value);
    }
    if !headers.keys().any(|name| name.as_str() == "content-type") {
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        content_type = Some("application/json; charset=utf-8".to_string());
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(TIMEOUT_SECONDS))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| {
            tracing::warn!(
                "Could not build the event webhook HTTP client - event webhook disabled"
            );
        })
        .ok()?;

    Some(Inner {
        url: parsed.to_string(),
        method,
        headers,
        events,
        chat_ids: settings.chat_ids,
        template,
        auto: auto_filter_for(content_type.as_deref()),
        client,
        in_flight: AtomicUsize::new(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn context() -> HashMap<String, String> {
        HashMap::from([
            ("event".to_string(), "message_edited".to_string()),
            ("account_id".to_string(), "1".to_string()),
            ("chat_id".to_string(), "-100123".to_string()),
            ("chat_title".to_string(), "Group \"A\"\nline2".to_string()),
            ("message_id".to_string(), "42".to_string()),
            ("sender_id".to_string(), "555".to_string()),
            ("sender_name".to_string(), "Ana \\ O'Hara".to_string()),
            ("date".to_string(), "2026-08-22T11:00:05".to_string()),
            ("text".to_string(), "new \"quoted\"\ntext".to_string()),
            ("old_text".to_string(), "old\ttext".to_string()),
            ("new_text".to_string(), "new \"quoted\"\ntext".to_string()),
            ("media_type".to_string(), "photo".to_string()),
        ])
    }

    #[test]
    fn auto_filter_matches_python() {
        assert_eq!(
            auto_filter_for(Some("application/json; charset=utf-8")),
            Filter::JsonEscape
        );
        assert_eq!(
            auto_filter_for(Some("APPLICATION/JSON")),
            Filter::JsonEscape
        );
        assert_eq!(
            auto_filter_for(Some("application/problem+json")),
            Filter::JsonEscape
        );
        assert_eq!(
            auto_filter_for(Some("application/x-www-form-urlencoded")),
            Filter::UrlEncode
        );
        assert_eq!(auto_filter_for(Some("text/plain")), Filter::Raw);
        assert_eq!(auto_filter_for(None), Filter::Raw);
        assert_eq!(auto_filter_for(Some("")), Filter::Raw);
    }

    #[test]
    fn default_template_round_trips_hostile_text_as_json() {
        let rendered = render_template(DEFAULT_BODY_TEMPLATE, &context(), Filter::JsonEscape);
        let body: Value = serde_json::from_str(&rendered).expect("valid JSON");
        assert_eq!(body["event"], "message_edited");
        assert_eq!(body["account_id"], 1);
        assert_eq!(body["chat_id"], -100123);
        assert_eq!(body["message_id"], 42);
        assert_eq!(body["chat_title"], "Group \"A\"\nline2");
        assert_eq!(body["text"], "new \"quoted\"\ntext");
        assert_eq!(body["media_type"], "photo");
    }

    #[test]
    fn missing_placeholder_renders_blank() {
        assert_eq!(
            render_template(
                "{\"x\":\"{nonexistent}\"}",
                &HashMap::new(),
                Filter::JsonEscape
            ),
            "{\"x\":\"\"}"
        );
        assert_eq!(
            render_template("a={missing}", &HashMap::new(), Filter::UrlEncode),
            "a="
        );
    }

    #[test]
    fn values_are_never_re_expanded() {
        let context = HashMap::from([(
            "text".to_string(),
            "has {event} and {\"a\":1} inside".to_string(),
        )]);
        assert_eq!(
            render_template("{\"t\":\"{text}\"}", &context, Filter::JsonEscape),
            "{\"t\":\"has {event} and {\\\"a\\\":1} inside\"}"
        );
    }

    #[test]
    fn non_tokens_pass_through_byte_identical() {
        let template = "{ \"x\": 1 } {123} {} { event } {a-b} {event|} {|raw}";
        assert_eq!(
            render_template(template, &context(), Filter::JsonEscape),
            template
        );
    }

    #[test]
    fn double_braces_render_brace_value_brace() {
        let context = HashMap::from([("event".to_string(), "X".to_string())]);
        assert_eq!(
            render_template("{{event}}", &context, Filter::JsonEscape),
            "{X}"
        );
    }

    #[test]
    fn urlencode_preserves_unreserved_and_encodes_utf8() {
        let context = HashMap::from([
            ("text".to_string(), "a=b&c d\nnewline".to_string()),
            ("chat_id".to_string(), "-1".to_string()),
            ("emoji".to_string(), "café 🎉".to_string()),
        ]);
        assert_eq!(
            render_template("text={text}&chat={chat_id}", &context, Filter::UrlEncode),
            "text=a%3Db%26c%20d%0Anewline&chat=-1"
        );
        assert_eq!(
            render_template("{emoji|urlencode}", &context, Filter::Raw),
            "caf%C3%A9%20%F0%9F%8E%89"
        );
        assert_eq!(
            render_template("{text|raw}", &context, Filter::UrlEncode),
            "a=b&c d\nnewline"
        );
    }

    #[test]
    fn jsonescape_leaves_utf8_literal_and_escapes_quotes() {
        assert_eq!(json_escape("café 🎉"), "café 🎉");
        assert_eq!(json_escape("q\"q\\z\n"), "q\\\"q\\\\z\\n");
    }

    #[test]
    fn unknown_filter_falls_back_to_auto() {
        let context = HashMap::from([("text".to_string(), "q\"q".to_string())]);
        assert_eq!(
            render_template("{\"t\":\"{text|bogus}\"}", &context, Filter::JsonEscape),
            "{\"t\":\"q\\\"q\"}"
        );
        assert_eq!(
            render_template("{text|bogus}", &context, Filter::UrlEncode),
            "q%22q"
        );
    }

    #[test]
    fn numeric_values_stay_unquoted_numbers() {
        let context = HashMap::from([("chat_id".to_string(), "-100987".to_string())]);
        assert_eq!(
            render_template("{\"n\":{chat_id}}", &context, Filter::JsonEscape),
            "{\"n\":-100987}"
        );
    }

    #[test]
    fn parses_json_headers() {
        let headers = parse_headers(
            r#"{"Authorization":"Bearer test@value/here","content-type":"text/plain"}"#,
        )
        .expect("valid headers");
        assert_eq!(headers["Authorization"], "Bearer test@value/here");
        assert_eq!(headers["content-type"], "text/plain");
    }

    #[test]
    fn parses_key_value_header_lines() {
        let headers =
            parse_headers("Authorization=Bearer a=b\nX-Test = two \n\n").expect("valid headers");
        assert_eq!(headers["Authorization"], "Bearer a=b");
        assert_eq!(headers["X-Test"], "two");
    }

    #[test]
    fn rejects_malformed_headers() {
        assert!(parse_headers("{not json").is_none());
        assert!(parse_headers(r#"{"X-Retry": 3}"#).is_none());
        assert!(parse_headers("no-equals-sign").is_none());
        assert!(parse_headers("=value").is_none());
    }

    fn settings() -> WebhookSettings {
        WebhookSettings {
            enabled: true,
            url: "https://hooks.example.test/secret".to_string(),
            method: "POST".to_string(),
            headers: HashMap::from([("Content-Type".to_string(), "application/json".to_string())]),
            events: BTreeSet::from(["message_edited".to_string(), "message_deleted".to_string()]),
            chat_ids: HashSet::new(),
            body_template: String::new(),
        }
    }

    #[test]
    fn event_and_chat_filters() {
        let sender = WebhookSender::new(settings());
        assert!(sender.wants("message_edited", 1));
        assert!(sender.wants("message_deleted", -100));
        assert!(!sender.wants("message_pinned", 1));

        let mut only_deleted = settings();
        only_deleted
            .events
            .retain(|event| event == "message_deleted");
        let sender = WebhookSender::new(only_deleted);
        assert!(!sender.wants("message_edited", 1));
        assert!(sender.wants("message_deleted", 1));

        let mut restricted = settings();
        restricted.chat_ids = HashSet::from([-1001]);
        let sender = WebhookSender::new(restricted);
        assert!(sender.wants("message_edited", -1001));
        assert!(!sender.wants("message_edited", -1002));
    }

    #[test]
    fn empty_event_set_means_both_events() {
        let mut settings = settings();
        settings.events.clear();
        let sender = WebhookSender::new(settings);
        assert!(sender.wants("message_edited", 1));
        assert!(sender.wants("message_deleted", 1));
    }

    #[test]
    fn invalid_settings_disable_without_leaking_values() {
        assert!(!WebhookSender::new(WebhookSettings::default()).is_enabled());

        let mut bad_url = settings();
        bad_url.url = "https://".to_string();
        assert!(!WebhookSender::new(bad_url).is_enabled());

        let mut bad_method = settings();
        bad_method.method = "PATCH".to_string();
        assert!(!WebhookSender::new(bad_method).is_enabled());

        let mut bad_event = settings();
        bad_event.events = BTreeSet::from(["message_pinned".to_string()]);
        assert!(!WebhookSender::new(bad_event).is_enabled());
    }

    #[test]
    fn body_template_empty_uses_default_and_custom_is_kept() {
        let mut custom = settings();
        custom.body_template = "hello {event}".to_string();
        let sender = WebhookSender::new(custom).inner.expect("enabled");
        assert_eq!(sender.template, "hello {event}");

        let sender = WebhookSender::new(settings()).inner.expect("enabled");
        assert_eq!(sender.template, DEFAULT_BODY_TEMPLATE);
    }

    #[test]
    fn default_template_parses_with_all_events_missing_fields_blank() {
        let context = HashMap::from([
            ("event".to_string(), "message_deleted".to_string()),
            ("account_id".to_string(), "2".to_string()),
            ("chat_id".to_string(), "-1".to_string()),
            ("message_id".to_string(), "7".to_string()),
        ]);
        let body: Value = serde_json::from_str(&render_template(
            DEFAULT_BODY_TEMPLATE,
            &context,
            Filter::JsonEscape,
        ))
        .expect("valid JSON");
        assert_eq!(body["text"], "");
        assert_eq!(body["sender_id"], "");
        assert_eq!(body["date"], "");
    }
}
