//! The integrated viewer receives live frames from the writer. Only a standalone
//! router without a notification bridge needs to sample database changes.
use crate::{
    access::Chat,
    edits::{PendingEdits, Source},
};
use chrono::NaiveDateTime;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, FromRow, Result};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, OnceLock, Weak},
    time::Duration,
};
use ta_db::{Database, SenderSource};
use ta_scope::Limited;
use tokio::sync::{Mutex, broadcast};
use tokio_stream::wrappers::BroadcastStream;

pub type Batch = Arc<Vec<Value>>;
#[derive(Default)]
pub struct Feeds {
    // Limited and unrestricted logins never share a feed: a polled frame
    // carries sender details.
    entries: Mutex<HashMap<(Chat, Limited), Weak<Feed>>>,
    bridged: OnceLock<()>,
}

// Each active subscription group owns a feed. Its edit history is scoped to this account,
// chat and subscription lifetime, even when a chat is reopened immediately.
struct Feed {
    sender: broadcast::Sender<Batch>,
    pending: Mutex<PendingEdits>,
}

impl Feed {
    async fn send(&self, source: Source, mut events: Vec<Value>) {
        if events.is_empty() {
            return;
        }
        // Check and broadcast in one critical section for either arrival order.
        let mut pending = self.pending.lock().await;
        events.retain(|event| pending.should_send(source, event));
        if !events.is_empty() {
            let _ = self.sender.send(Arc::new(events));
        }
    }
}

impl Feeds {
    // The host installs its bridge once, before accepting any subscriptions.
    pub(super) fn attach_bridge(&self) {
        self.bridged.get_or_init(|| ());
    }

    pub async fn subscribe(
        &self,
        db: &Database,
        chat: Chat,
        limited: Limited,
    ) -> Result<BroadcastStream<Batch>> {
        let key = (chat, limited);
        let active = |feeds: &HashMap<(Chat, Limited), Weak<Feed>>| {
            let feed = feeds.get(&key)?.upgrade()?;
            let sender = &feed.sender;
            (sender.receiver_count() > 0).then(|| BroadcastStream::new(sender.subscribe()))
        };
        {
            let feeds = self.entries.lock().await;
            if let Some(stream) = active(&feeds) {
                return Ok(stream);
            }
        }
        // Database work must not serialize subscriptions to unrelated chats.
        let initial = if self.bridged.get().is_some() {
            None
        } else {
            Some(snapshot(db, &key.0, None, db.sender_source(limited).await).await?)
        };
        let mut feeds = self.entries.lock().await;
        feeds.retain(|_, weak| weak.upgrade().is_some());
        if let Some(stream) = active(&feeds) {
            return Ok(stream);
        }
        // Polls arrive in batches. The bridge publishes individual frames,
        // including back-to-back edits in a single transaction.
        let (sender, receiver) = broadcast::channel(if initial.is_some() { 8 } else { 256 });
        let feed = Arc::new(Feed {
            sender,
            pending: Mutex::default(),
        });
        feeds.insert(key.clone(), Arc::downgrade(&feed));
        let Some(mut previous) = initial else {
            // A database insert is not necessarily a live message. In particular,
            // imports and quiet catch-up writes must never generate socket frames.
            tokio::spawn(async move { feed.sender.closed().await });
            return Ok(BroadcastStream::new(receiver));
        };
        let db = db.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = feed.sender.closed() => break,
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
                let source = db.sender_source(limited).await;
                let Ok((current, events)) = poll(&db, &key.0, &previous, source).await else {
                    continue;
                };
                previous = current;
                feed.send(Source::Poll, events).await;
            }
        });
        Ok(BroadcastStream::new(receiver))
    }
}

