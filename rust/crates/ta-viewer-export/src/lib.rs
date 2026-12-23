//! Mount behind the viewer's authentication middleware.
#![forbid(unsafe_code)]

mod media;
mod message;
mod source;
#[cfg(test)]
mod tests;

use axum::{
    Extension, Json, Router,
    body::{Body, Bytes},
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::json;
use source::{Snapshot, Source};
use std::{
    collections::HashMap,
    io::{self, Write},
    sync::Arc,
    time::Duration,
};
use ta_db::Database;
pub use ta_export::APP_VERSION;
use ta_export::{
    export_filename, export_names, html::HtmlExport, parse_export_options, parse_export_window,
    write_chat_json,
};
use ta_scope::Principal;
use tokio::{
    runtime::Handle,
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
    time::timeout,
};

/// Each export holds a database connection until its client has the rows, so
/// some connections must stay free for everything else.
#[derive(Clone)]
struct Limits {
    places: Arc<Semaphore>,
    /// How long a request waits for a place.
    wait: Duration,
    /// How long one piece may wait for the client. The whole export has no limit.
    piece: Duration,
}

pub fn router(db: Database) -> Router {
    let limits = Limits {
        places: Arc::new(Semaphore::new(3)),
        wait: Duration::from_secs(2),
        piece: Duration::from_secs(60),
    };
    routes(db, media::Settings::from_env(), limits)
}

fn routes(db: Database, settings: media::Settings, limits: Limits) -> Router {
    Router::new()
        .route("/api/chats/{chat_ref}/export", get(export))
        .with_state((db, Arc::new(settings), limits))
}

struct Error {
    status: StatusCode,
    detail: String,
    cause: Option<String>,
}

impl Error {
    fn new(status: StatusCode, detail: String) -> Self {
        Self {
            status,
            detail,
            cause: None,
        }
    }
    fn missing() -> Self {
        Self::new(StatusCode::NOT_FOUND, "Chat not found".into())
    }
    fn argument(error: io::Error) -> Self {
        Self::new(StatusCode::BAD_REQUEST, error.to_string())
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        let cause = Some(ta_db::describe_sqlx_error(&error));
        if ta_db::is_unavailable_sqlx_error(&error) {
            Self {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail: "Database temporarily unavailable".into(),
                cause,
            }
        } else {
            Self {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                detail: "Internal server error".into(),
                cause,
            }
        }
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let mut resp = (self.status, Json(json!({"detail": self.detail}))).into_response();
        if let Some(cause) = self.cause {
            resp.extensions_mut().insert(ta_db::ErrorCause(cause));
        }
        resp
    }
}

async fn export(
    State((db, settings, limits)): State<(Database, Arc<media::Settings>, Limits)>,
    principal: Option<Extension<Principal>>,
    path: Result<Path<String>, axum::extract::rejection::PathRejection>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, Error> {
    let Extension(user) =
        principal.ok_or_else(|| Error::new(StatusCode::UNAUTHORIZED, "Unauthorized".into()))?;
    let Path(reference) = path.map_err(|_| Error::missing())?;
    let Ok(Ok(place)) = timeout(limits.wait, limits.places.acquire_owned()).await else {
        return Ok((
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "30")],
            "Too many exports are running. Try again in a moment.",
        )
            .into_response());
    };
    // Read before the snapshot: a pool of one connection has no second one.
    let sender = db.sender_source(user.scope.limited()).await;
    let mut snapshot = Snapshot::begin(&db).await?;
    let chat = snapshot
        .chat(&reference, &user.scope)
        .await?
        .ok_or_else(Error::missing)?;
    if user.no_download {
        return Err(Error::new(
            StatusCode::FORBIDDEN,
            "Downloads disabled for this account".into(),
        ));
    }

    let arg = |key: &str| params.get(key).map(String::as_str);
    let format = arg("format").unwrap_or("json");
    let options = parse_export_options(format, arg("media"), arg("max_file_mb"), arg("players"))
        .map_err(Error::argument)?;
    let window = parse_export_window(arg("from"), arg("to"), arg("changed_since"))
        .map_err(Error::argument)?;
    let filename = export_filename(&export_names(&chat).1, format);
    const RESERVED: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~');
    let encoded = utf8_percent_encode(&filename, RESERVED);
    let disposition = format!("attachment; filename*=UTF-8''{encoded}");
    let content_type = if options.is_some() {
        "application/zip"
    } else {
        "application/json; charset=utf-8"
    };

    let body = stream(place, limits.piece, move |out| {
        let mut source = Source::new(snapshot, out.0.clone(), sender);
        if let Some(options) = options {
            HtmlExport {
                options: &options,
                timezone: settings.timezone.clone(),
                version: ta_export::APP_VERSION,
                media: &mut media::Files(&settings, &db),
            }
            .write(&mut source, &chat, &window, out)?;
        } else {
            let mut writer = io::BufWriter::with_capacity(32 * 1024, out);
            write_chat_json(&mut source, &chat, &window, &mut writer)?;
            writer.flush()?;
        }
        Ok(())
    });
    Ok((
        [
            (header::CONTENT_TYPE, content_type),
            (header::CONTENT_DISPOSITION, &disposition),
            (header::CACHE_CONTROL, "private, no-store"),
        ],
        body,
    )
        .into_response())
}

// Writers are synchronous. Bound both the chunk size and the queue so a slow
// reader backpressures the writer. A failed worker must not look like EOF.
/// The client, the limit for each piece, and whether a piece has failed. After
/// that every write fails at once: a buffer writes its rest again when it is
/// dropped, and must not wait for a second limit.
struct Output(mpsc::Sender<Bytes>, Duration, bool);

/// Small, so that a slow client takes its pieces well within the limit.
const PIECE: usize = 8 * 1024;

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = data.len().min(PIECE);
        if n > 0 {
            if std::mem::replace(&mut self.2, true) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let send = self.0.send(Bytes::copy_from_slice(&data[..n]));
            Handle::current()
                .block_on(async { timeout(self.1, send).await })
                .map_err(|_| io::ErrorKind::TimedOut)?
                .map_err(|_| io::ErrorKind::BrokenPipe)?;
            self.2 = false;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn stream(
    place: OwnedSemaphorePermit,
    piece: Duration,
    write: impl FnOnce(&mut Output) -> io::Result<()> + Send + 'static,
) -> Body {
    Body::from_stream(async_stream::stream! {
        let (sender, mut receiver) = mpsc::channel(2);
        let worker = tokio::task::spawn_blocking(move || {
            // Free again only when the snapshot that `write` owns has ended.
            let _place = place;
            write(&mut Output(sender, piece, false))
        });
        while let Some(bytes) = receiver.recv().await {
            yield Ok(bytes);
        }
        if !matches!(worker.await, Ok(Ok(()))) {
            yield Err(io::Error::other("Export failed"));
        }
    })
}
