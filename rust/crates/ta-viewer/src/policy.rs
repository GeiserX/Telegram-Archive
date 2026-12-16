use std::sync::Arc;

use axum::{
    extract::{MatchedPath, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header::*},
    middleware::Next,
    response::{IntoResponse, Response},
};

const CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline' 'unsafe-eval'; \
    style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; \
    connect-src 'self'; font-src 'self'";
const METHODS: &str = "GET, POST, PUT, DELETE";

#[derive(Clone)]
pub(super) struct Cors {
    origins: Arc<[String]>,
    wildcard: bool,
    credentials: bool,
}

impl Cors {
    pub fn new(raw: &str) -> Self {
        let origins: Arc<[String]> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        let wildcard = origins.iter().any(|s| s == "*");
        let credentials = !wildcard || origins.len() != 1;
        Self {
            origins,
            wildcard,
            credentials,
        }
    }

    fn allows(&self, origin: &HeaderValue) -> bool {
        self.wildcard
            || self
                .origins
                .iter()
                .any(|s| s.as_bytes() == origin.as_bytes())
    }

    fn add_origin(&self, headers: &mut HeaderMap, origin: &HeaderValue) {
        if self.credentials {
            headers.insert(
                ACCESS_CONTROL_ALLOW_CREDENTIALS,
                HeaderValue::from_static("true"),
            );
        }
        if self.allows(origin) {
            let value = if self.credentials {
                origin.clone()
            } else {
                HeaderValue::from_static("*")
            };
            headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, value);
        }
    }

    // Match the framework's diagnostics and cache keys, including denied preflights.
    fn preflight(
        &self,
        request: &HeaderMap,
        origin: &HeaderValue,
        method: &HeaderValue,
    ) -> Response {
        let mut failures = Vec::new();
        if !self.allows(origin) {
            failures.push("origin");
        }
        if !METHODS.split(", ").any(|m| method == m) {
            failures.push("method");
        }
        if request.contains_key("access-control-request-private-network") {
            failures.push("private-network");
        }
        let mut response = if failures.is_empty() {
            "OK".into_response()
        } else {
            (
                StatusCode::BAD_REQUEST,
                format!("Disallowed CORS {}", failures.join(", ")),
            )
                .into_response()
        };
        let headers = response.headers_mut();
        self.add_origin(headers, origin);
        headers.insert(VARY, HeaderValue::from_static("Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network"));
        headers.insert(
            ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static(METHODS),
        );
        headers.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
        if let Some(requested) = request.get(ACCESS_CONTROL_REQUEST_HEADERS) {
            headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, requested.clone());
        }
        response
    }
}

pub(super) async fn apply(State(cors): State<Cors>, request: Request, next: Next) -> Response {
    let pattern = request.extensions().get::<MatchedPath>().cloned();
    let headers = request.headers();
    let origin = headers.get(ORIGIN);
    let mut response = if request.method() == Method::OPTIONS
        && let (Some(origin), Some(method)) = (origin, headers.get(ACCESS_CONTROL_REQUEST_METHOD))
    {
        cors.preflight(headers, origin, method)
    } else {
        let origin = origin.cloned();
        let mut response = next.run(request).await;
        let headers = response.headers_mut();
        headers.append(VARY, HeaderValue::from_static("Origin"));
        if let Some(origin) = origin {
            cors.add_origin(headers, &origin);
        }
        response
    };
    if response.status().is_server_error() {
        let path = pattern
            .as_ref()
            .map_or("unrouted request", MatchedPath::as_str);
        eprintln!("Viewer HTTP {} on {path}", response.status());
    }
    let headers = response.headers_mut();
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("SAMEORIGIN"));
    headers.insert(
        REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    response
}
