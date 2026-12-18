// SPDX-License-Identifier: GPL-3.0-or-later
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Parts {
    pub media: Vec<Value>,
    pub versions: Vec<Value>,
    pub earlier: Vec<Value>,
    pub history: Vec<Value>,
    pub snapshots: Vec<Value>,
    pub transcripts: Vec<Value>,
    pub reactions: Vec<Value>,
}

fn parsed(value: &Value) -> Value {
    value
        .as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default()
}

fn flag(value: &Value) -> bool {
    value.as_i64().is_some_and(|n| n != 0)
}

fn versions(mut texts: Vec<Value>, earlier: Vec<Value>) -> Vec<Value> {
    // Equal dates pair with the last stored text. Keep unmatched media as
    // separate versions and preserve capture order when dates tie.
    let mut by_date = HashMap::new();
    for (index, text) in texts.iter_mut().enumerate() {
        by_date.insert(text["date"].clone(), index);
        let entities = parsed(&text["entities"]);
        let rich = parsed(&text["rich_message"]);
        text["entities"] = if entities.as_array().is_some_and(|a| !a.is_empty()) {
            entities
        } else {
            Value::Null
        };
        text["rich_message"] = if rich.as_object().is_some_and(|a| !a.is_empty()) {
            rich
        } else {
            Value::Null
        };
        text["media"] = json!([]);
    }
    for mut media in earlier {
        let fields = media.as_object_mut().unwrap();
        let date = fields.shift_remove("date").unwrap();
        let captured = fields.shift_remove("captured_at").unwrap();
        let source = fields.shift_remove("source").unwrap();
        let index = *by_date.entry(date.clone()).or_insert_with(|| {
            texts.push(
                json!({"text":null,"date":date,"captured_at":captured,"source":source,
                "entities":null,"rich_message":null,"media":[],"media_only":true}),
            );
            texts.len() - 1
        });
        texts[index]["media"].as_array_mut().unwrap().push(media);
    }
    texts.sort_by(|a, b| a["date"].as_str().cmp(&b["date"].as_str()));
    texts
}

fn chat_message(row: &mut Value, render: bool) -> Value {
    let raw = parsed(&row["raw_data"]);
    let name = ta_messages::resolve_sender_display_name(
        row["sender_name"].as_str(),
        row["first_name"].as_str(),
        row["last_name"].as_str(),
        row["username"].as_str(),
    )
    .unwrap_or_else(|| "Unknown".into());
    let mut msg = json!({
        "id":row["id"],"date":row["date"],"sender":{"name":name,"username":row["username"]},
        "text":row["text"].take(),"is_outgoing":flag(&row["is_outgoing"]),"reply_to":row["reply_to_msg_id"],
        "is_deleted":flag(&row["is_deleted"]),"deleted_at":row["deleted_at"],
        "edit_date":row["edit_date"],"edit_hide":row["edit_hide"].as_i64(),
        "media":[],
    });
    let mut payload = json!({});
    for &key in ta_messages::MEDIA_PAYLOAD_KEYS {
        if let Some(value) = raw.get(key) {
            payload[key] = value.clone();
        }
    }
    if payload != json!({}) {
        msg["media_payload"] = payload;
    }
    if render {
        msg["raw"] = if raw.is_object() { raw } else { json!({}) };
        msg["reply_to_text"] = row["reply_to_text"].take();
        msg["is_pinned"] = flag(&row["is_pinned"]).into();
    }
    msg
}

pub(super) fn assemble(mut row: Value, mut parts: Parts, backup: bool, render: bool) -> Value {
    // Recovery exports retain the raw JSON string, integer flags and sender
    // snapshot. Only the single-chat format substitutes a display name.
    let mut msg = if backup {
        row["sender_name"] = json!(
            row["sender_name"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        );
        row["is_deleted"] = row["is_deleted"].as_i64().unwrap_or_default().into();
        row["edit_hide"] = json!(row["edit_hide"].as_i64());
        row
    } else {
        chat_message(&mut row, render)
    };
    if render {
        for media in &mut parts.media {
            media["downloaded"] = flag(&media["downloaded"]).into();
        }
        msg["reactions"] = Value::Array(parts.reactions);
    }
    msg["media"] = Value::Array(parts.media);
    for item in &mut parts.transcripts {
        for field in ["models", "words", "segments"] {
            let list = parsed(&item[field]);
            item[field] = if list.is_array() { list } else { json!([]) };
        }
    }
    if !backup && !parts.transcripts.is_empty() {
        msg["transcripts"] = Value::Array(std::mem::take(&mut parts.transcripts));
    }
    msg["versions"] = Value::Array(versions(parts.versions, parts.earlier));
    msg["reaction_history"] = Value::Array(parts.history);
    for item in &mut parts.snapshots {
        let value = parsed(&item["payload"]);
        item["payload"] = if item["payload"] == "" {
            json!({})
        } else if value.is_object() {
            value
        } else {
            Value::Null
        };
    }
    msg["snapshots"] = Value::Array(parts.snapshots);
    if !parts.transcripts.is_empty() {
        msg["transcripts"] = Value::Array(parts.transcripts);
    }
    msg
}