#[derive(FromRow)]
struct Message {
    id: i64,
    sender_id: Option<i64>,
    sender_name: Option<String>,
    date: NaiveDateTime,
    text: Option<String>,
    reply_to_msg_id: Option<i64>,
    reply_to_top_id: Option<i64>,
    reply_to_text: Option<String>,
    forward_from_id: Option<i64>,
    edit_date: Option<NaiveDateTime>,
    edit_hide: Option<i32>,
    raw_data: Option<String>,
    is_outgoing: i32,
    is_pinned: i32,
    is_deleted: i32,
    deleted_at: Option<NaiveDateTime>,
    first_name: Option<String>,
    last_name: Option<String>,
    username: Option<String>,
    media_id: Option<String>,
    kind: Option<String>,
    file_path: Option<String>,
    file_name: Option<String>,
    file_size: Option<i64>,
    mime_type: Option<String>,
    width: Option<i32>,
    height: Option<i32>,
    duration: Option<i32>,
    skip_reason: Option<String>,
    downloaded: Option<i32>,
}

fn has_path(path: &str) -> bool {
    let path = path.replace('\\', "/");
    let tail = if path.starts_with('/') || path.as_bytes().get(1) == Some(&b':') {
        path.rsplit_once("/media/").map_or("", |(_, tail)| tail)
    } else {
        &path
    };
    !tail.is_empty() && !tail.starts_with('/') && !tail.split('/').any(|p| p == "..")
}

