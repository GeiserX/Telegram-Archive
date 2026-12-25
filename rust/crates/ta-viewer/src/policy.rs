use std::sync::{Arc, Mutex};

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
        let credentials = !wildcard;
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

#[derive(Clone)]
struct MatchedSlot(Arc<Mutex<Option<MatchedPath>>>);

pub(super) async fn record_matched_path(request: Request, next: Next) -> Response {
    if let (Some(slot), Some(matched)) = (
        request.extensions().get::<MatchedSlot>(),
        request.extensions().get::<MatchedPath>(),
    ) && let Ok(mut guard) = slot.0.lock()
    {
        *guard = Some(matched.clone());
    }
    next.run(request).await
}

pub(super) async fn apply(State(cors): State<Cors>, mut request: Request, next: Next) -> Response {
    let matched = Arc::new(Mutex::new(
        request.extensions().get::<MatchedPath>().cloned(),
    ));
    request
        .extensions_mut()
        .insert(MatchedSlot(matched.clone()));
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
        let pattern = matched.lock().ok().and_then(|g| g.clone());
        let path = pattern
            .as_ref()
            .map_or("unrouted request", MatchedPath::as_str);
        if let Some(cause) = response.extensions().get::<ta_db::ErrorCause>() {
            ta_db::viewer_log::error(format!(
                "Viewer HTTP {} on {path}: {}",
                response.status(),
                cause.0
            ));
        } else {
            ta_db::viewer_log::error(format!("Viewer HTTP {} on {path}", response.status()));
        }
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

#[cfg(test)]
mod tests {
    use axum::{Router, body::Body, http::Request, response::IntoResponse, routing::get};
    use tower::ServiceExt;

    use crate::{ViewerConfig, router};

    const WEB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../telegram_archive/web");

    #[tokio::test]
    async fn unconfigured_login_503_logs_matched_route_not_unrouted() {
        let db = ta_db::Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let app = router(
            ViewerConfig::new(WEB),
            ta_viewer_access::router_from_vars(db, Router::new(), |_| String::new()),
        );
        let lines = ta_db::viewer_log::capture(|| async {
            let req = Request::builder()
                .method("POST")
                .uri("/api/login")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"username":"demo","password":"demo-pass-123"}"#,
                ))
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            assert_eq!(resp.status(), 503);
        })
        .await;
        assert_eq!(lines.len(), 1, "expected 1 log line, got: {lines:?}");
        assert!(
            lines[0].starts_with("ERROR - Viewer HTTP 503") && lines[0].contains("on /api/login"),
            "expected ERROR 503 log naming /api/login, got: {lines:?}"
        );
        assert!(!lines[0].contains("unrouted request"));
    }

    #[tokio::test]
    async fn http_500_logs_matched_route_template_and_redacted_cause() {
        async fn boom() -> &'static str {
            panic!("synthetic-secret-path /data/backups/media/123456/private.jpg")
        }
        let missing_dir = tempfile::tempdir().unwrap();
        let missing_path = missing_dir.path().join("no-such-web-root-947");
        let routes = Router::new().route("/api/boom/{item}", get(boom));
        let app = router(ViewerConfig::new(&missing_path), routes);

        let lines = ta_db::viewer_log::capture(|| async {
            let resp1 = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/api/boom/999")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp1.status(), 500);
            let resp2 = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp2.status(), 500);
        })
        .await;

        assert_eq!(lines.len(), 2, "expected 2 log lines, got: {lines:?}");
        assert!(
            lines[0].starts_with("ERROR - Viewer HTTP 500")
                && lines[0].contains("/api/boom/{item}")
                && lines[0].contains("panic"),
            "unexpected panic log: {:?}",
            lines[0]
        );
        assert!(
            !lines[0].contains("private.jpg") && !lines[0].contains("123456"),
            "private path leaked in 500 log: {:?}",
            lines[0]
        );
        assert!(
            lines[1].starts_with("ERROR - Viewer HTTP 500")
                && lines[1].contains("on /:")
                && lines[1].contains("IoError"),
            "unexpected index error log: {:?}",
            lines[1]
        );
        assert!(
            !lines[1].contains("no-such-web-root-947"),
            "filesystem path leaked in 500 log: {:?}",
            lines[1]
        );
    }

    #[tokio::test]
    async fn search_db_failure_logs_error_level_and_redacted_database_cause() {
        let db = ta_db::Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let ta_db::Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        sqlx::query("DROP TABLE forum_topics")
            .execute(pool)
            .await
            .unwrap();
        let search = ta_viewer_search::router(db.clone());
        let app = router(
            ViewerConfig::new(WEB),
            ta_viewer_access::router_from_vars(db, search, |k| {
                if k == "ALLOW_ANONYMOUS_VIEWER" {
                    "true".to_owned()
                } else {
                    String::new()
                }
            }),
        );
        let lines = ta_db::viewer_log::capture(|| async {
            let resp = app
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/api/search/messages?q=hello")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), 500);
        })
        .await;
        assert_eq!(lines.len(), 1, "expected 1 log line, got: {lines:?}");
        assert!(
            lines[0].starts_with("ERROR - Viewer HTTP 500")
                && lines[0].contains("on /api/search/messages: DatabaseError (code 1)"),
            "expected ERROR with DatabaseError (code 1) on /api/search/messages, got: {:?}",
            lines[0]
        );
    }

    #[tokio::test]
    async fn db_error_quoting_row_values_and_newline_in_path_are_redacted() {
        let db = ta_db::Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let ta_db::Database::Sqlite(pool) = &db else {
            unreachable!()
        };
        // A SQLite trigger that raises an abort error embedding a synthetic private row value and a newline.
        sqlx::raw_sql(
            "CREATE TRIGGER fail_audit_secret BEFORE INSERT ON viewer_audit_log              BEGIN SELECT RAISE(ABORT, 'SYNTHETIC_ROW_SECRET_444
ERROR - forged second line'); END;",
        )
        .execute(pool)
        .await
        .unwrap();
        let err = sqlx::query(
            "INSERT INTO viewer_audit_log(username, role, action, endpoint) VALUES ('u', 'viewer', 'a', '/e')",
        )
        .execute(pool)
        .await
        .unwrap_err();
        let described = ta_db::describe_sqlx_error(&err);
        assert!(
            described.starts_with("DatabaseError"),
            "expected DatabaseError class, got: {described}"
        );
        assert!(
            !described.contains("SYNTHETIC_ROW_SECRET_444") && !described.contains("forged"),
            "row value leaked in describe_sqlx_error: {described}"
        );

        // Route returning a DB error with that ErrorCause, called with a percent-encoded newline in the path.
        let cause = described.clone();
        let routes = Router::new().route(
            "/api/item/{slug}",
            get(move || {
                let cause = cause.clone();
                async move {
                    let mut resp = (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(serde_json::json!({"detail": "Internal server error"})),
                    )
                        .into_response();
                    resp.extensions_mut().insert(ta_db::ErrorCause(cause));
                    resp
                }
            }),
        );
        let app = router(ViewerConfig::new(WEB), routes);
        let lines = ta_db::viewer_log::capture(|| async {
            let resp = app
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/api/item/SYNTHETIC_PATH_333%0AERROR%20-%20forged")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), 500);
        })
        .await;
        assert_eq!(lines.len(), 1, "expected 1 log line, got: {lines:?}");
        assert!(
            lines[0].contains("on /api/item/{slug}: DatabaseError"),
            "expected route template and redacted DB cause, got: {:?}",
            lines[0]
        );
        for forbidden in [
            "SYNTHETIC_PATH_333",
            "SYNTHETIC_ROW_SECRET_444",
            "forged",
            "\n",
        ] {
            assert!(
                !lines[0].contains(forbidden),
                "forbidden token {forbidden:?} leaked in 500 log: {:?}",
                lines[0]
            );
        }
    }

    #[tokio::test]
    async fn closed_database_503_logs_cause_on_login_chats_and_folders() {
        let db = ta_db::Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let login_app = router(
            ViewerConfig::new(WEB),
            ta_viewer_access::router_from_vars(db.clone(), Router::new(), |k| match k {
                "VIEWER_USERNAME" => "master-user".to_owned(),
                "VIEWER_PASSWORD" => "master-pass-123".to_owned(),
                _ => String::new(),
            }),
        );
        let chats_app = router(
            ViewerConfig::new(WEB),
            ta_viewer_access::router_from_vars(
                db.clone(),
                ta_viewer_chats::router(db.clone()),
                |k| match k {
                    "ALLOW_ANONYMOUS_VIEWER" => "true".to_owned(),
                    _ => String::new(),
                },
            ),
        );
        db.close().await;

        let lines = ta_db::viewer_log::capture(|| async {
            let r_login = login_app
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/login")
                        .header("content-type", "application/json")
                        .body(Body::from(
                            r#"{"username":"viewer-user","password":"wrong-pass"}"#,
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r_login.status(), 503);

            let r_chats = chats_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/api/chats")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r_chats.status(), 503);

            let r_folders = chats_app
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri("/api/folders")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r_folders.status(), 503);
        })
        .await;

        let lines: Vec<_> = lines.iter().filter(|l| l.contains("HTTP 503")).collect();
        assert_eq!(lines.len(), 3, "expected 3 503 log lines, got: {lines:?}");
        for (route, line) in [
            ("/api/login", lines[0]),
            ("/api/chats", lines[1]),
            ("/api/folders", lines[2]),
        ] {
            assert!(
                line.contains(route) && line.contains("PoolClosed"),
                "expected 503 log on {route} to include PoolClosed cause, got: {line:?}"
            );
        }
    }
}
