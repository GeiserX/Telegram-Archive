//! Framework documentation for the operations currently provided by this crate.
use axum::{Router, response::Html, routing::get};

use crate::{Shared, get_head_only};

pub fn routes() -> Router<Shared> {
    Router::new()
        .route("/openapi.json", get(schema).fallback(get_head_only))
        .route(
            "/docs",
            get(|| async { Html(SWAGGER) }).fallback(get_head_only),
        )
        .route(
            "/docs/oauth2-redirect",
            get(|| async { Html(REDIRECT) }).fallback(get_head_only),
        )
        .route(
            "/docs/assets/swagger-ui.css",
            get(|| async {
                (
                    [(axum::http::header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../api/vendor/swagger-ui.css"),
                )
            })
            .fallback(get_head_only),
        )
        .route(
            "/docs/assets/swagger-ui-bundle.js",
            get(|| async {
                (
                    [(
                        axum::http::header::CONTENT_TYPE,
                        "text/javascript; charset=utf-8",
                    )],
                    include_str!("../api/vendor/swagger-ui-bundle.js"),
                )
            })
            .fallback(get_head_only),
        )
        .route(
            "/docs/assets/redoc.standalone.js",
            get(|| async {
                (
                    [(
                        axum::http::header::CONTENT_TYPE,
                        "text/javascript; charset=utf-8",
                    )],
                    include_str!("../api/vendor/redoc.standalone.js"),
                )
            })
            .fallback(get_head_only),
        )
        .route(
            "/redoc",
            get(|| async { Html(REDOC) }).fallback(get_head_only),
        )
}

/// The paths of the schema and of its pages, except `/`.
pub fn paths() -> &'static [String] {
    static PATHS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    PATHS.get_or_init(|| {
        let doc: serde_json::Value = serde_json::from_str(include_str!("../api/openapi.json"))
            .expect("bundled openapi.json must be valid JSON");
        let pages = ["/docs", "/docs/oauth2-redirect", "/openapi.json", "/redoc"];
        let listed = doc["paths"].as_object().into_iter().flatten();
        listed
            .map(|(path, _)| path.clone())
            .filter(|path| path != "/")
            .chain(pages.map(str::to_owned))
            .collect()
    })
}

// These public resources come from the versioned Python API contract, with
// info.version stamped from the build version.
async fn schema() -> impl axum::response::IntoResponse {
    static SCHEMA: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let body = SCHEMA.get_or_init(|| {
        let mut doc: serde_json::Value = serde_json::from_str(include_str!("../api/openapi.json"))
            .expect("bundled openapi.json must be valid JSON");
        doc["info"]["version"] = serde_json::Value::String(crate::APP_VERSION.to_owned());
        serde_json::to_string(&doc).expect("serializable openapi.json")
    });
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body.as_str(),
    )
}

const SWAGGER: &str = concat!(include_str!("../api/swagger.html"), "    ");
const REDIRECT: &str = concat!(include_str!("../api/redirect.html"), "        ");
// Preserve the framework's indented blank lines, including the final spaces.
const REDOC: &str = concat!(
    r#"
    <!DOCTYPE html>
    <html>
    <head>
    <title>Archive-TG - ReDoc</title>
    <!-- needed for adaptive design -->
    <meta charset="utf-8"/>
    <meta name="viewport" content="width=device-width, initial-scale=1">
"#,
    "    \n",
    r#"    <link rel="shortcut icon" href="/static/favicon.ico">
    <!--
    ReDoc doesn't change outer page styles
    -->
    <style>
      body {
        margin: 0;
        padding: 0;
      }
    </style>
    </head>
    <body>
    <noscript>
        ReDoc requires Javascript to function. Please enable it to browse the documentation.
    </noscript>
    <redoc spec-url="/openapi.json"></redoc>
    <script src="/docs/assets/redoc.standalone.js"></script>
    </body>
    </html>
"#,
    "    "
);