fn map_preview(name: &str) -> bool {
    name.strip_prefix("map_")
        .and_then(|s| s.split_once('.'))
        .is_some_and(|(id, ext)| {
            matches!(ext, "jpg" | "png")
                && id.len() == 16
                && id
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
}

impl Message {
    fn media(&self, chat: &Chat) -> Value {
        let Some(storage) = &self.media_id else {
            return Value::Null;
        };
        let (key, url) = media_links(
            chat,
            Some(self.id),
            self.kind.as_deref(),
            Some(storage),
            self.file_path.as_deref(),
            self.file_name.as_deref(),
        );
        json!({"id":key,"url":url,"type":self.kind,"file_path":self.file_path,"file_name":self.file_name,
            "file_size":self.file_size,"mime_type":self.mime_type,"width":self.width,"height":self.height,
            "duration":self.duration,"skip_reason":self.skip_reason,"downloaded":self.downloaded.map(|v|v!=0)})
    }

    fn into_state(self, chat: &Chat) -> State {
        let mut raw: Value = self
            .raw_data
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or(json!({}));
        if let Some(entities) = raw.get_mut("entities").and_then(Value::as_array_mut) {
            for entity in entities {
                if let Some(id) = entity.get_mut("document_id")
                    && (id.is_i64() || id.is_u64())
                {
                    *id = Value::String(id.to_string());
                }
            }
        }
        State {
            message: json!({"id":self.id,"sender_id":self.sender_id,"sender_name":self.sender_name,
                "date":format!("{:?}",self.date),"text":self.text,"reply_to_msg_id":self.reply_to_msg_id,
                "reply_to_top_id":self.reply_to_top_id,"reply_to_text":self.reply_to_text,
                "forward_from_id":self.forward_from_id,"edit_date":self.edit_date.map(|v|format!("{v:?}")),
                "edit_hide":self.edit_hide,"raw_data":raw,"is_outgoing":self.is_outgoing,
                "first_name":self.first_name,"last_name":self.last_name,"username":self.username,"media":self.media(chat)}),
            media_id: self.media_id,
            pinned: self.is_pinned != 0,
            deleted: self.is_deleted != 0,
            deleted_at: self.deleted_at,
            reactions: vec![],
            transcripts: BTreeMap::new(),
        }
    }
}

pub fn frame(mut event: Value, no_download: bool) -> Value {
    if no_download {
        let target = if event["type"] == "new_message" {
            &mut event["message"]
        } else {
            &mut event
        };
        if let Some(contact) = target
            .pointer_mut("/raw_data/contact")
            .and_then(Value::as_object_mut)
        {
            contact.remove("vcard");
        }
        if let Some(media) = target.get_mut("media").filter(|v| v.is_object()) {
            media["file_path"] = Value::Null;
            media["url"] = Value::Null;
            media["downloaded"] = false.into();
            media["no_download"] = true.into();
        }
    }
    event
}

pub struct State {
    message: Value,
    media_id: Option<String>,
    pinned: bool,
    deleted: bool,
    deleted_at: Option<NaiveDateTime>,
    reactions: Vec<Value>,
    transcripts: BTreeMap<i32, String>,
}

impl State {
    fn edited_since(&self, previous: &Self) -> bool {
        fn spans(raw: &Value) -> &[Value] {
            raw["entities"].as_array().map_or(&[], Vec::as_slice)
        }

        let now = &self.message;
        let old = &previous.message;
        // Download progress and paths can change without a replacement.
        // The storage id changes even before a replacement has a public URL.
        if now["text"] != old["text"]
            || matches!((&previous.media_id, &self.media_id), (Some(a), Some(b)) if a != b)
        {
            return true;
        }

        // Reactions can advance the hidden timestamp. Polls, previews and
        // backfills of previously unknown formatting also update raw_data.
        if now["edit_hide"] == 1 {
            return false;
        }
        let before = &old["raw_data"];
        let after = &now["raw_data"];
        let dated = now["edit_date"] != old["edit_date"] && !now["edit_date"].is_null();
        ((dated || before.get("entities").is_some()) && spans(before) != spans(after))
            || ((dated || before.get("rich_message").is_some())
                && before["rich_message"] != after["rich_message"])
    }
}

type Snapshot = BTreeMap<i64, State>;
const WINDOW: i32 = 256;

// A bounded live window keeps the work independent of total archive size.
// Joins always include account_id, even for shared numeric chat ids.
// On subsequent polls cap the upper edge at the next WINDOW-th arrival
// so a burst cannot skip messages as the window moves forward.
pub async fn snapshot(
    db: &Database,
    chat: &Chat,
    after: Option<i64>,
    source: SenderSource,
) -> Result<Snapshot> {
    let sender = source.join("m");
    let rows = query!(db, fetch_all, Message,
        AssertSqlSafe(format!("WITH recent AS (SELECT * FROM messages WHERE account_id=$1 AND chat_id=$2
           AND id <= COALESCE((SELECT id FROM messages WHERE account_id=$1 AND chat_id=$2 AND id>$3
                                ORDER BY id LIMIT 1 OFFSET $4),$5)
           ORDER BY id DESC LIMIT $6)
         SELECT m.*, u.first_name, u.last_name, u.username, f.id AS media_id, f.type AS kind,
         f.file_path, f.file_name, f.file_size, f.mime_type, f.width, f.height, f.duration, f.skip_reason, f.downloaded
         FROM recent m {sender}
         LEFT JOIN media f ON f.account_id=m.account_id AND f.chat_id=m.chat_id AND f.message_id=m.id
         ORDER BY m.id, COALESCE(f.downloaded,0) DESC, f.id")), chat.account_id, chat.id, after, WINDOW-1, i64::MAX, WINDOW)?;
    let mut state = Snapshot::new();
    // Like the media route, a downloaded row wins over an older pending one.
    for row in rows {
        state.entry(row.id).or_insert_with(|| row.into_state(chat));
    }
    let (Some((&first, _)), Some((&last, _))) = (state.first_key_value(), state.last_key_value())
    else {
        return Ok(state);
    };
    for (id, emoji, count) in query!(
        db,
        fetch_all,
        (i64, String, i64),
        "SELECT message_id, emoji, SUM(count) FROM reactions WHERE account_id=$1 AND chat_id=$2
         AND message_id BETWEEN $3 AND $4 AND removed_at IS NULL GROUP BY message_id, emoji ORDER BY emoji",
        chat.account_id,
        chat.id,
        first, last
    )? {
        if let Some(row) = state.get_mut(&id) {
            row.reactions.push(json!({"emoji":emoji,"count":count}));
        }
    }
    for (id, transcript, status) in query!(
        db,
        fetch_all,
        (i64, i32, String),
        "SELECT m.id,t.id,t.status FROM messages m JOIN media f ON f.account_id=m.account_id
         AND f.chat_id=m.chat_id AND f.message_id=m.id
         JOIN media_transcripts t ON t.account_id=f.account_id AND t.media_id=f.id
         WHERE m.account_id=$1 AND m.chat_id=$2 AND m.id BETWEEN $3 AND $4",
        chat.account_id,
        chat.id,
        first,
        last
    )? {
        if let Some(row) = state.get_mut(&id) {
            row.transcripts.insert(transcript, status);
        }
    }
    Ok(state)
}

// One poll step: the next snapshot and the frames since `previous`.
// A full window that moved forward drops its oldest rows. Those rows are
// evicted and still stored, soft-deleted in the same interval, or
// hard-deleted in the same interval. Only the database can tell them apart.
pub async fn poll(
    db: &Database,
    chat: &Chat,
    previous: &Snapshot,
    source: SenderSource,
) -> Result<(Snapshot, Vec<Value>)> {
    let last = previous.last_key_value().map_or(i64::MIN, |(&id, _)| id);
    let current = snapshot(db, chat, Some(last), source).await?;
    let dropped: BTreeSet<i64> = match current.first_key_value() {
        Some((&first, _)) if current.len() >= WINDOW as usize => previous
            .iter()
            .filter(|&(&id, row)| !row.deleted && id < first)
            .map(|(&id, _)| id)
            .collect(),
        _ => BTreeSet::new(),
    };
    let mut gone = Gone::new();
    for &id in &dropped {
        gone.insert(id, None);
    }
    for (id, deleted, at) in stored(db, chat, &dropped).await? {
        if deleted != 0 {
            gone.insert(id, Some(at));
        } else {
            gone.remove(&id);
        }
    }
    let events = diff(chat, previous, &current, &gone);
    Ok((current, events))
}

// Rows below a full window that did not leave by eviction: `None` for a row
// that no longer exists, `Some(deleted_at)` for a soft-deleted one.
type Gone = BTreeMap<i64, Option<Option<NaiveDateTime>>>;

// The stored state of exactly these ids, at most one window of them.
async fn stored(
    db: &Database,
    chat: &Chat,
    ids: &BTreeSet<i64>,
) -> Result<Vec<(i64, i32, Option<NaiveDateTime>)>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    macro_rules! run {
        ($pool:expr) => {{
            let mut q = sqlx::QueryBuilder::new(
                "SELECT id, is_deleted, deleted_at FROM messages WHERE account_id=",
            );
            q.push_bind(chat.account_id)
                .push(" AND chat_id=")
                .push_bind(chat.id)
                .push(" AND id IN (");
            let mut list = q.separated(",");
            for &id in ids {
                list.push_bind(id);
            }
            list.push_unseparated(")");
            q.build_query_as().fetch_all($pool).await
        }};
    }
    match db {
        Database::Sqlite(pool) => run!(pool),
        Database::Postgres(pool) => run!(pool),
    }
}

#[cfg(test)]
pub fn changes(chat: &Chat, old: &Snapshot, new: &Snapshot) -> Vec<Value> {
    diff(chat, old, new, &Gone::new())
}

// `gone` names rows below a full window that were deleted, not evicted.
fn diff(chat: &Chat, old: &Snapshot, new: &Snapshot, gone: &Gone) -> Vec<Value> {
    let mut out = Vec::new();
    let name = &chat.chat_ref;
    for (&id, row) in new {
        let before = old.get(&id);
        if row.deleted {
            if before.is_some_and(|r| !r.deleted) {
                out.push(
                    json!({"type":"delete","chat_ref":name,"message_id":id,"deletion_mode":"soft",
                    "deleted_at":row.deleted_at.map(|v|format!("{v:?}"))}),
                );
            }
            continue;
        }
        let msg = &row.message;
        if let Some(prev) = before.filter(|r| !r.deleted) {
            if row.edited_since(prev) {
                let mut edit = json!({"type":"edit","chat_ref":name,"message_id":id,
                    "new_text":msg["text"],"edit_date":msg["edit_date"],"edit_hide":msg["edit_hide"]});
                if msg["raw_data"].get("entities").is_some()
                    || prev.message["raw_data"].get("entities").is_some()
                {
                    edit["entities"] = msg["raw_data"]["entities"].clone();
                }
                if msg["media"] != prev.message["media"] || row.media_id != prev.media_id {
                    edit["media"] = msg["media"].clone();
                }
                out.push(edit);
            }
        } else if old.first_key_value().is_none_or(|(&first, _)| id >= first)
            || old.len() < WINDOW as usize
        {
            out.push(json!({"type":"new_message","chat_ref":name,"message":msg}));
        } else {
            continue;
        } // Older row entering the window after a hard delete.
        if before.is_some_and(|r| r.pinned) != row.pinned {
            out.push(json!({"type":"pin","chat_ref":name,"message_ids":[id],"pinned":row.pinned}));
        }
        if before.map_or(&[][..], |r| r.reactions.as_slice()) != row.reactions {
            out.push(json!({"type":"reaction","chat_ref":name,"message_id":id,"reactions":row.reactions}));
        }
        for (key, status) in &row.transcripts {
            if before.and_then(|r| r.transcripts.get(key)) != Some(status) {
                out.push(json!({"type":"transcript","chat_ref":name,"message_id":id,"transcript_id":key,"status":status}));
            }
        }
    }
    for (&id, row) in old {
        if row.deleted || new.contains_key(&id) {
            continue;
        }
        if let Some(Some(at)) = gone.get(&id) {
            out.push(
                json!({"type":"delete","chat_ref":name,"message_id":id,"deletion_mode":"soft",
                "deleted_at":at.map(|v|format!("{v:?}"))}),
            );
        } else if new.len() < WINDOW as usize
            || new.first_key_value().is_some_and(|(&first, _)| id > first)
            || gone.contains_key(&id)
        {
            out.push(json!({"type":"delete","chat_ref":name,"message_id":id,"deletion_mode":"hard","deleted_at":null}));
        }
    }
    out
}

fn media_links(
    chat: &Chat,
    id: Option<i64>,
    kind: Option<&str>,
    storage: Option<&str>,
    path: Option<&str>,
    name: Option<&str>,
) -> (Option<String>, Option<String>) {
    let kind = kind.unwrap_or_default();
    let key = id
        .filter(|_| !kind.is_empty())
        .map(|id| format!("{id}_{kind}"));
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
        .filter(|_| path.is_some_and(has_path) && (!metadata || name.is_some_and(map_preview)))
        .map(|key| {
            let version = storage
                .unwrap_or_default()
                .rsplit_once("_v")
                .map(|(_, v)| v)
                .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                .map_or(String::new(), |v| format!("?v={v}"));
            let key: String = url::form_urlencoded::byte_serialize(key.as_bytes()).collect();
            format!("/media/{}/{key}{version}", chat.chat_ref)
        });
    (key, url)
}
impl Feeds {
    pub async fn publish(&self, chat: &Chat, event: Value) {
        let feeds: Vec<_> = self
            .entries
            .lock()
            .await
            .iter()
            .filter(|((followed, _), _)| followed == chat)
            .filter_map(|(_, feed)| feed.upgrade())
            .collect();
        for feed in feeds {
            if self.bridged.get().is_some() {
                let _ = feed.sender.send(Arc::new(vec![event.clone()]));
            } else {
                feed.send(Source::Notification, vec![event.clone()]).await;
            }
        }
    }
}

pub fn incoming(chat: &Chat, payload: &Value) -> Option<Value> {
    let data = &payload["data"];
    let kind = payload["type"].as_str()?;
    let mut event = json!({"type":kind,"chat_ref":chat.chat_ref});
    let fields: &[&str] = match kind {
        "new_message" => &["message"],
        "edit" => &["message_id", "new_text", "edit_date", "edit_hide"],
        "reaction" => &["message_id"],
        "pin" => &[],
        "delete" => &["message_id", "deleted_at"],
        "transcript" => &["message_id", "transcript_id", "status"],
        _ => return None,
    };
    for key in fields {
        event[*key] = data[*key].clone();
    }
    let field = |key: &str, default: Value| data.get(key).cloned().unwrap_or(default);
    // For the push only. The bridge removes it before the page sees it.
    if let Some(pending) = data["name_pending"].as_bool() {
        event["name_pending"] = pending.into();
    }
    match kind {
        "reaction" => event["reactions"] = field("reactions", json!([])),
        "delete" => event["deletion_mode"] = field("deletion_mode", json!("hard")),
        "pin" => {
            event["message_ids"] = field("message_ids", json!([]));
            event["pinned"] = field("pinned", json!(true));
        }
        "edit" => {
            for key in ["entities", "media"] {
                if let Some(value) = data.get(key) {
                    event[key] = value.clone();
                }
            }
            // The name of a sender that the first event could not name.
            if data["sender_name"].is_string() {
                event["sender_name"] = data["sender_name"].clone();
            }
        }
        _ => {}
    }
    let message = if kind == "new_message" {
        &mut event["message"]
    } else {
        &mut event
    };
    let entities = if kind == "new_message" {
        message.pointer_mut("/raw_data/entities")
    } else {
        message.get_mut("entities")
    };
    if let Some(values) = entities.and_then(Value::as_array_mut) {
        for entity in values {
            if let Some(id) = entity.get_mut("document_id")
                && id.is_number()
            {
                *id = Value::String(id.to_string());
            }
        }
    }
    let id = message["id"]
        .as_i64()
        .or_else(|| message["message_id"].as_i64());
    if let Some(media) = message.get_mut("media").filter(|v| v.is_object()) {
        let mut shaped = json!({});
        for key in [
            "type",
            "file_path",
            "file_name",
            "file_size",
            "mime_type",
            "width",
            "height",
            "duration",
            "skip_reason",
            "downloaded",
        ] {
            shaped[key] = media[key].clone();
        }
        if let Some(n) = media["downloaded"].as_i64() {
            shaped["downloaded"] = json!(n != 0);
        }
        let (key, url) = media_links(
            chat,
            id,
            media["type"].as_str(),
            media["id"].as_str(),
            media["file_path"].as_str(),
            media["file_name"].as_str(),
        );
        shaped["id"] = json!(key);
        shaped["url"] = json!(url);
        *media = shaped;
    }
    Some(event)
}

#[cfg(test)]
mod incoming_tests {
    use super::*;
    #[test]
    fn scoped_notifications_remove_storage_keys_and_preserve_optional_fields() {
        let chat = Chat {
            account_id: 1,
            id: 7,
            chat_ref: "opaque".into(),
        };
        let edit=incoming(&chat,&json!({"type":"edit","data":{"message_id":3,"media":{"id":"private_v2","type":"photo","file_path":"7/a","chat_id":7,"downloaded":1}}})).unwrap();
        assert_eq!(edit["media"]["url"], "/media/opaque/3_photo?v=2");
        assert!(edit["media"].get("chat_id").is_none());
        assert!(edit.get("entities").is_none());
        assert!(frame(edit, true)["media"]["url"].is_null());
        let pin = incoming(&chat, &json!({"type":"pin","data":{}})).unwrap();
        assert_eq!(
            pin,
            json!({"type":"pin","chat_ref":"opaque","message_ids":[],"pinned":true})
        );
        assert_eq!(incoming(&chat, &json!({"type":"other"})), None);
    }
}
