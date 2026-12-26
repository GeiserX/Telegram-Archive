use std::{fs, path::Path};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{Request, response::Parts},
    routing::get,
};
use serde_json::{Value, json};
use ta_viewer::{DatabaseProbe, ViewerConfig, ViewerError, router};
use tempfile::TempDir;
use tower::ServiceExt;

const WEB: &str = "../../../web";

fn app(config: ViewerConfig) -> Router {
    router(config, Router::new())
}

fn fixture() -> TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("templates")).unwrap();
    fs::write(
        root.path().join("templates/index.html"),
        "__VIEWER_DEFAULT_THEME__|__VIEWER_CHAT_BACKGROUND__|__VIEWER_MEDIA_OPEN__",
    )
    .unwrap();
    fs::create_dir(root.path().join("static")).unwrap();
    fs::write(root.path().join("static/sw.js"), b"0123456789").unwrap();
    root
}

async fn request(
    app: &Router,
    method: &str,
    uri: &str,
    headers: &[(&str, &str)],
) -> (Parts, Bytes) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "example.invalid");
    for &(key, value) in headers {
        request = request.header(key, value);
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    (parts, to_bytes(body, 8 * 1024 * 1024).await.unwrap())
}

fn json_body(bytes: &Bytes) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

fn security(parts: &Parts) {
    assert_eq!(parts.headers["x-content-type-options"], "nosniff");
    assert_eq!(parts.headers["x-frame-options"], "SAMEORIGIN");
    assert_eq!(
        parts.headers["referrer-policy"],
        "strict-origin-when-cross-origin"
    );
    assert_eq!(
        parts.headers["content-security-policy"],
        "default-src 'self'; script-src 'self' 'unsafe-inline' 'unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'; font-src 'self'"
    );
}

