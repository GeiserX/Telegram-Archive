//! Read-only viewer chat routes. The surrounding viewer authenticates requests
//! and supplies a ta_scope::Principal before dispatch.
mod avatars;
mod filter;
mod rows;
mod storage;

use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use ta_db::{Database, SenderSource};
use ta_scope::{ChatScope, Principal};
use tokio::sync::Mutex;

use avatars::Avatars;
use filter::Filter;
use rows::Chat;

type Reply = Result<Json<Value>, Error>;
// Keyed by the chat's ref too: a chat deleted and archived again keeps its
// account and Telegram id but gets a new ref, and must not reuse old stats.
type StatsCache = HashMap<(i32, i64, String), (Instant, Value)>;

struct Viewer {
    db: Database,
    avatar_dir: PathBuf,
    avatars: Avatars,
    stats: Mutex<StatsCache>,
}

enum Error {
    Missing,
    Invalid(Vec<Value>),
    Database(sqlx::Error),
}
impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        match self {
            Self::Missing => (
                StatusCode::NOT_FOUND,
                Json(json!({"detail": "Chat not found"})),
            )
                .into_response(),
            Self::Invalid(errors) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": Value::Array(errors)})),
            )
                .into_response(),
            Self::Database(ref err) => {
                let (status, detail) = if ta_db::is_unavailable_sqlx_error(err) {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Database temporarily unavailable",
                    )
                } else {
                    (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
                };
                let mut resp = (status, Json(json!({"detail": detail}))).into_response();
                resp.extensions_mut()
                    .insert(ta_db::ErrorCause(ta_db::describe_sqlx_error(err)));
                resp
            }
        }
    }
}

pub fn router(db: Database) -> Router {
    let backup = ta_config::environment::var_os("BACKUP_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/data/backups"));
    router_with_media_path(db, backup.join("media"))
}

pub fn router_with_media_path(db: Database, media_path: PathBuf) -> Router {
    Router::new()
        .route("/api/accounts", get(accounts).head(no_head))
        .route("/api/chats", get(chats).head(no_head))
        .route("/api/chats/{chat_ref}", get(chat).head(no_head))
        .route("/api/folders", get(folders).head(no_head))
        .route("/api/chats/{chat_ref}/topics", get(topics).head(no_head))
        .route("/api/archived/count", get(archived).head(no_head))
        .route("/api/chats/{chat_ref}/stats", get(stats).head(no_head))
        .with_state(Arc::new(Viewer {
            db,
            avatar_dir: media_path.join("avatars"),
            avatars: Avatars::default(),
            stats: Mutex::default(),
        }))
}

async fn no_head() -> impl IntoResponse {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "GET")],
        Json(json!({"detail":"Method Not Allowed"})),
    )
}

async fn accounts(State(v): State<Arc<Viewer>>, Extension(user): Extension<Principal>) -> Reply {
    Ok(Json(
        json!({"accounts":storage::accounts(&v.db,&user.scope).await?}),
    ))
}

async fn folders(State(v): State<Arc<Viewer>>, Extension(user): Extension<Principal>) -> Reply {
    Ok(Json(
        json!({"folders":storage::folders(&v.db,&user.scope).await?}),
    ))
}

async fn archived(State(v): State<Arc<Viewer>>, Extension(user): Extension<Principal>) -> Reply {
    let filter = Filter {
        archived: Some(true),
        limit: 50,
        offset: 0,
        search: None,
        folder: None,
        folder_id: None,
        folder_account_id: None,
    };
    Ok(Json(
        json!({"count":storage::count(&v.db,&user.scope,&filter).await?}),
    ))
}

