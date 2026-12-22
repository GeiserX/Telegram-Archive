use super::*;
use ta_db::{AvatarPhotos, SenderSource};
use tokio::fs;

fn avatar_dir(root: &Path, kind: &str) -> PathBuf {
    root.join("avatars")
        .join(if kind == "private" || kind.is_empty() {
            "users"
        } else {
            "chats"
        })
}

async fn sightings(app: &App, chat: &Chat) -> Result<Vec<(Option<i64>, NaiveDateTime)>> {
    Ok(with_pool!(app.db, |pool| sqlx::query_as(
        "SELECT photo_id,seen_at FROM avatar_history
        WHERE account_id=$1 AND chat_id=$2 ORDER BY seen_at DESC,id DESC"
    )
    .bind(chat.account)
    .bind(chat.id)
    .fetch_all(pool)
    .await)?)
}

pub(super) async fn history(
    State(app): State<Shared>,
    Extension(user): Extension<Principal>,
    Params(reference): Params<String>,
) -> Result<Json<Value>> {
    let chat = app.chat(&user, &reference).await?;
    let root = app.resolved_root();
    let mut entries = Vec::new();
    for (photo, seen) in sightings(&app, &chat).await? {
        let url = photo.map(|p| format!("/media/avatar/{reference}?photo_id={p}"));
        let available = if let (Some(p), Some(root)) = (photo, root.as_deref()) {
            files::contained(
                root,
                &avatar_dir(root, &chat.kind).join(format!("{}_{p}.jpg", chat.id)),
            )
            .await
            .is_some()
        } else {
            false
        };
        entries.push(json!({"photo_id":photo,"seen_at":iso(seen),"url":url,"available":available}));
    }
    Ok(Json(Value::Array(entries)))
}

async fn newest(root: &Path, dir: &Path, id: i64) -> Option<PathBuf> {
    let mut entries = fs::read_dir(dir).await.ok()?;
    let legacy = format!("{id}.jpg");
    let prefix = format!("{id}_");
    let mut best = None;
    while let Some(entry) = entries.next_entry().await.ok()? {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name != legacy && !(name.starts_with(&prefix) && name.ends_with(".jpg")) {
            continue;
        }
        if let Some(path) = files::contained(root, &entry.path()).await
            && let Ok(time) = fs::metadata(&path).await.and_then(|meta| meta.modified())
            && best.as_ref().is_none_or(|(t, _)| time > *t)
        {
            best = Some((time, path))
        }
    }
    best.map(|(_, path)| path)
}

// One link can lead two logins to two photos. The validator then names the
// photo, so a browser never confirms the copy that another login left.
async fn serve_photo(
    source: SenderSource,
    path: &Path,
    headers: &HeaderMap,
    head: bool,
) -> Result<Response> {
    let name = path.file_name().and_then(|n| n.to_str());
    files::serve_as(
        path,
        headers,
        head,
        "image/jpeg",
        None,
        files::PRIVATE,
        name.filter(|_| source.own()),
    )
    .await
}