#[tokio::test]
async fn page_matches_repository_template_with_all_replacements() {
    let mut config = ViewerConfig::new(WEB);
    config.theme = "  DarK ".into();
    config.background = " 1_WALL-photo.jpg ".into();
    config.open_path = true;
    let (parts, body) = request(&app(config), "GET", "/?theme=custom&chat=sample", &[]).await;
    assert_eq!(parts.status, 200);
    security(&parts);
    assert_eq!(parts.headers["content-type"], "text/html; charset=utf-8");
    assert_eq!(
        parts.headers["cache-control"],
        "no-store, no-cache, must-revalidate"
    );
    let expected = fs::read_to_string(Path::new(WEB).join("templates/index.html")).unwrap()
        .replace("__VIEWER_DEFAULT_THEME__", "dark")
        .replace("__VIEWER_CHAT_BACKGROUND__", "--viewer-chat-background: url('/static/1_WALL-photo.jpg'); --viewer-chat-tint: linear-gradient(rgb(var(--tg-n950) / 0.55), rgb(var(--tg-n950) / 0.55)); --tg-wall-pattern: none; --tg-wall-gradient: none; --tg-service-bg: rgb(var(--tg-sidebar)); --tg-service-fg: rgb(var(--tg-text)); --tg-float-pill-bg: rgb(var(--tg-sidebar));")
        .replace("__VIEWER_MEDIA_OPEN__", r#"{"file": false, "path": true}"#);
    assert_eq!(body, expected);
    // A token the viewer does not fill would reach the reader as it is.
    let left: Vec<&str> = expected
        .split("__")
        .map(|name| name.trim_start_matches('_'))
        .filter(|name| name.len() > 1 && name.starts_with(|c: char| c.is_ascii_uppercase()))
        .filter(|name| {
            name.chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        })
        .collect();
    assert_eq!(left, Vec::<&str>::new());
}

#[tokio::test]
async fn page_rejects_invalid_slugs_and_filenames() {
    let root = fixture();
    for (theme, name) in [
        ("ab", ".hidden"),
        ("blue2", "../asset.png"),
        ("abc-def", "a b"),
        ("abcdefghijklmnopq", &"a".repeat(129)),
        ("abc'", "x)"),
        ("écru", "é.png"),
    ] {
        let mut config = ViewerConfig::new(root.path());
        config.theme = theme.into();
        config.background = name.into();
        config.open_file = true;
        let (parts, body) = request(&app(config), "GET", "/", &[]).await;
        assert_eq!(parts.status, 200);
        assert_eq!(body, r#"||{"file": true, "path": false}"#);
    }
}

#[tokio::test]
async fn repository_assets_are_served_verbatim() {
    let app = app(ViewerConfig::new(WEB));
    let mut dirs = vec![Path::new(WEB).join("static")];
    let mut count = 0;
    while let Some(dir) = dirs.pop() {
        for item in fs::read_dir(dir).unwrap() {
            let path = item.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            // A URL takes `/` between parts, also on Windows.
            let segments: Vec<_> = path
                .strip_prefix(WEB)
                .unwrap()
                .iter()
                .map(|part| part.to_str().unwrap())
                .collect();
            let uri = format!("/{}", segments.join("/"));
            let (parts, body) = request(&app, "GET", &uri, &[]).await;
            assert_eq!(parts.status, 200, "{uri}");
            assert_eq!(parts.headers["content-length"], body.len().to_string());
            assert_eq!(body, fs::read(&path).unwrap(), "{uri}");
            count += 1;
        }
    }
    assert!(count >= 23);
}

#[tokio::test]
async fn worker_and_static_have_distinct_scope_and_cache_behavior() {
    let root = fixture();
    let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    fs::File::options()
        .write(true)
        .open(root.path().join("static/sw.js"))
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let app = app(ViewerConfig::new(root.path()));
    let (worker, bytes) = request(&app, "GET", "/sw.js", &[("if-none-match", "*")]).await;
    assert_eq!(worker.status, 200);
    assert_eq!(worker.headers["service-worker-allowed"], "/");
    assert_eq!(worker.headers["content-type"], "application/javascript");
    assert_eq!(bytes, "0123456789");
    let (head, body) = request(&app, "HEAD", "/static/sw.js", &[]).await;
    assert_eq!(head.status, 200);
    assert!(body.is_empty());
    assert_eq!(head.headers["content-length"], "10");
    assert_eq!(
        head.headers["content-type"],
        "text/javascript; charset=utf-8"
    );
    assert!(!head.headers.contains_key("service-worker-allowed"));
    let tag = head.headers["etag"].to_str().unwrap();
    // Python FileResponse on the ten-byte fixture at this modification time.
    assert_eq!(tag, r#""0f134b9d66a9d3b04370ee502d145b2d""#);
    assert_eq!(tag, worker.headers["etag"]);
    let date = head.headers["last-modified"].to_str().unwrap();
    assert_eq!(date, "Tue, 14 Nov 2023 22:13:20 GMT");
    let weak = format!(r#""other", W/{tag}"#);
    for headers in [
        vec![("if-none-match", "*")],
        vec![("if-modified-since", date)],
        vec![("if-none-match", weak.as_str())],
    ] {
        let (parts, body) = request(&app, "GET", "/static/sw.js", &headers).await;
        assert_eq!(parts.status, 304);
        assert_eq!(parts.headers["etag"], tag);
        assert!(!parts.headers.contains_key("content-type"));
        assert!(body.is_empty());
    }
    let (parts, _) = request(
        &app,
        "GET",
        "/static/sw.js",
        &[("if-none-match", "different"), ("if-modified-since", date)],
    )
    .await;
    assert_eq!(parts.status, 200);
}

#[tokio::test]
async fn file_ranges_and_errors() {
    let root = fixture();
    let app = app(ViewerConfig::new(root.path()));
    for path in ["/static/sw.js", "/sw.js"] {
        for (range, expected) in [
            ("bytes=2-4", "234"),
            ("bytes=-2", "89"),
            ("bytes=7-", "789"),
            ("bytes=1-2,3-4", "1234"),
        ] {
            let (parts, body) = request(&app, "GET", path, &[("range", range)]).await;
            assert_eq!(parts.status, 206);
            assert_eq!(parts.headers["content-length"], expected.len().to_string());
            assert_eq!(body, expected);
        }
        let (parts, body) = request(
            &app,
            "GET",
            path,
            &[("range", "bytes=2-3"), ("if-range", "different")],
        )
        .await;
        assert_eq!(parts.status, 200);
        assert_eq!(body, "0123456789");
        let (parts, body) = request(&app, "GET", path, &[("range", "bytes=0-0,8-9")]).await;
        assert_eq!(parts.status, 206);
        assert_eq!(parts.headers["content-length"], body.len().to_string());
        let text = std::str::from_utf8(&body).unwrap();
        assert!(text.contains("Content-Range: bytes 0-0/10\r\n\r\n0\r\n"));
        assert!(text.contains("Content-Range: bytes 8-9/10\r\n\r\n89\r\n"));
        let (parts, _) = request(&app, "GET", path, &[("range", "bytes=10-")]).await;
        assert_eq!(parts.status, 416);
        assert_eq!(parts.headers["content-range"], "bytes */10");
        let (parts, body) = request(&app, "GET", path, &[("range", "bytes=4-1")]).await;
        assert_eq!(parts.status, 400);
        assert_eq!(body, "Range header: start must be less than end");
    }
}

#[tokio::test]
async fn missing_resources_have_no_fallback_page() {
    let root = tempfile::tempdir().unwrap();
    let app = app(ViewerConfig::new(root.path()));
    for (uri, status, detail) in [
        ("/", 500, "Internal server error"),
        ("/sw.js", 404, "Service worker not found"),
        ("/static", 404, "Not Found"),
        ("/api/chats", 404, "Not Found"),
    ] {
        let (parts, body) = request(&app, "GET", uri, &[]).await;
        assert_eq!(parts.status, status);
        assert_eq!(json_body(&body), json!({"detail":detail}));
    }
}

#[tokio::test]
async fn static_mount_stays_inside_public_directory() {
    let root = fixture();
    let app = app(ViewerConfig::new(root.path()));
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        root.path().join("templates/index.html"),
        root.path().join("static/link"),
    )
    .unwrap();
    for path in [
        "/static/",
        "/static/missing",
        "/static/link",
        "/static/%2E%2E/templates/index.html",
        "/static/%00",
    ] {
        let (parts, body) = request(&app, "GET", path, &[]).await;
        security(&parts);
        assert_eq!(parts.status, 404);
        assert_eq!(json_body(&body), json!({"detail":"Not Found"}));
    }
}

#[tokio::test]
async fn methods_and_slash_redirects() {
    let root = fixture();
    let app = app(ViewerConfig::new(root.path()));
    for path in ["/", "/sw.js", "/api/health"] {
        for method in ["HEAD", "OPTIONS", "POST"] {
            let (parts, body) = request(&app, method, path, &[]).await;
            security(&parts);
            assert_eq!(parts.status, 405);
            assert_eq!(parts.headers["allow"], "GET");
            if method == "HEAD" {
                assert!(body.is_empty());
            } else {
                assert_eq!(json_body(&body), json!({"detail":"Method Not Allowed"}));
            }
        }
    }
    let (parts, _) = request(&app, "POST", "/static/missing", &[]).await;
    assert_eq!(parts.status, 405);
    assert_eq!(parts.headers["allow"], "GET, HEAD");
    for (path, target) in [
        ("/static", "/static/"),
        ("/api/health/?a=b", "/api/health?a=b"),
        ("/docs/", "/docs"),
    ] {
        let (parts, body) = request(&app, "GET", path, &[]).await;
        assert_eq!(parts.status, 307);
        assert_eq!(parts.headers["location"], target);
        assert!(body.is_empty());
    }
}

/// The whole route list of 9.x: any method, no login, the query unchanged.
#[tokio::test]
async fn every_documented_path_redirects_without_its_slash() {
    let app = app(ViewerConfig::new(WEB));
    let (_, body) = request(&app, "GET", "/openapi.json", &[]).await;
    let schema = json_body(&body);
    let mut seen = 0;
    for (path, operations) in schema["paths"].as_object().unwrap() {
        if path == "/" {
            continue;
        }
        let path: Vec<_> = path
            .split('/')
            .map(|part| if part.starts_with('{') { "7" } else { part })
            .collect();
        let path = path.join("/");
        let methods = operations.as_object().unwrap().keys();
        for method in methods.map(String::as_str).chain(["patch"]) {
            for (slashes, query) in [("/", ""), ("//", ""), ("/", "?limit=5&q=a%20b")] {
                let from = format!("{path}{slashes}{query}");
                let (parts, body) = request(&app, &method.to_uppercase(), &from, &[]).await;
                assert_eq!(parts.status, 307, "{method} {from}");
                assert_eq!(parts.headers["location"], format!("{path}{query}"));
                assert!(body.is_empty());
                security(&parts);
            }
        }
        seen += operations.as_object().unwrap().len();
    }
    assert_eq!(seen, 62);
}

/// The redirect answers before the login check, as in 9.x.
#[tokio::test]
async fn a_slash_redirects_without_a_login() {
    let db = ta_db::Database::connect("sqlite::memory:").await.unwrap();
    db.migrate().await.unwrap();
    let chats = Router::new().route("/api/chats", get(|| async { "chats" }));
    let routes = ta_viewer_access::router_from_vars(db, chats, |name| match name {
        "VIEWER_USERNAME" => "owner".into(),
        "VIEWER_PASSWORD" => "synthetic".into(),
        _ => String::new(),
    });
    let app = router(ViewerConfig::new(WEB), routes);
    let (parts, _) = request(&app, "GET", "/api/chats", &[]).await;
    assert_eq!(parts.status, 401);
    let (parts, _) = request(&app, "GET", "/api/chats/", &[]).await;
    assert_eq!(parts.status, 307);
    assert_eq!(parts.headers["location"], "/api/chats");
}

/// A redirect of one of these would send the browser to another server.
#[tokio::test]
async fn unknown_paths_with_a_slash_stay_missing() {
    let app = app(ViewerConfig::new(WEB));
    for path in [
        "//",
        "//?q=1",
        "//other.host/",
        "//other.host//",
        "//other.host/api/chats/",
        "/\\other.host/",
        "/%2Fother.host/",
        "/%5Cother.host/",
        "/missing/",
        "/api/",
        "/api/chats/7/missing/",
        "/api//chats/",
        "/api/chats//messages/",
        "/api/chats",
    ] {
        let (parts, body) = request(&app, "GET", path, &[]).await;
        assert_eq!(parts.status, 404, "{path}");
        assert!(!parts.headers.contains_key("location"), "{path}");
        assert_eq!(json_body(&body), json!({"detail":"Not Found"}));
    }
}

#[tokio::test]
async fn cors_defaults_and_explicit_lists_apply_even_on_errors() {
    let mut config = ViewerConfig::new(WEB);
    let origin = "https://example.invalid";
    let headers = [
        ("origin", origin),
        ("access-control-request-method", "PUT"),
        ("access-control-request-headers", "X-Example, Content-Type"),
    ];
    let (parts, body) = request(
        &app(ViewerConfig::new(WEB)),
        "OPTIONS",
        "/unregistered",
        &headers,
    )
    .await;
    security(&parts);
    assert_eq!(parts.status, 200);
    assert_eq!(body, "OK");
    assert_eq!(parts.headers["access-control-allow-origin"], "*");
    assert!(
        !parts
            .headers
            .contains_key("access-control-allow-credentials")
    );
    assert_eq!(
        parts.headers["access-control-allow-methods"],
        "GET, POST, PUT, DELETE"
    );
    assert_eq!(
        parts.headers["access-control-allow-headers"],
        "X-Example, Content-Type"
    );
    assert_eq!(parts.headers["access-control-max-age"], "600");

    config.cors_origins = format!(" , https://other.invalid, {origin} ,");
    let app = app(config);
    let (parts, _) = request(&app, "GET", "/missing", &headers).await;
    security(&parts);
    assert_eq!(parts.status, 404);
    assert_eq!(parts.headers["access-control-allow-origin"], origin);
    assert_eq!(parts.headers["access-control-allow-credentials"], "true");
    assert_eq!(parts.headers["vary"], "Origin");
    let (parts, body) = request(
        &app,
        "OPTIONS",
        "/api/health",
        &[
            ("origin", "https://unknown.invalid"),
            ("access-control-request-method", "PATCH"),
            ("access-control-request-private-network", "true"),
        ],
    )
    .await;
    security(&parts);
    assert_eq!(parts.status, 400);
    assert_eq!(body, "Disallowed CORS origin, method, private-network");
    assert!(!parts.headers.contains_key("access-control-allow-origin"));
}

#[tokio::test]
async fn health_counts_chats_and_recovers_after_schema_is_created() {
    let root = fixture();
    let mut config = ViewerConfig::new(root.path());
    let (parts, body) = request(
        &app(ViewerConfig::new(root.path())),
        "GET",
        "/api/health",
        &[],
    )
    .await;
    assert_eq!(parts.status, 200);
    assert_eq!(json_body(&body), json!({"status":"ok"}));
    let file = root.path().join("archive.db");
    fs::File::create(&file).unwrap();
    config.database =
        Some(DatabaseProbe::from_url(&format!("sqlite+aiosqlite:///{}", file.display())).unwrap());
    let app = app(config);
    let (parts, body) = request(&app, "GET", "/api/health", &[]).await;
    security(&parts);
    assert_eq!(parts.status, 503);
    assert_eq!(
        json_body(&body),
        json!({"status":"degraded","database":"unreachable"})
    );
    let pool =
        sqlx::SqlitePool::connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&file))
            .await
            .unwrap();
    sqlx::query("CREATE TABLE chats (id INTEGER)")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let (parts, body) = request(&app, "GET", "/api/health", &[]).await;
    assert_eq!(parts.status, 200);
    assert_eq!(
        json_body(&body),
        json!({"status":"ok","database":"connected"})
    );
}

#[tokio::test]
async fn framework_documents_only_mounted_operations() {
    let app = app(ViewerConfig::new(WEB));
    for uri in ["/docs", "/docs/oauth2-redirect", "/redoc", "/openapi.json"] {
        let (parts, body) = request(&app, "GET", uri, &[]).await;
        assert_eq!(parts.status, 200);
        security(&parts);
        let (head, empty) = request(&app, "HEAD", uri, &[]).await;
        assert_eq!(head.status, 200);
        assert!(empty.is_empty());
        assert_eq!(head.headers["content-length"], body.len().to_string());
        if uri == "/openapi.json" {
            let schema = json_body(&body);
            assert_eq!(schema["info"]["version"], ta_viewer::APP_VERSION);
            assert_eq!(schema["paths"].as_object().unwrap().len(), 57);
            for path in ["/", "/sw.js", "/api/health"] {
                assert!(schema["paths"][path]["get"]["operationId"].is_string());
            }
            let login_req = &schema["paths"]["/api/login"]["post"]["requestBody"];
            assert_eq!(login_req["required"], true);
            let props = &login_req["content"]["application/json"]["schema"]["properties"];
            assert_eq!(props["username"]["type"], "string");
            assert_eq!(props["password"]["type"], "string");
        } else {
            assert_eq!(parts.headers["content-type"], "text/html; charset=utf-8");
            assert!(!body.is_empty());
        }
    }
}

#[tokio::test]
async fn integrated_handlers_get_common_errors() {
    async fn fail() -> &'static str {
        panic!("synthetic failure")
    }
    let routes = Router::new().route("/failure", get(fail)).route(
        "/database",
        get(|| async { ViewerError::DatabaseUnavailable }),
    );
    let mut config = ViewerConfig::new(WEB);
    config.cors_origins = "https://allowed.example".into();
    let app = router(config, routes);
    for (path, status, detail) in [
        ("/failure", 500, "Internal server error"),
        ("/database", 503, "Database temporarily unavailable"),
    ] {
        let (parts, body) =
            request(&app, "GET", path, &[("origin", "https://allowed.example")]).await;
        assert_eq!(parts.status, status);
        assert_eq!(
            parts.headers["access-control-allow-origin"],
            "https://allowed.example"
        );
        assert_eq!(json_body(&body), json!({"detail":detail}));
    }
}

