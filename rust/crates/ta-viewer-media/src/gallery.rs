use super::*;

pub(super) async fn counts(
    State(app): State<Shared>,
    Extension(user): Extension<Principal>,
    Params(reference): Params<String>,
) -> Result<Json<Value>> {
    let chat = app.chat(&user, &reference).await?;
    let counts = with_pool!(app.db, |pool| {
        sqlx::query_as::<_,(Option<String>,i64)>(
        "SELECT type,COUNT(*) FROM media WHERE account_id=$1 AND chat_id=$2 AND downloaded=1 GROUP BY type")
        .bind(chat.account).bind(chat.id).fetch_all(pool).await
    })?;
    let mut answer = json!({});
    for (kind, n) in counts {
        answer[kind.as_deref().unwrap_or("None")] = json!(n)
    }
    Ok(Json(answer))
}

#[derive(sqlx::FromRow)]
struct Item {
    id: String,
    message_id: i64,
    kind: Option<String>,
    file_path: Option<String>,
    file_name: Option<String>,
    file_size: Option<i64>,
    mime_type: Option<String>,
    width: Option<i32>,
    height: Option<i32>,
    duration: Option<i32>,
    date: Option<NaiveDateTime>,
    sender_name: Option<String>,
    first_name: Option<String>,
    last_name: Option<String>,
    username: Option<String>,
    text: Option<String>,
    is_deleted: Option<i32>,
    deleted_at: Option<NaiveDateTime>,
}
impl Item {
    fn has_sound(&self) -> bool {
        match self.kind.as_deref() {
            Some("voice" | "audio" | "video" | "video_note") => true,
            Some("document") => self.mime_type.as_ref().is_some_and(|s| {
                let s = s.to_lowercase();
                s.starts_with("audio/") || s.starts_with("video/")
            }),
            _ => false,
        }
    }

    fn wire(
        self,
        chat: i64,
        reference: &str,
        root: Option<&files::Root>,
        transcripts: Option<Vec<Value>>,
    ) -> Value {
        let name = format!(
            "{} {}",
            self.first_name.as_deref().unwrap_or_default(),
            self.last_name.as_deref().unwrap_or_default()
        );
        let sender = [
            self.sender_name.as_deref(),
            Some(&name),
            self.username.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty());
        let key = format!(
            "{}_{}",
            self.message_id,
            self.kind.as_deref().unwrap_or_default()
        );
        let mut item = json!({
            "id":key,"message_id":self.message_id,"chat_id":chat,"type":self.kind,
            "file_name":self.file_name,"file_size":self.file_size,"mime_type":self.mime_type,
            "width":self.width,"height":self.height,"duration":self.duration,"message_date":self.date.map(iso),
            "sender_name":sender,"text":self.text.as_deref().unwrap_or_default(),
            "is_deleted":self.is_deleted.unwrap_or(0)!=0,"deleted_at":self.deleted_at.map(iso),"thumb_url":null,
        });
        if let Some(views) = transcripts
            && (!views.is_empty() || self.has_sound())
        {
            item["transcript"] = json!(views.iter().find(|v| v["status"] == "done"));
            item["transcripts"] = Value::Array(views)
        }
        if let (Some(root), Some(path)) = (root, self.file_path)
            && let Some(relative) = files::relative(root, &path)
        {
            let version = self
                .id
                .rsplit_once("_v")
                .filter(|(_, n)| digits(n))
                .map(|(_, n)| format!("?v={n}"))
                .unwrap_or_default();
            let suffix = format!("{reference}/{}{version}", files::encode(&key));
            item["file_path"] = json!(path);
            item["media_url"] = json!(format!("/media/{suffix}"));
            if thumbnails::video(&relative).is_some() {
                item["thumb_url"] = json!(format!("/media/thumb/320/{suffix}"))
            }
        }
        item
    }
}

fn limit(args: &Args) -> Result<i64> {
    let Some(raw) = args.get("limit") else {
        return Ok(50);
    };
    let value = integer("query", "limit", raw)?;
    let (kind, msg, ctx) = if value < 1 {
        (
            "greater_than_equal",
            "Input should be greater than or equal to 1",
            json!({"ge":1}),
        )
    } else if value > 200 {
        (
            "less_than_equal",
            "Input should be less than or equal to 200",
            json!({"le":200}),
        )
    } else {
        return Ok(value);
    };
    Err(Error::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!([{"type":kind,"loc":["query","limit"],"msg":msg,"input":raw,"ctx":ctx}]),
    ))
}

