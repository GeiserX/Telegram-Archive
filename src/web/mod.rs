//! Axum web viewer. Serves the existing Vue frontend and its HTTP API.

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use std::sync::Arc;
use tokio::net::TcpListener;
use tower_http::trace::TraceLayer;

pub mod admin;
pub mod auth;
pub mod media_routes;
pub mod oidc;
pub mod public;
pub mod push;
pub mod realtime;
pub mod state;
pub mod ws;

pub use state::AppState;

use crate::config::Config;
use crate::db::Database;
use crate::error::Result;

pub async fn run_server(cfg: Config, host: &str, port: u16) -> Result<()> {
    let db = Database::connect().await?;
    db.init_schema().await?;
    let state = AppState::new(cfg, db);
    let listen_task = realtime::spawn_postgres_listener(state.clone());
    tokio::spawn(public::stats_cache_warmer(state.clone()));
    let app = build_router(state.clone());
    let listener = TcpListener::bind((host, port)).await?;
    tracing::info!("Viewer listening on http://{host}:{port}");
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .map_err(|error| crate::error::Error::Other(anyhow::anyhow!(error)));
    let _ = state.shutdown.send(true);
    if let Some(task) = listen_task {
        let _ = task.await;
    }
    result
}

pub fn build_router(state: AppState) -> Router {
    let state_for_headers = Arc::new(state.clone());
    Router::new()
        // Pages and static assets
        .route("/", get(public::index))
        .route("/sw.js", get(public::service_worker))
        .route("/static/{*path}", get(public::static_file))
        // Health / auth
        .route("/api/health", get(public::health))
        .route("/api/auth/check", get(auth::check))
        .route("/api/login", post(auth::login))
        .route("/api/logout", post(auth::logout))
        .route("/auth/token", post(auth::auth_token))
        .route("/api/oidc/login", get(oidc::login))
        .route("/api/oidc/callback", get(oidc::callback))
        // Accounts and chats
        .route("/api/accounts", get(public::accounts))
        .route("/api/chats", get(public::chats))
        .route("/api/chats/{chat_ref}", get(public::chat))
        .route("/api/chats/{chat_ref}/messages", get(public::messages))
        .route(
            "/api/chats/{chat_ref}/messages/search-count",
            get(public::search_count),
        )
        .route("/api/chats/{chat_ref}/pinned", get(public::pinned))
        .route("/api/chats/{chat_ref}/stats", get(public::chat_stats))
        .route(
            "/api/chats/{chat_ref}/messages/by-date",
            get(public::message_by_date),
        )
        .route(
            "/api/chats/{chat_ref}/messages/dates",
            get(public::message_dates),
        )
        .route(
            "/api/chats/{chat_ref}/messages/{message_id}/versions",
            get(public::message_versions),
        )
        .route("/api/chats/{chat_ref}/avatars", get(public::avatars))
        .route("/api/chats/{chat_ref}/topics", get(public::topics))
        .route("/api/chats/{chat_ref}/media", get(public::media))
        .route(
            "/api/chats/{chat_ref}/media/counts",
            get(public::media_counts),
        )
        .route("/api/chats/{chat_ref}/export", get(public::export_chat))
        .route("/api/tags/{tag}", get(public::tag))
        .route("/api/changes", get(public::changes))
        .route("/api/search/messages", get(public::search_messages))
        .route("/api/folders", get(public::folders))
        .route("/api/archived/count", get(public::archived_count))
        .route("/api/stats", get(public::stats))
        .route("/api/status", get(public::status))
        .route("/api/stats/refresh", post(public::stats_refresh))
        // Media and transcripts
        .route(
            "/media/thumb/{size}/{chat_ref}/{media_key}",
            get(media_routes::thumbnail),
        )
        .route(
            "/media/avatar/{chat_ref}/{message_id}",
            get(media_routes::sender_avatar),
        )
        .route("/media/avatar/{chat_ref}", get(media_routes::chat_avatar))
        .route(
            "/media/emoji/{document_id}",
            get(media_routes::custom_emoji),
        )
        .route("/api/custom-emoji", get(media_routes::custom_emoji_info))
        .route(
            "/media/{chat_ref}/{media_key}",
            get(media_routes::serve_media),
        )
        .route(
            "/media/{chat_ref}/{media_key}/download-status",
            get(media_routes::media_download_status),
        )
        .route(
            "/media/{chat_ref}/{media_key}/download",
            post(media_routes::request_media_download),
        )
        .route(
            "/api/chats/{chat_ref}/media/download-status",
            get(media_routes::media_download_statuses),
        )
        .route(
            "/media/open/{chat_ref}/{media_key}",
            post(media_routes::open_media_file),
        )
        .route(
            "/media/open-path/{chat_ref}/{media_key}",
            post(media_routes::open_media_folder),
        )
        .route(
            "/api/chats/{chat_ref}/media/{media_key}/transcripts",
            get(media_routes::chat_transcripts).post(media_routes::ask_chat_transcript),
        )
        .route(
            "/api/media/{media_id}/transcripts",
            get(media_routes::media_transcripts).post(media_routes::ask_media_transcript),
        )
        .route(
            "/api/transcription/status",
            get(public::transcription_status),
        )
        // Notifications / push
        .route(
            "/api/notifications/settings",
            get(public::notification_settings),
        )
        .route("/api/push/config", get(push::config))
        .route("/api/push/subscribe", post(push::subscribe))
        .route("/api/push/unsubscribe", post(push::unsubscribe))
        .route("/internal/push", post(realtime::internal_push))
        .route("/ws/updates", get(ws::updates))
        // Admin
        .route(
            "/api/admin/viewers",
            get(admin::list_viewers).post(admin::create_viewer),
        )
        .route(
            "/api/admin/viewers/{viewer_id}",
            put(admin::update_viewer).delete(admin::delete_viewer),
        )
        .route("/api/admin/chats", get(admin::chats))
        .route("/api/admin/audit", get(admin::audit))
        .route(
            "/api/admin/tokens",
            get(admin::list_tokens).post(admin::create_token),
        )
        .route(
            "/api/admin/tokens/{token_id}",
            put(admin::update_token).delete(admin::delete_token),
        )
        .route("/api/admin/sessions/end-all", post(admin::end_all_sessions))
        .route("/api/admin/settings", get(admin::settings))
        .route("/api/admin/settings/{key}", put(admin::update_setting))
        .fallback(public::not_found)
        .layer(middleware::from_fn_with_state(
            state_for_headers,
            security_headers,
        ))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn security_headers(
    State(_state): State<Arc<AppState>>,
    request: axum::extract::Request,
    next: middleware::Next,
) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::X_FRAME_OPTIONS,
        HeaderValue::from_static("SAMEORIGIN"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self' 'unsafe-inline' 'unsafe-eval'; \
             style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; \
             media-src 'self' blob:; connect-src 'self'; font-src 'self'",
        ),
    );
    response
}

pub fn json_error(status: StatusCode, message: &str) -> Response {
    (status, axum::Json(serde_json::json!({ "detail": message }))).into_response()
}