#[test]
fn invalid_launch_settings_fail_without_disclosing_values() {
    // The port is read before the database URL.
    let database = "Invalid DATABASE_URL (percent-encode @ / ? # in the password)";
    for (port, expected) in [
        ("invalid-port", "Invalid VIEWER_PORT"),
        ("8000", database),
        ("", database),
        (" \t", database),
    ] {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_telegram-archive-viewer"))
            .env_clear()
            .env("VIEWER_PORT", port)
            .env("DATABASE_URL", "invalid-scheme://example.invalid/archive")
            .output()
            .unwrap();
        assert!(!result.status.success());
        let err = String::from_utf8(result.stderr).unwrap();
        let end = format!(" - telegram_archive.web.main - ERROR - {expected}");
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(err.trim_end().ends_with(&end), "{err}");
    }
}

#[tokio::test]
async fn static_assets_follow_rfc9110_ranges_and_handle_pre_epoch_mtime() {
    let root = fixture();
    let app = app(ViewerConfig::new(root.path()));

    // Unknown range unit is ignored per RFC 9110 §14.2 -> 200 full asset.
    let (parts, body) = request(&app, "GET", "/static/sw.js", &[("range", "items=0-0")]).await;
    assert_eq!(parts.status, 200);
    assert_eq!(body, &b"0123456789"[..]);

    // HEAD ignores Range per RFC 9110 §14.2 -> 200 with full Content-Length.
    let (parts, body) = request(&app, "HEAD", "/static/sw.js", &[("range", "bytes=0-0")]).await;
    assert_eq!(parts.status, 200);
    assert_eq!(parts.headers["content-length"], "10");
    assert!(body.is_empty());

    // Mixed satisfiable + unsatisfiable byte-range set returns 206 with the satisfiable member.
    let (parts, body) = request(
        &app,
        "GET",
        "/static/sw.js",
        &[("range", "bytes=0-0,20-30")],
    )
    .await;
    assert_eq!(parts.status, 206);
    assert_eq!(parts.headers["content-range"], "bytes 0-0/10");
    assert_eq!(body, &b"0"[..]);

    // Unsatisfiable-only range still returns 416.
    let (parts, _) = request(&app, "GET", "/static/sw.js", &[("range", "bytes=20-30")]).await;
    assert_eq!(parts.status, 416);

    // Pre-epoch mtime (1969-12-31) serves 200 instead of 500.
    let old_file = root.path().join("static/old.txt");
    fs::write(&old_file, b"vintage").unwrap();
    let f = fs::File::options().write(true).open(&old_file).unwrap();
    let pre_epoch = std::time::UNIX_EPOCH - std::time::Duration::from_secs(86_400);
    f.set_modified(pre_epoch).unwrap();
    let (parts, body) = request(&app, "GET", "/static/old.txt", &[]).await;
    assert_eq!(parts.status, 200);
    assert_eq!(body, &b"vintage"[..]);
}