async fn avatar_file(
    app: &App,
    user: &Principal,
    chat: Chat,
    explicit: Option<i64>,
    head: bool,
    headers: &HeaderMap,
) -> Result<Response> {
    let root = app.root()?;
    let dir = avatar_dir(&root, &chat.kind);
    let dir = fs::canonicalize(dir).await.map_err(|_| no_file())?;
    if !dir.starts_with(&root) {
        return Err(no_file());
    }
    let recorded: Option<i64> = with_pool!(app.db, |pool| sqlx::query_scalar::<_, Option<i64>>(
        "SELECT avatar_photo_id FROM chats WHERE account_id=$1 AND id=$2"
    )
    .bind(chat.account)
    .bind(chat.id)
    .fetch_optional(pool)
    .await)?
    .flatten();
    let seen = sightings(app, &chat).await?;
    if let Some(wanted) = explicit
        && explicit != recorded
        && !seen.iter().any(|(photo, _)| *photo == Some(wanted))
    {
        return Err(no_file());
    }
    let source = app.db.sender_source(user.scope.limited()).await;
    let photo = |p: i64| dir.join(format!("{}_{p}.jpg", chat.id));
    if let Some(p) = explicit.or(recorded) {
        if let Some(path) = files::contained(&root, &photo(p)).await {
            return serve_photo(source, &path, headers, head).await;
        }
        if explicit.is_some() {
            return Err(no_file());
        }
    }
    // The avatar folder is shared by every account. Once this account has
    // recorded a photo for the id, fall back only to photos this account saw,
    // newest sighting first, so another account's photo is never served.
    let path = match AvatarPhotos::of(source, recorded, seen.iter().map(|(p, _)| *p)) {
        AvatarPhotos::Any => newest(&root, &dir, chat.id).await,
        AvatarPhotos::Only(allowed) => {
            let mut found = None;
            for p in seen.iter().filter_map(|(p, _)| *p) {
                if allowed.contains(&p)
                    && let Some(path) = files::contained(&root, &photo(p)).await
                {
                    found = Some(path);
                    break;
                }
            }
            found
        }
    };
    let path = path.ok_or_else(no_file)?;
    serve_photo(source, &path, headers, head).await
}