pub(super) async fn page(
    State(app): State<Shared>,
    Extension(user): Extension<Principal>,
    Params(reference): Params<String>,
    Query(args): Query<Args>,
) -> Result<Json<Value>> {
    let chat = app.chat(&user, &reference).await?;
    let limit = limit(&args)?;
    let before = args.get("before_id").filter(|s| !s.is_empty());
    let after = args.get("after_id").filter(|s| !s.is_empty());
    if before.is_some() && after.is_some() {
        return Err(Error::new(
            StatusCode::BAD_REQUEST,
            json!("before_id and after_id are mutually exclusive"),
        ));
    }
    let forward = after.is_some();
    let empty = || Ok(Json(json!({"items":[],"has_more":false})));
    let cursor = if let Some(key) = before.or(after) {
        let Some((id, kind)) = parse_key(key) else {
            return empty();
        };
        // Skip all storage rows sharing the same public key, including imported twins.
        let sql = if forward {
            "SELECT MAX(id) FROM media WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND COALESCE(type,'')=$4"
        } else {
            "SELECT MIN(id) FROM media WHERE account_id=$1 AND chat_id=$2 AND message_id=$3 AND COALESCE(type,'')=$4"
        };
        let found = with_pool!(app.db, |pool| sqlx::query_scalar::<_, Option<String>>(sql)
            .bind(chat.account)
            .bind(chat.id)
            .bind(id)
            .bind(kind)
            .fetch_one(pool)
            .await)?;
        let Some(storage) = found else { return empty() };
        Some((id, storage))
    } else {
        None
    };
    let types: Vec<_> = args
        .get("types")
        .into_iter()
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let (sort_expr, page_order, outer_order) = if forward {
        (
            "MIN(m.id)",
            " ORDER BY m.message_id,sort_id",
            " ORDER BY m.message_id,p.sort_id",
        )
    } else {
        (
            "MAX(m.id)",
            " ORDER BY m.message_id DESC,sort_id DESC",
            " ORDER BY m.message_id DESC,p.sort_id DESC",
        )
    };
    let mut rows = with_pool!(app.db, |pool| {
        let mut q = sqlx::QueryBuilder::new(
            "WITH page AS (SELECT m.account_id,m.chat_id,MIN(m.id) AS id,m.message_id,",
        );
        q.push(sort_expr)
            .push(" AS sort_id FROM media m WHERE m.downloaded=1 AND m.account_id=")
            .push_bind(chat.account)
            .push(" AND m.chat_id=")
            .push_bind(chat.id);
        if !types.is_empty() {
            q.push(" AND m.type IN (");
            let mut list = q.separated(",");
            for &kind in &types {
                list.push_bind(kind);
            }
            q.push(")");
        }
        if let Some((id, storage)) = &cursor {
            q.push(if forward {
                " AND (m.message_id,m.id) > ("
            } else {
                " AND (m.message_id,m.id) < ("
            })
            .push_bind(*id)
            .push(",")
            .push_bind(storage)
            .push(")");
        }
        q.push(" GROUP BY m.account_id,m.chat_id,m.message_id,COALESCE(m.type,'')")
            .push(page_order)
            .push(" LIMIT ")
            .push_bind(limit + 1)
            .push(")
            SELECT m.id,m.message_id,m.type AS kind,m.file_path,m.file_name,m.file_size,m.mime_type,
                   m.width,m.height,m.duration,s.date,s.sender_name,s.text,s.is_deleted,s.deleted_at,
                   u.first_name,u.last_name,u.username
            FROM page p JOIN media m ON (p.account_id,p.chat_id,p.id)=(m.account_id,m.chat_id,m.id)
            JOIN messages s ON (m.account_id,m.chat_id,m.message_id)=(s.account_id,s.chat_id,s.id)
            LEFT JOIN users u ON u.id=s.sender_id")
            .push(outer_order);
        q.build_query_as::<Item>().fetch_all(pool).await
    })?;
    let more = rows.len() > limit as usize;
    rows.truncate(limit as usize);
    let mut views = if app.options.transcription_enabled && !user.no_download && !rows.is_empty() {
        transcripts(&app, &chat, &rows).await.ok()
    } else {
        None
    };
    let root = (!user.no_download).then(|| app.resolved_root()).flatten();
    let items: Vec<_> = rows
        .into_iter()
        .map(|row| {
            let transcript = views
                .as_mut()
                .map(|map| map.remove(&row.id).unwrap_or_default());
            row.wire(chat.id, &reference, root.as_ref(), transcript)
        })
        .collect();
    Ok(Json(json!({"items":items,"has_more":more})))
}

#[derive(sqlx::FromRow)]
struct Transcript {
    storage: String,
    id: i32,
    status: String,
    error: Option<String>,
    text: Option<String>,
    language: Option<String>,
    source: Option<String>,
    engine_name: Option<String>,
    engine_version: Option<String>,
    preset: Option<String>,
    models: Option<String>,
    confidence: Option<f64>,
    duration_s: Option<f64>,
    requested_at: NaiveDateTime,
    completed_at: Option<NaiveDateTime>,
    segments: Option<String>,
}

fn list(raw: Option<&str>) -> Vec<Value> {
    raw.and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default()
}
fn turns(segments: Vec<Value>) -> Value {
    let mut labels = HashMap::new();
    let mut turns: Vec<(usize, String)> = Vec::new();
    let mut leading = String::new();
    for seg in &segments {
        let Some(text) = seg["text"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let speaker = seg["speaker"].as_str().map(str::trim).filter(|s| {
            !s.contains('?')
                && !matches!(s.to_lowercase().as_str(), "" | "none" | "null" | "unknown")
        });
        if let Some(label) = speaker {
            let n = labels.len() + 1;
            let id = *labels.entry(label).or_insert(n);
            if turns.last().is_none_or(|(last, _)| *last != id) {
                turns.push((id, std::mem::take(&mut leading)))
            }
        }
        let body = turns.last_mut().map(|(_, s)| s).unwrap_or(&mut leading);
        if !body.is_empty() {
            body.push(' ')
        }
        body.push_str(text)
    }
    if labels.len() < 2 {
        return Value::Null;
    }
    Value::Array(
        turns
            .into_iter()
            .map(|(speaker, text)| json!({"speaker":speaker,"text":text}))
            .collect(),
    )
}

// The media row under this account and chat is the entitlement. A matching
// same-account recording is used only when the row has no transcripts of its own,
// and a current or historical owner must belong to this chat. Only a deleted
// twin with neither owner can fall back to the exact chat_message_ prefix.
async fn transcripts(app: &App, chat: &Chat, rows: &[Item]) -> Result<HashMap<String, Vec<Value>>> {
    let records = with_pool!(app.db, |pool| {
        let mut q=sqlx::QueryBuilder::new("SELECT m.id AS storage,t.id,t.status,t.error,t.text,t.language,t.source,
            t.engine_name,t.engine_version,t.preset,t.models,t.confidence,t.duration_s,t.requested_at,t.completed_at,t.segments
            FROM media m JOIN media_transcripts t ON t.account_id=m.account_id AND
            (t.media_id=m.id OR (t.status='done' AND t.idempotency_key=m.content_hash AND NOT EXISTS
             (SELECT 1 FROM media_transcripts d WHERE d.account_id=m.account_id AND d.media_id=m.id)
             AND (EXISTS (SELECT 1 FROM media o WHERE o.account_id=m.account_id AND o.id=t.media_id AND o.chat_id=m.chat_id)
              OR EXISTS (SELECT 1 FROM media_versions v WHERE v.account_id=m.account_id AND v.media_id=t.media_id AND v.chat_id=m.chat_id)
              OR (t.media_id LIKE (m.chat_id || '!_' || m.message_id || '!_%') ESCAPE '!'
               AND NOT EXISTS (SELECT 1 FROM media o WHERE o.account_id=m.account_id AND o.id=t.media_id)
               AND NOT EXISTS (SELECT 1 FROM media_versions v WHERE v.account_id=m.account_id AND v.media_id=t.media_id)))))
            WHERE m.account_id=");
        q.push_bind(chat.account)
            .push(" AND m.chat_id=")
            .push_bind(chat.id)
            .push(" AND m.id IN (");
        let mut list = q.separated(",");
        for row in rows {
            list.push_bind(&row.id);
        }
        q.push(") ORDER BY t.id DESC")
            .build_query_as::<Transcript>()
            .fetch_all(pool)
            .await
    })?;
    let mut views: HashMap<String, Vec<Value>> = HashMap::new();
    for t in records {
        views.entry(t.storage).or_default().push(json!({
            "id":t.id,"status":t.status,"error":t.error,"text":t.text,"language":t.language,
            "source":t.source,"engine_name":t.engine_name,"engine_version":t.engine_version,"preset":t.preset,
            "models":list(t.models.as_deref()),"confidence":t.confidence,"duration_s":t.duration_s,
            "requested_at":iso(t.requested_at),"completed_at":t.completed_at.map(iso),"turns":turns(list(t.segments.as_deref()))
        }))
    }
    Ok(views)
}
