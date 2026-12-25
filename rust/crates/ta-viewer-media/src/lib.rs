//! Authenticated archive media. Mount behind the viewer's Principal middleware.
use axum::{
    Extension, Json, Router,
    extract::{Path as Params, Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::NaiveDateTime;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use ta_db::Database;
use ta_scope::Principal;

// Keep the same typed query on both drivers. Both accept numbered $n parameters.
macro_rules! with_pool {
    ($db:expr, |$pool:ident| $body:expr) => {
        match &$db {
            ta_db::Database::Sqlite($pool) => $body,
            ta_db::Database::Postgres($pool) => $body,
        }
    };
}
mod files;
pub use files::{ByteRanges, parse_byte_ranges};
mod gallery;
mod images;
mod open;
mod thumbnails;

#[derive(Clone, Default)]
pub struct Options {
    pub media_root: PathBuf,
    pub thumbnail_cache: Option<PathBuf>,
    pub open_file: Option<String>,
    pub open_path: Option<String>,
    pub transcription_enabled: bool,
}

pub fn router(db: Database) -> Router {
    router_with_options(
        db,
        options(ta_config::environment::var_os("BACKUP_PATH"), |name| {
            ta_config::environment::var(name).ok()
        }),
    )
}

/// The viewer's settings, from BACKUP_PATH and a lookup of the others.
fn options(backup: Option<std::ffi::OsString>, var: impl Fn(&str) -> Option<String>) -> Options {
    let setting = |name| {
        var(name)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    Options {
        media_root: PathBuf::from(backup.unwrap_or_else(|| "/data/backups".into())).join("media"),
        thumbnail_cache: ta_config::thumbnail_cache(var("THUMBNAIL_CACHE_DIR").as_deref()),
        open_file: setting("MEDIA_OPEN_CMD"),
        open_path: setting("MEDIA_OPEN_PATH_CMD"),
        transcription_enabled: setting("TRANSCRIPTION_ENABLED")
            .is_none_or(|s| matches!(s.to_lowercase().as_str(), "true" | "1" | "yes" | "on")),
    }
}

pub fn router_with_options(db: Database, options: Options) -> Router {
    open::check(&options);
    let root = options
        .media_root
        .canonicalize()
        .ok()
        .filter(|p| p.is_dir());
    let thumbs = Arc::new(thumbnails::Cache::new(
        root.as_deref(),
        options.thumbnail_cache.as_deref(),
    ));
    Router::new()
        .route("/media/{chat_ref}/{media_key}", get(media))
        .route(
            "/media/thumb/{size}/{chat_ref}/{media_key}",
            get(thumbnails::thumbnail),
        )
        .route("/media/avatar/{chat_ref}", get(images::avatar))
        .route("/media/avatar/{chat_ref}/{message_id}", get(images::sender))
        .route("/api/chats/{chat_ref}/avatars", get(images::history))
        .route("/media/emoji/{document_id}", get(images::emoji))
        .route("/api/custom-emoji", get(images::emoji_info))
        .route("/api/chats/{chat_ref}/media", get(gallery::page))
        .route("/api/chats/{chat_ref}/media/counts", get(gallery::counts))
        .route("/media/open/{chat_ref}/{media_key}", post(open::file))
        .route(
            "/media/open-path/{chat_ref}/{media_key}",
            post(open::folder),
        )
        .with_state(Arc::new(App {
            db,
            options,
            thumbs,
            senders: images::Senders::default(),
        }))
}

struct App {
    db: Database,
    options: Options,
    thumbs: Arc<thumbnails::Cache>,
    senders: images::Senders,
}
type Shared = Arc<App>;
type Result<T> = std::result::Result<T, Error>;
type Args = HashMap<String, String>;

struct Error {
    status: StatusCode,
    detail: Value,
    cause: Option<String>,
}
impl Error {
    fn new(status: StatusCode, detail: Value) -> Self {
        Self {
            status,
            detail,
            cause: None,
        }
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let mut resp = (self.status, Json(json!({"detail":self.detail}))).into_response();
        if let Some(cause) = self.cause {
            resp.extensions_mut().insert(ta_db::ErrorCause(cause));
        }
        resp
    }
}
impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        let cause = Some(ta_db::describe_sqlx_error(&e));
        if ta_db::is_unavailable_sqlx_error(&e) {
            Error {
                status: StatusCode::SERVICE_UNAVAILABLE,
                detail: json!("Database temporarily unavailable"),
                cause,
            }
        } else {
            Error {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                detail: json!("Internal server error"),
                cause,
            }
        }
    }
}
fn missing(what: &str) -> Error {
    Error::new(StatusCode::NOT_FOUND, json!(what))
}
fn no_file() -> Error {
    missing("File not found")
}
fn forbidden(what: &str) -> Error {
    Error::new(StatusCode::FORBIDDEN, json!(what))
}

fn integer(loc: &str, name: &str, raw: &str) -> Result<i64> {
    ta_scope::query::integer(raw).ok_or_else(|| {
        Error::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!([{
                "type":"int_parsing","loc":[loc,name],"msg":"Input should be a valid integer, unable to parse string as an integer","input":raw
            }]),
        )
    })
}
fn iso(time: NaiveDateTime) -> String {
    time.format(if time.and_utc().timestamp_subsec_micros() == 0 {
        "%Y-%m-%dT%H:%M:%S"
    } else {
        "%Y-%m-%dT%H:%M:%S%.6f"
    })
    .to_string()
}
struct Chat {
    account: i64,
    id: i64,
    kind: String,
}
struct Media {
    path: Option<String>,
    name: Option<String>,
}