#[tokio::test]
async fn probe_accepts_all_sqlite_url_forms_and_mixed_cors_wildcard_disables_credentials() {
    assert!(DatabaseProbe::from_url("sqlite::memory:").is_ok());
    assert!(DatabaseProbe::from_url("sqlite+aiosqlite::memory:").is_ok());
    assert!(DatabaseProbe::from_url("sqlite://relative.db").is_ok());
    assert!(DatabaseProbe::from_url("sqlite:///relative.db").is_ok());

    let mut cfg = ViewerConfig::new(WEB);
    cfg.cors_origins = "*, https://allowed.example".into();
    let (parts, _) = request(
        &app(cfg),
        "GET",
        "/api/health",
        &[("origin", "https://unlisted.example")],
    )
    .await;
    assert_eq!(parts.headers["access-control-allow-origin"], "*");
    assert!(
        !parts
            .headers
            .contains_key("access-control-allow-credentials")
    );
}

#[test]
fn postgres_viewer_startup_does_not_create_session_or_backup_dirs() {
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("readonly-data");
    fs::write(&blocker, b"not-a-dir").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_telegram-archive-viewer"))
        .env_clear()
        .env("PYTHON_DOTENV_DISABLED", "1")
        .env("DB_TYPE", "postgresql")
        .env("DATABASE_URL", "postgresql://127.0.0.1:1/telegram_backup")
        .env("BACKUP_PATH", blocker.join("backups"))
        .env("SESSION_DIR", blocker.join("session"))
        .env("VIEWER_HOST", "127.0.0.1")
        .env("VIEWER_PORT", "0")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Cannot open archive database"),
        "expected viewer to reach DB connect without creating capture/session dirs; stderr: {stderr}"
    );
    assert!(
        !stderr.contains("Invalid archive settings"),
        "viewer must not fail on unwritable session/backup dirs; stderr: {stderr}"
    );
}

