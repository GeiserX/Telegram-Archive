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
            "/redoc",
            get(|| async { Html(REDOC) }).fallback(get_head_only),
        )
}

// These public resources come from the versioned Python API contract.
async fn schema() -> impl axum::response::IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        include_str!("../api/openapi.json"),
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
    <title>Telegram Archive - ReDoc</title>
    <!-- needed for adaptive design -->
    <meta charset="utf-8"/>
    <meta name="viewport" content="width=device-width, initial-scale=1">
"#,
    "    \n",
    r#"    <link href="https://fonts.googleapis.com/css?family=Montserrat:300,400,700|Roboto:300,400,700" rel="stylesheet">
"#,
    "    \n",
    r#"    <link rel="shortcut icon" href="https://fastapi.tiangolo.com/img/favicon.png">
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
    <script src="https://cdn.jsdelivr.net/npm/redoc@2/bundles/redoc.standalone.js"> </script>
    </body>
    </html>
"#,
    "    "
);