impl Viewer {
    async fn decorate(
        &self,
        scope: &ChatScope,
        chats: &[&Chat],
        source: SenderSource,
    ) -> Result<Vec<Value>, Error> {
        if chats.is_empty() {
            return Ok(Vec::new());
        }
        let shared = chats
            .iter()
            .filter(|c| c.kind != "private")
            .map(|c| c.id)
            .collect::<Vec<_>>();
        let holders = storage::holders(&self.db, scope, &shared).await?;
        let pairs = chats
            .iter()
            .filter(|c| c.avatar_photo_id.is_none())
            .map(|c| (c.account_id, c.id))
            .collect::<Vec<_>>();
        // Pre-history databases can still have cached avatars on disk.
        let removed = storage::removals(&self.db, &pairs)
            .await
            .unwrap_or_else(|error| {
                ta_db::viewer_log::error(format_args!(
                    "Error reading avatar removals: {}",
                    ta_db::describe_sqlx_error(&error)
                ));
                Default::default()
            });
        let all = chats
            .iter()
            .map(|c| (c.account_id, c.id))
            .collect::<Vec<_>>();
        let rules = self.db.avatar_photos(&all, source).await;
        let keys = chats
            .iter()
            .map(|c| {
                let rule = rules
                    .get(&(c.account_id, c.id))
                    .cloned()
                    .unwrap_or_default();
                (c.id, c.kind == "private", rule)
            })
            .collect();
        let present = self.avatars.present(self.avatar_dir.clone(), keys).await;
        Ok(chats
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let avatar =
                    present.get(i) == Some(&true) && !removed.contains(&(c.account_id, c.id));
                let accounts = if c.kind == "private" {
                    None
                } else {
                    holders.get(&c.id)
                };
                c.wire(accounts, avatar)
            })
            .collect())
    }
}

async fn chats(
    State(v): State<Arc<Viewer>>,
    Extension(user): Extension<Principal>,
    Query(query): Query<HashMap<String, String>>,
) -> Reply {
    let filter = Filter::parse(query)?;
    let source = v.db.sender_source(user.scope.limited()).await;
    let (page, total) = storage::page_and_total(&v.db, &user.scope, &filter, source).await?;
    let mut rows = v
        .decorate(
            &user.scope,
            &page.iter().map(|r| &r.chat).collect::<Vec<_>>(),
            source,
        )
        .await?;
    for (item, row) in page.into_iter().zip(&mut rows) {
        item.add_list_fields(row, source);
    }
    Ok(Json(
        json!({"chats":rows,"total":total,"limit":filter.limit,"offset":filter.offset,
        "has_more":filter.offset.saturating_add(rows.len() as i64)<total}),
    ))
}

async fn chat(
    State(v): State<Arc<Viewer>>,
    Extension(user): Extension<Principal>,
    Path(chat_ref): Path<String>,
) -> Reply {
    let c = storage::resolve(&v.db, &user.scope, &chat_ref).await?;
    let source = v.db.sender_source(user.scope.limited()).await;
    let row = v
        .decorate(&user.scope, &[&c], source)
        .await?
        .pop()
        .ok_or(Error::Missing)?;
    Ok(Json(row))
}

async fn topics(
    State(v): State<Arc<Viewer>>,
    Extension(user): Extension<Principal>,
    Path(chat_ref): Path<String>,
) -> Reply {
    let c = storage::resolve(&v.db, &user.scope, &chat_ref).await?;
    Ok(Json(json!({"topics":storage::topics(&v.db,&c).await?})))
}

async fn stats(
    State(v): State<Arc<Viewer>>,
    Extension(user): Extension<Principal>,
    Path(chat_ref): Path<String>,
) -> Reply {
    // Always re-resolve the exact entitled copy, including on cache hits.
    let c = storage::resolve(&v.db, &user.scope, &chat_ref).await?;
    let key = (c.account_id, c.id, c.chat_ref.clone());
    const TTL: Duration = Duration::from_secs(60);
    if let Some((at, value)) = v.stats.lock().await.get(&key)
        && at.elapsed() <= TTL
    {
        return Ok(Json(value.clone()));
    }
    let value = storage::stats(&v.db, &c).await?;
    let mut cache = v.stats.lock().await;
    cache.retain(|_, (at, _)| at.elapsed() <= TTL);
    cache.insert(key, (Instant::now(), value.clone()));
    Ok(Json(value))
}
