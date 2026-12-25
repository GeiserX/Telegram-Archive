use axum::{
    extract::{ConnectInfo, Request},
    http::{HeaderMap, HeaderName, header},
};
use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Default)]
pub(super) struct Config {
    pub oidc: Option<super::oidc::Oidc>,
    pub master: String,
    pub password: String,
    pub anonymous: bool,
    pub proxy: Option<HeaderName>,
    /// The header as the settings write it, for the log.
    pub proxy_label: String,
    pub admins: HashSet<String>,
    pub proxy_all: bool,
    pub trust_forwarded: bool,
    /// The hint about a proxy on this machine comes once per start.
    pub proxy_hint: AtomicBool,
    pub secure: Option<bool>,
    pub lifetime: u64,
    pub display: Vec<i64>,
}

impl Config {
    pub fn load() -> Option<Self> {
        Self::from_vars(|name| ta_config::environment::var(name).unwrap_or_default())
    }

    pub fn from_vars(get: impl Fn(&str) -> String) -> Option<Self> {
        let trimmed = |k: &str| get(k).trim().to_owned();
        let header = trimmed("AUTH_PROXY_HEADER");
        let days = trimmed("AUTH_SESSION_DAYS");
        let lifetime = if days.is_empty() {
            30
        } else {
            days.parse::<u64>().ok()?
        }
        .checked_mul(86400)?;
        let display = get("DISPLAY_CHAT_IDS")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        let master = trimmed("VIEWER_USERNAME");
        let password = trimmed("VIEWER_PASSWORD");
        Some(Self {
            oidc: if !master.is_empty() && !password.is_empty() {
                super::oidc::Oidc::from_vars(trimmed)
            } else {
                None
            },
            master,
            password,
            anonymous: get("ALLOW_ANONYMOUS_VIEWER").eq_ignore_ascii_case("true"),
            proxy: if header.is_empty() {
                None
            } else {
                Some(header.parse().ok()?)
            },
            proxy_label: header,
            admins: get("AUTH_PROXY_ADMIN_USERS")
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
            proxy_all: trimmed("AUTH_PROXY_DEFAULT_ACCESS").eq_ignore_ascii_case("all"),
            proxy_hint: AtomicBool::new(false),
            trust_forwarded: get("TRUST_PROXY_HEADERS").eq_ignore_ascii_case("true"),
            secure: trimmed("SECURE_COOKIES").to_ascii_lowercase().parse().ok(),
            lifetime,
            display,
        })
    }
    pub fn passwords(&self) -> bool {
        !self.master.is_empty() && !self.password.is_empty()
    }
    pub fn unconfigured(&self) -> bool {
        !self.passwords() && self.proxy.is_none()
    }
    pub fn auth_configured(&self) -> bool {
        ta_config::viewer_auth_configured(
            &self.master,
            &self.password,
            self.proxy.as_ref().map_or("", HeaderName::as_str),
            if self.anonymous { "true" } else { "" },
        )
    }
}

pub(super) struct RequestInfo {
    pub ip: String,
    pub peer: Option<String>,
    pub agent: String,
    pub secure: bool,
    pub viewer_only: bool,
    pub proxy: Option<String>,
    pub key: Option<String>,
    pub marker: bool,
}

pub(super) fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let values = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok());
    ta_scope::cookie(values, name).map(str::to_owned)
}

impl RequestInfo {
    pub fn read(req: &Request, cfg: &Config) -> Self {
        let headers = req.headers();
        let header = |name: &str| {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
        };
        let peer = req
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|v| v.0.ip().to_string());
        let mut ip = peer.as_deref().unwrap_or("unknown");
        if cfg.trust_forwarded {
            let forwarded = header("x-forwarded-for")
                .split(',')
                .next()
                .unwrap_or("")
                .trim();
            if !forwarded.is_empty() {
                ip = forwarded
            } else if !header("x-real-ip").is_empty() {
                ip = header("x-real-ip")
            }
        } else if headers.contains_key("x-forwarded-for")
            && (req.extensions().get::<ConnectInfo<SocketAddr>>())
                .is_some_and(|v| v.0.ip().to_canonical().is_loopback())
            && !cfg.proxy_hint.swap(true, Ordering::Relaxed)
        {
            super::log::warn(
                "A proxy on this machine sends X-Forwarded-For, but TRUST_PROXY_HEADERS is off, so all its visitors count as one address. Set TRUST_PROXY_HEADERS=true if visitors reach the viewer only through your proxy.",
            );
        }
        let proxy = cfg
            .proxy
            .as_ref()
            .and_then(|h| headers.get(h))
            .map(|v| {
                v.as_bytes()
                    .iter()
                    .copied()
                    .map(char::from)
                    .collect::<String>()
                    .trim()
                    .to_owned()
            })
            .filter(|v| !v.is_empty());
        Self {
            ip: ip.to_owned(),
            peer,
            agent: header("user-agent").chars().take(500).collect(),
            secure: cfg.secure.unwrap_or_else(|| {
                header("x-forwarded-proto") == "https" || req.uri().scheme_str() == Some("https")
            }),
            viewer_only: header("x-viewer-only").eq_ignore_ascii_case("true"),
            proxy,
            key: cookie(headers, ta_scope::SESSION_COOKIE),
            marker: cookie(headers, "oidc_session").is_some(),
        }
    }
}