#[tokio::test]
async fn openapi_declares_request_body_for_every_body_consuming_route() {
    // Discover every handler that reads a request body directly from the
    // ta-viewer* crate sources, rather than maintaining a manual list.
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut body_fns: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut routes: Vec<(String, String, String)> = Vec::new();
    let mut stack = vec![crates_dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if dir == crates_dir && !name.starts_with("ta-viewer") {
                    continue;
                }
                if name == "tests" {
                    continue;
                }
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs")
                && path.file_name().and_then(|n| n.to_str()) != Some("tests.rs")
            {
                let src = fs::read_to_string(&path).unwrap();
                let stem = path.file_stem().unwrap().to_str().unwrap().to_owned();
                let crate_name = path
                    .strip_prefix(crates_dir)
                    .unwrap()
                    .components()
                    .next()
                    .unwrap()
                    .as_os_str()
                    .to_str()
                    .unwrap()
                    .to_owned();
                // Find async fn declarations whose parameter list has `body: Bytes` or
                // whose body calls `payload(req)` (ta-viewer-access).
                for chunk in src.split("async fn ").skip(1) {
                    let Some(name_end) = chunk.find('(') else {
                        continue;
                    };
                    let fn_name = chunk[..name_end].trim();
                    let Some(sig_end) = chunk.find('{') else {
                        continue;
                    };
                    let sig = &chunk[name_end..sig_end];
                    let body_preview = &chunk[sig_end..chunk.len().min(sig_end + 800)];
                    if sig.contains("body: Bytes") || body_preview.contains("payload(req)") {
                        body_fns.insert(format!("{crate_name}::{stem}::{fn_name}"));
                        body_fns.insert(format!("{crate_name}::{fn_name}"));
                    }
                }
                // Find .route("/...", ... post(handler) / put(handler) / patch(handler))
                let mut rest = src.as_str();
                while let Some(idx) = rest.find(".route(") {
                    rest = &rest[idx + 7..];
                    let snippet = &rest[..rest.len().min(220)];
                    let Some(q1) = snippet.find('"') else {
                        continue;
                    };
                    let after_q1 = &snippet[q1 + 1..];
                    let Some(q2) = after_q1.find('"') else {
                        continue;
                    };
                    let route_path = after_q1[..q2].to_owned();
                    let tail = &after_q1[q2 + 1..];
                    for method in ["post", "put", "patch"] {
                        let needle = format!("{method}(");
                        if let Some(m) = tail.find(&needle) {
                            let h_start = &tail[m + needle.len()..];
                            if let Some(h_end) = h_start.find(')') {
                                let handler = h_start[..h_end].trim();
                                let key = if handler.contains("::") {
                                    format!("{crate_name}::{handler}")
                                } else {
                                    format!("{crate_name}::{stem}::{handler}")
                                };
                                routes.push((method.to_owned(), route_path.clone(), key));
                            }
                        }
                    }
                }
            }
        }
    }

    let (_, raw) = request(&app(ViewerConfig::new(WEB)), "GET", "/openapi.json", &[]).await;
    let spec = json_body(&raw);
    let paths = spec["paths"].as_object().unwrap();

    let mut checked = 0usize;
    let mut missing = Vec::new();
    for (method, path, key) in routes {
        if !body_fns.contains(&key) {
            continue;
        }
        let Some(op) = paths.get(&path).and_then(|p| p.get(&method)) else {
            continue;
        };
        checked += 1;
        if !op["requestBody"]["content"]["application/json"]["schema"].is_object() {
            missing.push(format!("{} {}", method.to_uppercase(), path));
        }
    }
    assert!(
        checked >= 10,
        "expected at least 10 body-consuming routes discovered from handlers, found {checked}"
    );
    assert!(
        missing.is_empty(),
        "OpenAPI operations missing requestBody: {missing:?}"
    );
}

