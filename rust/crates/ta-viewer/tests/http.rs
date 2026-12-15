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

const WEB: &str = "../../../telegram_archive/web";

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
            let uri = format!("/{}", path.strip_prefix(WEB).unwrap().display());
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
    let app = router(ViewerConfig::new(WEB), routes);
    for (path, status, detail) in [
        ("/failure", 500, "Internal server error"),
        ("/database", 503, "Database temporarily unavailable"),
    ] {
        let (parts, body) = request(&app, "GET", path, &[]).await;
        assert_eq!(parts.status, status);
        assert_eq!(json_body(&body), json!({"detail":detail}));
    }
}

#[test]
fn invalid_launch_settings_fail_without_disclosing_values() {
    for (key, value) in [
        ("VIEWER_PORT", "invalid-port"),
        ("DATABASE_URL", "invalid-scheme://example.invalid/archive"),
    ] {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_telegram-archive-viewer"))
            .env_clear()
            .env(key, value)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert_eq!(
            String::from_utf8(result.stderr).unwrap().trim(),
            format!("Invalid {key}")
        );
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