fn parse_key(key: &str) -> Option<(i64, &str)> {
    let (id, kind) = key.split_once('_')?;
    Some((id.trim().parse().ok()?, kind))
}
fn digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

impl App {
    async fn chat(&self, user: &Principal, reference: &str) -> Result<Chat> {
        let row = with_pool!(self.db, |pool| sqlx::query_as::<_, (i64, i64, String)>(
            "SELECT CAST(account_id AS BIGINT), id, type FROM chats WHERE ref=$1"
        )
        .bind(reference)
        .fetch_optional(pool)
        .await)?;
        let (account, id, kind) = row
            .filter(|(a, id, _)| user.scope.allows(*a, *id, reference))
            .ok_or_else(|| missing("Chat not found"))?;
        Ok(Chat { account, id, kind })
    }
    fn resolved_root(&self) -> Option<files::Root> {
        files::Root::new(&self.options.media_root)
    }
    fn root(&self) -> Result<files::Root> {
        self.resolved_root()
            .ok_or_else(|| missing("Media directory not configured"))
    }
    fn download_root(&self, user: &Principal) -> Result<files::Root> {
        let root = self.root()?;
        if user.no_download {
            return Err(forbidden("Downloads disabled for this account"));
        }
        Ok(root)
    }
    /// Whether `file`, the real file at `fallback` in the old positive folder
    /// `X`, is the file a row of `chat` names at the missing path `stored`.
    /// The rows of the chat naming `stored` bind it by content hash, or by a
    /// Telegram file id name and size (`ta_export::media::legacy_binding`).
    /// A file bound only by name and size must also be named by no row of
    /// another chat that writes to `X`, user chat `X` among them. A failed
    /// read confirms nothing.
    async fn confirms(
        &self,
        chat: &Chat,
        root: &files::Root,
        stored: &Path,
        fallback: &Path,
        file: &Path,
    ) -> bool {
        use ta_export::media::{
            Binding, LEGACY_CLAIMS, LEGACY_ROWS, LegacyRow, Recorded, folder_chats, legacy_binding,
            name_pattern,
        };
        let Some(name) = stored.file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        let pattern = name_pattern(name);
        let rows: std::result::Result<Vec<LegacyRow>, _> = with_pool!(self.db, |pool| {
            sqlx::query_as(LEGACY_ROWS)
                .bind(chat.account)
                .bind(chat.id)
                .bind(&pattern)
                .fetch_all(pool)
                .await
        });
        let Ok(rows) = rows else {
            return false;
        };
        let rows: Vec<Recorded> = rows
            .into_iter()
            .filter(|(path, ..)| files::relative(root, path).as_deref() == Some(stored))
            .map(|(_, size, hash)| Recorded { size, hash })
            .collect();
        let (name, path) = (name.to_owned(), file.to_owned());
        let binding = tokio::task::spawn_blocking(move || legacy_binding(&name, &path, &rows))
            .await
            .ok()
            .flatten();
        match binding {
            Some(Binding::Hash) => true,
            Some(Binding::NameAndSize) => {
                let Some([user, group, channel]) = fallback.to_str().and_then(folder_chats) else {
                    return false;
                };
                let claims: std::result::Result<Vec<String>, _> = with_pool!(self.db, |pool| {
                    sqlx::query_scalar(LEGACY_CLAIMS)
                        .bind(chat.account)
                        .bind(chat.id)
                        .bind(user)
                        .bind(group)
                        .bind(channel)
                        .bind(&pattern)
                        .fetch_all(pool)
                        .await
                });
                claims.is_ok_and(|claims| {
                    !claims
                        .iter()
                        .any(|path| files::relative(root, path).as_deref() == Some(fallback))
                })
            }
            None => false,
        }
    }
    async fn row(&self, chat: &Chat, key: &str) -> Result<Media> {
        let (id, kind) = parse_key(key).ok_or_else(no_file)?;
        let version = kind
            .strip_prefix('v')
            .filter(|s| s.len() <= 9 && !s.starts_with('0') && digits(s))
            .and_then(|s| s.parse::<i64>().ok());
        let row: Option<(Option<String>, Option<String>)> = if let Some(number) = version {
            with_pool!(self.db, |pool| sqlx::query_as(
                "SELECT file_path,file_name FROM media_versions
                WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 ORDER BY id LIMIT 1 OFFSET $4"
            )
            .bind(chat.account)
            .bind(chat.id)
            .bind(id)
            .bind(number - 1)
            .fetch_optional(pool)
            .await)?
        } else {
            with_pool!(self.db, |pool| sqlx::query_as(
                "SELECT file_path,file_name FROM media
                WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND COALESCE(type,'')=$4
                ORDER BY downloaded DESC,id LIMIT 1"
            )
            .bind(chat.account)
            .bind(chat.id)
            .bind(id)
            .bind(kind)
            .fetch_optional(pool)
            .await)?
        };
        let (path, name) = row.ok_or_else(no_file)?;
        Ok(Media { path, name })
    }
}

async fn media(
    State(app): State<Shared>,
    Extension(user): Extension<Principal>,
    Params((reference, key)): Params<(String, String)>,
    Query(args): Query<Args>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response> {
    let chat = app.chat(&user, &reference).await?;
    let download = args
        .get("download")
        .map(|v| integer("query", "download", v))
        .transpose()?
        .unwrap_or(0);
    let root = app.download_root(&user)?;
    let row = app.row(&chat, &key).await?;
    let path = files::resolve(
        &root,
        row.path.as_deref(),
        chat.id,
        async |stored: &Path, fallback: &Path, file: &Path| {
            app.confirms(&chat, &root, stored, fallback, file).await
        },
    )
    .await
    .ok_or_else(no_file)?;
    let mime = files::inline(&path);
    let disposition = if download != 0 || mime.is_none() {
        let name = row
            .name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| path.file_name()?.to_str())
            .ok_or_else(no_file)?;
        Some(files::attachment(name))
    } else {
        None
    };
    files::serve(
        &path,
        &headers,
        method == Method::HEAD,
        mime.unwrap_or("application/octet-stream"),
        disposition,
        files::PRIVATE,
    )
    .await
}