#[tokio::test]
async fn docs_pages_load_only_csp_allowed_assets() {
    let router = app(ViewerConfig::new(WEB));
    for page in ["/docs", "/redoc"] {
        let (parts, body) = request(&router, "GET", page, &[]).await;
        assert_eq!(parts.status, 200, "{page}");
        security(&parts);
        let html = std::str::from_utf8(&body).unwrap();
        let mut urls = Vec::new();
        for attr in ["src=\"", "href=\""] {
            let mut rest = html;
            while let Some(idx) = rest.find(attr) {
                rest = &rest[idx + attr.len()..];
                if let Some(end) = rest.find('"') {
                    urls.push(&rest[..end]);
                }
            }
        }
        assert!(
            !urls.is_empty(),
            "{page} must reference script/style assets"
        );
        for url in urls {
            assert!(
                url.starts_with('/'),
                "{page} references external URL {url} blocked by self-only CSP"
            );
            let (asset_parts, asset_body) = request(&router, "GET", url, &[]).await;
            assert_eq!(asset_parts.status, 200, "{page} asset {url} must serve 200");
            assert!(
                !asset_body.is_empty(),
                "{page} asset {url} must be non-empty"
            );
        }
    }
}

// The real binary: the start check runs before the viewer answers, a
// clean stop leaves a record that the next start uses up, and a start after
// a killed process clears the stored push subscriptions.
#[cfg(unix)]
#[tokio::test]
async fn push_subscriptions_survive_only_a_clean_restart_of_the_binary() {
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
        sync::mpsc,
        time::Duration,
    };

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    let file = data.join("archive.db");
    // Kills and reaps the viewer if an assertion fails first.
    struct Viewer(Child);
    impl Drop for Viewer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let start = || {
        let mut viewer = Viewer(
            Command::new(env!("CARGO_BIN_EXE_telegram-archive-viewer"))
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", dir.path())
                .env("PYTHON_DOTENV_DISABLED", "1")
                .env("BACKUP_PATH", &data)
                .env("DATABASE_PATH", &file)
                .env("SESSION_DIR", dir.path().join("sessions"))
                .env("VIEWER_HOST", "127.0.0.1")
                .env("VIEWER_PORT", "0")
                .env("VIEWER_USERNAME", "sample-admin")
                .env("VIEWER_PASSWORD", "sample-password-0001")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let (tx, rx) = mpsc::channel();
        let stderr = viewer.0.stderr.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                // No backup ran on this archive, so the viewer warns that it
                // cannot verify the backup's database. Count the other lines.
                if line.contains(" - WARNING - The backup database location") {
                    continue;
                }
                let _ = tx.send(line);
            }
        });
        let mut lines = Vec::new();
        loop {
            let line = rx.recv_timeout(Duration::from_secs(120)).unwrap();
            let bound = line.contains(" - INFO - Viewer listening");
            lines.push(line);
            if bound {
                return (viewer, lines);
            }
        }
    };
    let stop = |mut viewer: Viewer, signal: &str| {
        let status = Command::new("kill")
            .args([signal, &viewer.0.id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
        viewer.0.wait().unwrap();
    };
    async fn count(file: &Path) -> i64 {
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(file);
        let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
        let count = sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM push_subscriptions) * 10
              + (SELECT COUNT(*) FROM metadata WHERE key = 'viewer_clean_stop')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        pool.close().await;
        count
    }

    let (child, _) = start();
    let options = sqlx::sqlite::SqliteConnectOptions::new().filename(&file);
    let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
    sqlx::raw_sql(
        "INSERT INTO viewer_accounts (username, password_hash, salt) VALUES ('reader', 'x', 'x');
         INSERT INTO push_subscriptions (endpoint, p256dh, auth, username)
         VALUES ('endpoint-1', 'k', 'a', 'reader');",
    )
    .execute(&pool)
    .await
    .unwrap();
    pool.close().await;
    stop(child, "-TERM");
    // One subscription, and the record.
    assert_eq!(count(&file).await, 11);

    // The push mode, the login mode and the address.
    let (child, lines) = start();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(count(&file).await, 10);
    stop(child, "-KILL");

    let (child, lines) = start();
    assert_eq!(lines.len(), 4, "{lines:?}");
    let cleared = " - telegram_archive.web.main - INFO - \
         Cleared 1 stored push subscriptions at start. \
         Browsers subscribe again when the app is opened.";
    let logged = lines.iter().any(|line| line.ends_with(cleared));
    assert!(logged, "{lines:?}");
    assert_eq!(count(&file).await, 0);

    // A download that is still open when the stop gives up on it does not make
    // the stop unclean. A change after the record still clears.
    let media = data.join("media/7");
    fs::create_dir_all(&media).unwrap();
    // Far more than the socket buffers hold, and sparse on disk.
    let big = fs::File::create(media.join("big.bin")).unwrap();
    big.set_len(256 << 20).unwrap();
    sql(
        &file,
        "INSERT INTO chats (account_id,id,ref,type,last_synced_message_id)
         VALUES (1,7,'room','private',0);
         INSERT INTO messages (account_id,chat_id,id,sender_id,date,text,is_outgoing,is_pinned)
         VALUES (1,7,1,7,'2024-01-02 12:00:00','synthetic',0,0);
         INSERT INTO media (account_id,chat_id,message_id,id,type,file_path,file_name,downloaded)
         VALUES (1,7,1,'big','document','7/big.bin','big.bin',1);",
    )
    .await;
    const SUBSCRIBE: &str = "INSERT INTO push_subscriptions (endpoint, p256dh, auth, username)
         VALUES ('endpoint-2', 'k', 'a', 'reader')";
    let stop_during_download = |child, lines: &[String]| {
        let address = lines.last().unwrap().rsplit(' ').next().unwrap();
        let download = open_download(address, "/media/room/1_document");
        let began = std::time::Instant::now();
        stop(child, "-TERM");
        // The stop did wait for the download and then went on without it.
        assert!(began.elapsed() >= Duration::from_secs(3));
        drop(download);
    };
    sql(&file, SUBSCRIBE).await;
    stop_during_download(child, &lines);
    assert_eq!(count(&file).await, 11);
    let (mut child, mut lines) = start();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(count(&file).await, 10);
    for change in [
        "UPDATE viewer_accounts SET password_hash = 'y' WHERE username = 'reader'",
        "UPDATE push_subscriptions SET auth = 'b'",
    ] {
        stop_during_download(child, &lines);
        assert_eq!(count(&file).await, 11);
        sql(&file, change).await;
        (child, lines) = start();
        assert_eq!(lines.len(), 4, "{change}: {lines:?}");
        assert_eq!(count(&file).await, 0, "{change}");
        sql(&file, SUBSCRIBE).await;
    }
    stop(child, "-TERM");
}

