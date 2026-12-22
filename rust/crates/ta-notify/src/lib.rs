//! Best-effort event webhooks and realtime notifications for Tokio applications.
//!
//! Callers supply ISO-8601 strings for datetime fields in JSON, and dispatch
//! webhooks only after a live new message, edit or deletion has committed. No delivery is
//! persisted. Configuration and transport errors intentionally omit details.

pub mod event_webhook;
mod http;
mod payload;
pub mod realtime;
mod secret;

/// Safe to log even when the URL, headers or payload contain private data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigError {
    HttpEndpoint,
    Header,
    Database,
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid notification configuration ({self:?})")
    }
}

impl std::error::Error for ConfigError {}
