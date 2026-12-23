use crate::{
    Chat, Result,
    db::{Args, number},
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::Path,
    sync::Arc,
    time::SystemTime,
};

pub fn document_ids(entities: &mut Value) {
    if let Some(items) = entities.as_array_mut() {
        for item in items {
            let id = &item["document_id"];
            if id.is_i64() || id.is_u64() {
                item["document_id"] = Value::String(id.to_string());
            }
        }
    }
}

pub fn decode(value: &Value) -> Value {
    value
        .as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default()
}

fn has_path(path: &str, root: &Path) -> bool {
    let path = path.replace('\\', "/");
    let absolute = path.starts_with('/')
        || (path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && path.as_bytes().get(1) == Some(&b':'));
    let tail = if absolute {
        path.strip_prefix(&format!("{}/", root.display()))
            .or_else(|| path.rsplit_once("/media/").map(|(_, s)| s))
            .unwrap_or("")
    } else {
        &path
    };
    !tail.is_empty() && !tail.starts_with('/') && !tail.split('/').any(|s| s == "..")
}

fn map_preview(name: &str) -> bool {
    name.strip_prefix("map_")
        .and_then(|s| s.strip_suffix(".jpg").or_else(|| s.strip_suffix(".png")))
        .is_some_and(|s| {
            s.len() == 16
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
}

fn public_media(chat: &Chat, media: &mut Value, message_id: i64) {
    let storage = media["id"].take();
    let kind = media["type"].as_str().unwrap_or_default();
    let key = (!kind.is_empty()).then(|| format!("{message_id}_{kind}"));
    let metadata = matches!(
        kind,
        "contact"
            | "geo"
            | "poll"
            | "venue"
            | "dice"
            | "invoice"
            | "story"
            | "giveaway"
            | "giveaway_results"
            | "geo_live"
            | "game"
            | "unsupported"
    );
    let url = key
        .as_ref()
        .filter(|_| {
            !chat.principal.no_download
                && (!metadata || media["file_name"].as_str().is_some_and(map_preview))
                && media["file_path"]
                    .as_str()
                    .is_some_and(|s| has_path(s, &chat.viewer.media_root))
        })
        .map(|key| {
            const ESCAPE: &percent_encoding::AsciiSet = &NON_ALPHANUMERIC
                .remove(b'_')
                .remove(b'-')
                .remove(b'.')
                .remove(b'~');
            let encoded = utf8_percent_encode(key, ESCAPE);
            let mut url = format!("/media/{}/{encoded}", chat.reference);
            if let Some((_, v)) = storage.as_str().and_then(|id| id.rsplit_once("_v"))
                && !v.is_empty()
                && v.bytes().all(|b| b.is_ascii_digit())
            {
                url.push_str("?v=");
                url.push_str(v);
            }
            url
        });
    media["id"] = json!(key);
    media["url"] = json!(url);
    media["downloaded"] =
        json!(!chat.principal.no_download && media["downloaded"].as_i64().is_some_and(|n| n != 0));
    if chat.principal.no_download {
        media["file_path"] = Value::Null;
        media["no_download"] = json!(true);
    }
}

pub async fn attach(chat: &Chat, rows: &mut [Value], ids: &[i64]) -> Result<()> {
    let mut args = Args::scoped(chat);
    let list = args.ids(ids);
    let mut attachments = args.rows(chat.db(), format!("SELECT message_id,id,type,file_path,file_name,file_size,
        mime_type,width,height,duration,skip_reason,downloaded,content_hash FROM media WHERE account_id=$1 AND chat_id=$2
        AND message_id IN ({list}) ORDER BY message_id,downloaded DESC,id")).await?;
    if !chat.principal.no_download && chat.viewer.transcripts && !attachments.is_empty() {
        // Transcript storage is optional. A failure must not hide the page.
        let _ = transcripts(chat, &mut attachments).await;
    }
    let mut by_message: HashMap<i64, Vec<Value>> = HashMap::new();
    for mut a in attachments.drain(..) {
        let id = number(&a, "message_id")?;
        let object = a.as_object_mut().unwrap();
        object.remove("message_id");
        object.remove("content_hash");
        by_message.entry(id).or_default().push(a);
    }
    for (row, &id) in rows.iter_mut().zip(ids) {
        let raw = &mut row["raw_data"];
        if let Some(entities) = raw.get_mut("entities") {
            document_ids(entities);
        }
        if chat.principal.no_download
            && let Some(contact) = raw.get_mut("contact").and_then(Value::as_object_mut)
        {
            contact.remove("vcard");
        }
        let joined = row.as_object_mut().unwrap().remove("attachment");
        let picked = by_message.get(&id).and_then(|items| match joined {
            Some(key) => items
                .iter()
                .find(|a| a["id"] == key && a["type"].as_str().is_some_and(|s| !s.is_empty())),
            None => items.first(),
        });
        row["media"] = picked.cloned().unwrap_or_default();
        if picked.is_some() {
            public_media(chat, &mut row["media"], id);
        }
    }
    Ok(())
}

// Avoid rescanning a shared avatar directory on every refresh. A new or
// removed avatar changes the directory stamp and invalidates the index.
#[derive(Default)]
pub(crate) struct Avatars {
    listing: tokio::sync::Mutex<Option<AvatarIndex>>,
}

// File names per id in one avatar folder; the account rule picks among them per request.
type AvatarNames = Arc<HashMap<i64, Vec<String>>>;

struct AvatarIndex {
    modified: SystemTime,
    ids: AvatarNames,
}

impl Avatars {
    async fn ids(&self, path: &Path) -> std::io::Result<AvatarNames> {
        let mut listing = self.listing.lock().await;
        let modified = tokio::fs::metadata(&path).await?.modified()?;
        if let Some(old) = listing.as_ref()
            && old.modified == modified
        {
            return Ok(old.ids.clone());
        }
        let mut ids = HashMap::<i64, Vec<String>>::new();
        let mut dir = tokio::fs::read_dir(path).await?;
        while let Some(entry) = dir.next_entry().await? {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if let Some(id) = name
                .strip_suffix(".jpg")
                .and_then(|s| s.split('_').next())
                .and_then(|s| s.parse::<i64>().ok())
            {
                ids.entry(id).or_default().push(name.to_owned());
            }
        }
        let ids = Arc::new(ids);
        *listing = Some(AvatarIndex {
            modified,
            ids: ids.clone(),
        });
        Ok(ids)
    }
}

pub async fn senders(chat: &Chat, rows: &mut [Value], source: ta_db::SenderSource) -> Result<()> {
    let root = &chat.viewer.media_root;
    // A user sender takes its avatar from the users folder. A negative sender
    // is a group or a channel. Only the open chat itself, where an anonymous
    // admin posts as the group (#862), takes its own avatar: the reader is
    // entitled to that chat and maybe to no other.
    let senders: HashSet<i64> = rows
        .iter()
        .filter_map(|r| r["sender_id"].as_i64())
        .filter(|&n| n > 0 || n == chat.id)
        .collect();
    let user_ids = if senders.iter().any(|&n| n > 0) {
        chat.viewer
            .avatars
            .ids(&root.join("avatars/users"))
            .await
            .unwrap_or_default()
    } else {
        Arc::default()
    };
    let chat_ids = if chat.id < 0 && senders.contains(&chat.id) {
        chat.viewer
            .chat_avatars
            .ids(&root.join("avatars/chats"))
            .await
            .unwrap_or_default()
    } else {
        Arc::default()
    };
    let files = |id: i64| if id > 0 { &user_ids } else { &chat_ids }.get(&id);
    // The sender route serves by this account's avatar rule, so advertise a
    // URL only when that rule admits a cached file.
    let pairs: Vec<(i32, i64)> = senders
        .iter()
        .copied()
        .filter(|&id| files(id).is_some())
        .filter_map(|id| Some((i32::try_from(chat.account).ok()?, id)))
        .collect();
    let rules = chat.db().avatar_photos(&pairs, source).await;
    let has_avatar = |id: i64| {
        let rule = i32::try_from(chat.account)
            .ok()
            .and_then(|account| rules.get(&(account, id)))
            .cloned()
            .unwrap_or_default();
        senders.contains(&id)
            && files(id).is_some_and(|names| names.iter().any(|n| rule.allows(n, id)))
    };
    let scope = &chat.principal.scope;
    // Match search and the account picker. Direct account grants take precedence
    // over chat refs. The display filter only controls which chats we show.
    let mut visible = scope.allowed_accounts();
    let mut holders = BTreeSet::new();
    if visible.is_none()
        && let Some(refs) = scope.allowed_chat_refs()
    {
        holders.insert(chat.account);
        let other: Vec<_> = rows
            .iter()
            .filter_map(|r| r["sender_account_id"].as_i64())
            .filter(|&id| id != chat.account)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        for group in other.chunks(500) {
            let mut args = Args::default();
            let list = args.ids(group);
            for r in args
                .rows(
                    chat.db(),
                    format!("SELECT account_id,ref FROM chats WHERE account_id IN ({list})"),
                )
                .await?
            {
                if r["ref"].as_str().is_some_and(|name| refs.contains(name)) {
                    holders.insert(number(&r, "account_id")?);
                }
            }
        }
        visible = Some(&holders);
    }
    for row in rows {
        if let Some(visible) = visible
            && row["sender_account_id"]
                .as_i64()
                .is_some_and(|id| !visible.contains(&id))
        {
            row["sender_account_id"] = Value::Null;
        }
        row["sender_avatar_url"] = if row["sender_id"].as_i64().is_some_and(has_avatar) {
            json!(format!("/media/avatar/{}/{}", chat.reference, row["id"]))
        } else {
            Value::Null
        };
    }
    Ok(())
}

fn turns(segments: Value) -> Value {
    let mut numbers = HashMap::new();
    let mut turns: Vec<Value> = vec![];
    let mut leading = vec![];
    for segment in segments.as_array().into_iter().flatten() {
        let Some(text) = segment["text"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let label = segment["speaker"].as_str().map(str::trim).filter(|s| {
            !s.is_empty()
                && !s.contains('?')
                && !matches!(s.to_ascii_lowercase().as_str(), "unknown" | "none" | "null")
        });
        let next = numbers.len() + 1;
        let speaker = label.map(|s| *numbers.entry(s).or_insert(next));
        if let Some(last) = turns.last_mut()
            && speaker.is_none_or(|n| last["speaker"] == n)
        {
            last["text"] = json!(format!(
                "{} {text}",
                last["text"].as_str().unwrap_or_default()
            ));
        } else {
            leading.push(text);
            if let Some(n) = speaker {
                turns.push(json!({"speaker":n,"text":leading.join(" ")}));
                leading.clear();
            }
        }
    }
    if numbers.len() > 1 {
        Value::Array(turns)
    } else {
        Value::Null
    }
}

fn direct_transcripts_sql(media_ids: &str) -> String {
    format!(
        "SELECT t.media_id AS owner_id,t.id,t.status,t.error,t.text,t.language,t.source,
        t.engine_name,t.engine_version,t.preset,t.models,t.confidence,t.duration_s,t.requested_at,
        t.completed_at,t.segments FROM media_transcripts t
        WHERE t.account_id=$1 AND t.media_id IN ({media_ids}) ORDER BY t.id DESC"
    )
}

fn twin_transcripts_sql(hashes: &str) -> String {
    // Materialize the idempotency_key lookup so SQLite uses
    // ix_media_transcripts_idempotency_key instead of scanning every
    // status='done' or account_id row, then check ownership on the small
    // candidate set.
    format!(
        "WITH candidates AS MATERIALIZED (
            SELECT t.id,t.account_id,t.media_id,t.idempotency_key,t.status,t.error,t.text,
                t.language,t.source,t.engine_name,t.engine_version,t.preset,t.models,
                t.confidence,t.duration_s,t.requested_at,t.completed_at,t.segments
            FROM media_transcripts t WHERE t.idempotency_key IN ({hashes})
        )
        SELECT c.id,c.media_id,c.idempotency_key,c.status,c.error,c.text,c.language,c.source,
            c.engine_name,c.engine_version,c.preset,c.models,c.confidence,c.duration_s,
            c.requested_at,c.completed_at,c.segments,
            CASE WHEN EXISTS (SELECT 1 FROM media o WHERE o.account_id=$1 AND o.id=c.media_id
                    AND o.chat_id=$2)
                OR EXISTS (SELECT 1 FROM media_versions v WHERE v.account_id=$1
                    AND v.media_id=c.media_id AND v.chat_id=$2)
                THEN 1 ELSE 0 END AS owned_in_chat,
            CASE WHEN NOT EXISTS (SELECT 1 FROM media o WHERE o.account_id=$1 AND o.id=c.media_id)
                AND NOT EXISTS (SELECT 1 FROM media_versions v WHERE v.account_id=$1
                    AND v.media_id=c.media_id)
                THEN 1 ELSE 0 END AS orphan_owner
        FROM candidates c WHERE c.account_id=$1 AND c.status='done' ORDER BY c.id DESC"
    )
}

fn shape_transcript(t: &mut Value) {
    let segments = t
        .as_object_mut()
        .unwrap()
        .remove("segments")
        .unwrap_or_default();
    t["turns"] = turns(decode(&segments));
    let models = decode(&t["models"]);
    t["models"] = if models.is_array() { models } else { json!([]) };
}

async fn transcripts(chat: &Chat, attachments: &mut [Value]) -> Result<()> {
    let media_ids: Vec<&str> = attachments
        .iter()
        .filter_map(|a| a["id"].as_str())
        .collect();
    if media_ids.is_empty() {
        return Ok(());
    }
    let mut direct_args = Args::default();
    direct_args.id(chat.account);
    let list = direct_args.texts(&media_ids);
    let mut views: HashMap<String, Vec<Value>> = HashMap::new();
    for mut t in direct_args
        .rows(chat.db(), direct_transcripts_sql(&list))
        .await?
    {
        let owner = t
            .as_object_mut()
            .unwrap()
            .remove("owner_id")
            .unwrap_or_default();
        shape_transcript(&mut t);
        views
            .entry(owner.as_str().unwrap_or_default().to_owned())
            .or_default()
            .push(t);
    }

    // Only a media item without direct transcripts falls back to identical
    // audio in this account. This includes rows left behind by twin cleanup.
    // A known owner must be in this chat. After twin cleanup only the storage
    // id remains, so match the literal chat_message_ prefix.
    let mut missing_by_hash: HashMap<&str, Vec<(&str, i64)>> = HashMap::new();
    for a in attachments.iter() {
        let Some(id) = a["id"].as_str() else {
            continue;
        };
        if views.contains_key(id) {
            continue;
        }
        let Some(hash) = a["content_hash"].as_str() else {
            continue;
        };
        let message_id = number(a, "message_id")?;
        missing_by_hash
            .entry(hash)
            .or_default()
            .push((id, message_id));
    }
    if !missing_by_hash.is_empty() {
        let hashes: Vec<&str> = missing_by_hash.keys().copied().collect();
        let mut twin_args = Args::scoped(chat);
        let hash_list = twin_args.texts(&hashes);
        for mut t in twin_args
            .rows(chat.db(), twin_transcripts_sql(&hash_list))
            .await?
        {
            let object = t.as_object_mut().unwrap();
            let media_id = object.remove("media_id").unwrap_or_default();
            let media_id = media_id.as_str().unwrap_or_default();
            let key = object.remove("idempotency_key").unwrap_or_default();
            let key = key.as_str().unwrap_or_default();
            let owned_in_chat = object
                .remove("owned_in_chat")
                .and_then(|v| v.as_i64())
                .is_some_and(|n| n != 0);
            let orphan_owner = object
                .remove("orphan_owner")
                .and_then(|v| v.as_i64())
                .is_some_and(|n| n != 0);
            shape_transcript(&mut t);
            let Some(owners) = missing_by_hash.get(key) else {
                continue;
            };
            for &(owner_id, message_id) in owners {
                let allowed = owned_in_chat
                    || (orphan_owner
                        && media_id.starts_with(&format!("{}_{}_", chat.id, message_id)));
                if allowed {
                    views
                        .entry(owner_id.to_owned())
                        .or_default()
                        .push(t.clone());
                }
            }
        }
    }
    for a in attachments {
        let rows = views
            .remove(a["id"].as_str().unwrap_or_default())
            .unwrap_or_default();
        let mime = a["mime_type"]
            .as_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let kind = a["type"].as_str().unwrap_or_default();
        if !rows.is_empty()
            || matches!(kind, "voice" | "audio" | "video" | "video_note")
            || (kind == "document" && (mime.starts_with("audio/") || mime.starts_with("video/")))
        {
            a["transcript"] = rows
                .iter()
                .find(|t| t["status"] == "done")
                .cloned()
                .unwrap_or_default();
            a["transcripts"] = Value::Array(rows);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{direct_transcripts_sql, twin_transcripts_sql};
    use sqlx::{AssertSqlSafe, Row};
    use ta_db::Database;

    #[tokio::test]
    async fn sqlite_transcript_queries_use_indexes_without_scanning_all_transcripts() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.migrate().await.unwrap();
        let Database::Sqlite(pool) = &db else {
            unreachable!()
        };

        let direct_sql = format!("EXPLAIN QUERY PLAN {}", direct_transcripts_sql("$2,$3,$4"));
        let direct_plan: Vec<String> = sqlx::query(AssertSqlSafe(direct_sql))
            .bind(1_i64)
            .bind("m1")
            .bind("m2")
            .bind("m3")
            .fetch_all(pool)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get::<String, _>(3))
            .collect();
        assert!(
            direct_plan.iter().any(|line| {
                line.contains("ix_media_transcripts_account_media")
                    && line.contains("account_id=? AND media_id=?")
            }),
            "direct query must use (account_id, media_id) index, got: {direct_plan:?}"
        );
        assert!(
            !direct_plan.iter().any(|line| line.starts_with("SCAN t")),
            "direct query must not scan media_transcripts, got: {direct_plan:?}"
        );

        let twin_sql = format!("EXPLAIN QUERY PLAN {}", twin_transcripts_sql("$3,$4,$5"));
        let twin_plan: Vec<String> = sqlx::query(AssertSqlSafe(twin_sql))
            .bind(1_i64)
            .bind(8_i64)
            .bind("h1")
            .bind("h2")
            .bind("h3")
            .fetch_all(pool)
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.get::<String, _>(3))
            .collect();
        assert!(
            twin_plan.iter().any(|line| {
                line.contains("ix_media_transcripts_idempotency_key")
                    && line.contains("idempotency_key=?")
            }),
            "twin query must use ix_media_transcripts_idempotency_key, got: {twin_plan:?}"
        );
        assert!(
            !twin_plan
                .iter()
                .any(|line| line.contains("ix_media_transcripts_status")
                    || line.contains("(account_id=?)")
                    || line.starts_with("SCAN t")),
            "twin query must not scan by status or account_id alone, got: {twin_plan:?}"
        );
        assert!(
            !twin_plan
                .iter()
                .any(|line| line.starts_with("SCAN o") || line.starts_with("SCAN v")),
            "ownership checks must use indexes on media and media_versions, got: {twin_plan:?}"
        );
    }
}