pub(super) async fn avatar(
    State(app): State<Shared>,
    Extension(user): Extension<Principal>,
    Params(reference): Params<String>,
    Query(args): Query<Args>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response> {
    let chat = app.chat(&user, &reference).await?;
    let explicit = args
        .get("photo_id")
        .map(|v| integer("query", "photo_id", v))
        .transpose()?;
    avatar_file(
        &app,
        &user,
        chat,
        explicit,
        method == Method::HEAD,
        &headers,
    )
    .await
}
pub(super) async fn sender(
    State(app): State<Shared>,
    Extension(user): Extension<Principal>,
    Params((reference, message)): Params<(String, String)>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response> {
    let chat = app.chat(&user, &reference).await?;
    let message = integer("path", "message_id", &message)?;
    app.root()?;
    let id = app
        .senders
        .lookup(&app.db, &chat, message)
        .await?
        .ok_or_else(no_file)?;
    // A user's avatar comes from the users folder. A negative id is a group or
    // a channel. Only the open chat itself is served as a sender: an anonymous
    // admin posts as the group (#862), and the reader is entitled to that
    // chat. Another channel a member posts as is not served through it.
    let sender = if id > 0 {
        Chat {
            account: chat.account,
            id,
            kind: "private".into(),
        }
    } else if id == chat.id {
        chat
    } else {
        return Err(no_file());
    };
    avatar_file(&app, &user, sender, None, method == Method::HEAD, &headers).await
}

// Emoji are shared UI assets. Restricted principals must still have a visible chat.
async fn some_chat(app: &App, user: &Principal) -> Result<()> {
    if user.scope.unrestricted() {
        return Ok(());
    }
    let chats = with_pool!(app.db, |pool| sqlx::query_as::<_, (i64, i64, String)>(
        "SELECT CAST(account_id AS BIGINT),id,ref FROM chats WHERE ref IS NOT NULL"
    )
    .fetch_all(pool)
    .await)?;
    if chats.iter().any(|(a, id, r)| user.scope.allows(*a, *id, r)) {
        Ok(())
    } else {
        Err(forbidden("No chat granted"))
    }
}
fn document(s: &str) -> Option<i64> {
    if s.len() > 19 || !digits(s) {
        return None;
    }
    s.parse().ok().filter(|id| *id > 0)
}

#[derive(sqlx::FromRow)]
struct Emoji {
    document_id: i64,
    file_name: Option<String>,
    downloaded: Option<i32>,
    alt: Option<String>,
    text_color: Option<i32>,
}
impl Emoji {
    fn ready(&self) -> Option<(&str, &'static str)> {
        if self.downloaded != Some(1) {
            return None;
        }
        let name = self.file_name.as_deref()?;
        let (id, ext) = name.split_once('.')?;
        if id != self.document_id.to_string() {
            return None;
        }
        Some((
            name,
            match ext {
                "webp" => "image",
                "tgs" => "tgs",
                "webm" => "webm",
                _ => return None,
            },
        ))
    }
}
async fn read_emoji(app: &App, ids: &[i64]) -> Result<Vec<Emoji>> {
    Ok(with_pool!(app.db, |pool| {
        let mut q = sqlx::QueryBuilder::new(
            "SELECT document_id,file_name,downloaded,alt,text_color FROM custom_emoji WHERE document_id IN (",
        );
        let mut values = q.separated(",");
        for &id in ids {
            values.push_bind(id);
        }
        q.push(")").build_query_as::<Emoji>().fetch_all(pool).await
    })?)
}
pub(super) async fn emoji_info(
    State(app): State<Shared>,
    Extension(user): Extension<Principal>,
    Query(args): Query<Args>,
) -> Result<Json<Value>> {
    let raw = args.get("ids").ok_or_else(|| {
        Error::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!([{
                "type":"missing","loc":["query","ids"],"msg":"Field required","input":null
            }]),
        )
    })?;
    some_chat(&app, &user).await?;
    let ids = raw
        .split(',')
        .take(101)
        .map(document)
        .collect::<Option<Vec<_>>>()
        .filter(|v| v.len() <= 100)
        .ok_or_else(|| {
            Error::new(
                StatusCode::BAD_REQUEST,
                json!("ids must be 1 to 100 document ids"),
            )
        })?;
    let root = app.resolved_root();
    let mut answer = json!({});
    for row in read_emoji(&app, &ids).await? {
        let kind = match (row.ready(), root.as_deref()) {
            (Some((name, kind)), Some(root))
                if files::contained(root, &root.join("_emoji").join(name))
                    .await
                    .is_some_and(|path| files::inline(&path).is_some()) =>
            {
                Some(kind)
            }
            _ => None,
        };
        answer[row.document_id.to_string()] = json!({"kind":kind,"alt":row.alt,"text_color":row.text_color.unwrap_or(0)!=0,"ready":kind.is_some()});
    }
    Ok(Json(answer))
}
pub(super) async fn emoji(
    State(app): State<Shared>,
    Extension(user): Extension<Principal>,
    Params(raw): Params<String>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response> {
    let root = app.root()?;
    some_chat(&app, &user).await?;
    let id = document(&raw).ok_or_else(no_file)?;
    let row = read_emoji(&app, &[id]).await?.pop().ok_or_else(no_file)?;
    let (name, _) = row.ready().ok_or_else(no_file)?;
    let path = files::contained(&root, &root.join("_emoji").join(name))
        .await
        .ok_or_else(no_file)?;
    let mime = files::inline(&path).ok_or_else(no_file)?;
    files::serve(
        &path,
        &headers,
        method == Method::HEAD,
        mime,
        None,
        "private, max-age=31536000, immutable",
    )
    .await
}

type MessageKey = (i64, i64, i64);
type Entry = (std::time::Instant, Option<i64>);

#[derive(Default)]
pub(super) struct Senders(tokio::sync::Mutex<HashMap<MessageKey, Entry>>);

impl Senders {
    async fn lookup(&self, db: &Database, chat: &Chat, message: i64) -> Result<Option<i64>> {
        let key = (chat.account, chat.id, message);
        if let Some(&(time, sender)) = self.0.lock().await.get(&key)
            && time.elapsed().as_secs() < 300
        {
            return Ok(sender);
        }
        let sender = with_pool!(db, |pool| sqlx::query_scalar::<_, Option<i64>>(
            "SELECT sender_id FROM messages WHERE account_id=$1 AND chat_id=$2 AND id=$3"
        )
        .bind(chat.account)
        .bind(chat.id)
        .bind(message)
        .fetch_optional(pool)
        .await)?
        .flatten();

        let mut cache = self.0.lock().await;
        if cache.len() >= 4096 {
            cache.clear();
        }
        cache.insert(key, (std::time::Instant::now(), sender));
        Ok(sender)
    }
}