#[cfg(unix)]
async fn sql(file: &Path, sql: &'static str) {
    let options = sqlx::sqlite::SqliteConnectOptions::new().filename(file);
    let pool = sqlx::SqlitePool::connect_with(options).await.unwrap();
    sqlx::raw_sql(sql).execute(&pool).await.unwrap();
    pool.close().await;
}

/// Sign in, ask for `path` and read only the start of the answer.
#[cfg(unix)]
fn open_download(address: &str, path: &str) -> std::net::TcpStream {
    use std::io::{Read, Write};
    let mut head = [0; 4096];
    let body = r#"{"username":"sample-admin","password":"sample-password-0001"}"#;
    let mut login = std::net::TcpStream::connect(address).unwrap();
    write!(
        login,
        "POST /api/login HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut answer = String::new();
    login.read_to_string(&mut answer).unwrap();
    let cookie = answer.split("viewer_auth=").nth(1).expect(&answer);
    let cookie = cookie.split(';').next().unwrap();
    let mut download = std::net::TcpStream::connect(address).unwrap();
    write!(
        download,
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nCookie: viewer_auth={cookie}\r\n\r\n"
    )
    .unwrap();
    let read = download.read(&mut head).unwrap();
    let head = String::from_utf8_lossy(&head[..read]).into_owned();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    download
}

// The real binary: a start that fails on a busy address keeps the record of
// the last clean stop, so the next start keeps push.
#[tokio::test]
async fn a_failed_start_keeps_the_clean_stop_record() {
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
        sync::mpsc,
        time::Duration,
    };

    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    fs::create_dir(&data).unwrap();
    let file = data.join("archive.db");
    struct Viewer(Child);
    impl Drop for Viewer {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let start = |port: u16| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_telegram-archive-viewer"));
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", dir.path())
            .env("PYTHON_DOTENV_DISABLED", "1")
            .env("BACKUP_PATH", &data)
            .env("DATABASE_PATH", &file)
            .env("SESSION_DIR", dir.path().join("sessions"))
            .env("VIEWER_HOST", "127.0.0.1")
            .env("VIEWER_PORT", port.to_string())
            .env("VIEWER_USERNAME", "sample-admin")
            .env("VIEWER_PASSWORD", "sample-password-0001")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // Windows sockets need it.
        if let Some(root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", root);
        }
        let mut viewer = Viewer(command.spawn().unwrap());
        let (tx, rx) = mpsc::channel();
        let stderr = viewer.0.stderr.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                // No backup ran on this archive, so the viewer warns that it
                // cannot verify the backup's database. Count the other lines.
                if line.contains(" - WARNING - The backup database location") {
                    continue;
                }
                let _ = tx.send(line);
            }
        });
        let mut lines = Vec::new();
        while let Ok(line) = rx.recv_timeout(Duration::from_secs(120)) {
            let bound = line.contains(" - INFO - Viewer listening");
            lines.push(line);
            if bound {
                return (Some(viewer), lines);
            }
        }
        // The pipe closed: the viewer stopped without serving.
        assert!(!viewer.0.wait().unwrap().success(), "{lines:?}");
        (None, lines)
    };
    async fn pool(file: &Path) -> sqlx::SqlitePool {
        let options = sqlx::sqlite::SqliteConnectOptions::new().filename(file);
        sqlx::SqlitePool::connect_with(options).await.unwrap()
    }
    async fn count(file: &Path) -> i64 {
        let pool = pool(file).await;
        let count: i64 = sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM push_subscriptions) * 10
              + (SELECT COUNT(*) FROM metadata WHERE key = 'viewer_clean_stop')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        pool.close().await;
        count
    }

    // The first start prepares the schema. Then one subscription and the
    // record a clean stop leaves.
    let (viewer, _) = start(0);
    drop(viewer);
    let db = ta_db::Database::Sqlite(pool(&file).await);
    if let ta_db::Database::Sqlite(pool) = &db {
        sqlx::raw_sql(
            "INSERT INTO viewer_accounts (username, password_hash, salt) VALUES ('reader', 'x', 'x');
             INSERT INTO push_subscriptions (endpoint, p256dh, auth, username)
             VALUES ('endpoint-1', 'k', 'a', 'reader');",
        )
        .execute(pool)
        .await
        .unwrap();
    }
    ta_viewer_events::clean_stop::record(&db).await.unwrap();
    db.close().await;
    assert_eq!(count(&file).await, 11);

    let busy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = busy.local_addr().unwrap();
    let (viewer, lines) = start(address.port());
    assert!(viewer.is_none());
    // The reason is the system's own text.
    let reason =
        format!(" - telegram_archive.web.main - ERROR - Cannot bind viewer address {address}: ");
    let last = lines.last().unwrap();
    assert!(
        last.contains(&reason) && last.contains("os error"),
        "{lines:?}"
    );
    assert_eq!(count(&file).await, 11);
    drop(busy);

    // Nothing was cleared: the subscription stays, the record is used up.
    let (viewer, lines) = start(0);
    assert!(viewer.is_some());
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(count(&file).await, 10);
}
