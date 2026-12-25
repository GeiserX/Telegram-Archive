//! Batch reads for the page, always inside a single resolved chat.
use crate::{
    Chat, Result,
    db::{Args, number},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use ta_db::SenderSource;

type ByMessage = HashMap<i64, Vec<Value>>;

async fn batch(chat: &Chat, ids: &[i64], sql: &str) -> Result<ByMessage> {
    let mut args = Args::scoped(chat);
    let sql = sql.replace("{ids}", &args.ids(ids));
    let mut grouped = ByMessage::new();
    for mut row in args.rows(chat.db(), sql).await? {
        let id = number(&row, "message_id")?;
        row.as_object_mut().unwrap().remove("message_id");
        grouped.entry(id).or_default().push(row);
    }
    Ok(grouped)
}

const REPLIES: &str = "SELECT m.id AS message_id,m.text,m.sender_name,u.first_name,u.last_name,u.username,m.raw_data,
    (SELECT a.type FROM media a WHERE a.account_id=m.account_id AND a.chat_id=m.chat_id AND a.message_id=m.id
        ORDER BY a.id LIMIT 1) AS media_type
    FROM messages m {sender}
    WHERE m.account_id=$1 AND m.chat_id=$2 AND m.id IN ({ids})";

fn reply(row: &mut Value, target: &Value) {
    let full = format!(
        "{} {}",
        target["first_name"].as_str().unwrap_or(""),
        target["last_name"].as_str().unwrap_or("")
    );
    let name = [
        target["sender_name"].as_str(),
        Some(&full),
        target["username"].as_str(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|s| !s.is_empty());
    row["reply_to_sender_name"] = json!(name);
    let raw: Value = target["raw_data"]
        .as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    let kind = ["geo_live", "venue", "geo", "contact"]
        .into_iter()
        .find(|k| raw[*k].is_object());
    row["reply_to_media_type"] = json!(
        target["media_type"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or(kind)
    );
    if kind == Some("venue")
        && raw["venue"]["title"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    {
        row["reply_to_media_title"] = raw["venue"]["title"].clone();
    }
    if row["reply_to_text"].as_str().is_none_or(str::is_empty)
        && let Some(text) = target["text"].as_str().filter(|s| !s.is_empty())
    {
        row["reply_to_text"] = Value::String(text.chars().take(100).collect());
    }
}

const SNAPSHOTS: &str = "SELECT message_id,kind,payload,observed_at,source,total FROM (
    SELECT message_id,kind,payload,observed_at,source,
        COUNT(*) OVER (PARTITION BY message_id,kind) AS total,
        ROW_NUMBER() OVER (PARTITION BY message_id,kind ORDER BY id DESC) AS newest
    FROM message_snapshots WHERE account_id=$1 AND chat_id=$2 AND message_id IN ({ids})
) s WHERE newest=1";

fn snapshots(row: &mut Value, snapshots: &[Value]) {
    row["snapshots"] = json!({});
    for s in snapshots {
        let Some(kind) = s["kind"].as_str() else {
            continue;
        };
        let Some(payload) = s["payload"]
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .filter(Value::is_object)
        else {
            continue;
        };
        let raw_key = if kind == "preview" { "webpage" } else { kind };
        row["snapshots"][kind] = json!({"payload":payload,"observed_at":s["observed_at"],
            "source":s["source"],"count":s["total"],"differs_from_first":payload!=row["raw_data"][raw_key]});
    }
}

const REACTIONS: &str = "SELECT message_id,emoji,user_id,count,removed_at FROM reactions
    WHERE account_id=$1 AND chat_id=$2 AND message_id IN ({ids}) ORDER BY message_id,emoji,id";

// Keep the newest 20 states and the evidence for a drop and a subsequent
// return, even when those events fall outside that window.
const HISTORY: &str = "WITH ranked AS (
    SELECT message_id,id,emoji,count,previous_count,observed_at,source,
        COUNT(*) OVER (PARTITION BY message_id) AS total,
        ROW_NUMBER() OVER (PARTITION BY message_id ORDER BY observed_at DESC,id DESC) AS newest,
        ROW_NUMBER() OVER (PARTITION BY message_id,emoji ORDER BY observed_at,id) AS pos
    FROM reaction_history WHERE account_id=$1 AND chat_id=$2 AND message_id IN ({ids})
), drops AS (
    SELECT ranked.*,MAX(pos) OVER (PARTITION BY message_id,emoji) AS last_pos,
        MAX(CASE WHEN count<previous_count THEN pos END) OVER (PARTITION BY message_id,emoji) AS drop_pos
    FROM ranked
), returns AS (
    SELECT drops.*,MIN(CASE WHEN count>0 AND pos>drop_pos THEN pos END)
        OVER (PARTITION BY message_id,emoji) AS back_pos FROM drops
)
SELECT message_id,emoji,count,previous_count,observed_at,source,total FROM returns
WHERE newest<=20 OR pos=last_pos OR pos=drop_pos OR pos=back_pos ORDER BY message_id,observed_at,id";

fn reactions(row: &mut Value, reactions: &[Value], history: Option<&[Value]>) {
    let mut live = BTreeMap::new();
    let mut removed = BTreeMap::new();
    for r in reactions {
        let emoji = r["emoji"].as_str().unwrap_or_default();
        let count = r["count"].as_i64().unwrap_or(1);
        if r["removed_at"].is_null() {
            let entry = live
                .entry(emoji)
                .or_insert_with(|| json!({"emoji":emoji,"count":0,"user_ids":[]}));
            entry["count"] = json!(entry["count"].as_i64().unwrap_or(0) + count);
            if r["user_id"].as_i64().is_some_and(|n| n != 0) {
                entry["user_ids"]
                    .as_array_mut()
                    .unwrap()
                    .push(r["user_id"].clone());
            }
        } else {
            let entry = removed
                .entry(emoji)
                .or_insert_with(|| json!({"emoji":emoji,"count":0,"back_at":null}));
            entry["count"] =
                json!(entry["count"].as_i64().unwrap_or(0) + if count == 0 { 1 } else { count });
            entry["count_before"] = entry["count"].clone();
            if entry["removed_at"].as_str() < r["removed_at"].as_str() {
                entry["removed_at"] = r["removed_at"].clone();
            }
        }
    }
    removed.retain(|emoji, _| !live.contains_key(emoji));
    row["reactions"] = Value::Array(live.into_values().collect());
    let Some(history) = history else { return };
    let mut seen = HashSet::new();
    let mut states = vec![];
    for state in history {
        let emoji = state["emoji"].as_str().unwrap_or_default();
        if seen.insert(emoji) {
            removed.remove(emoji);
        }
        let count = state["count"].as_i64().unwrap_or(0);
        if let Some(before) = state["previous_count"].as_i64().filter(|n| *n > count) {
            removed.insert(
                emoji,
                json!({"emoji":emoji,"count":before-count,"count_before":before,
                "removed_at":state["observed_at"],"back_at":null}),
            );
        } else if count > 0
            && let Some(drop) = removed.get_mut(emoji)
            && drop["count"] == drop["count_before"]
            && drop["back_at"].is_null()
        {
            drop["back_at"] = state["observed_at"].clone();
        }
        let mut public = state.clone();
        public.as_object_mut().unwrap().remove("total");
        states.push(public);
    }
    let mut drops: Vec<_> = removed.into_values().collect();
    drops.sort_by(|a, b| {
        b["removed_at"]
            .as_str()
            .cmp(&a["removed_at"].as_str())
            .then(b["emoji"].as_str().cmp(&a["emoji"].as_str()))
    });
    row["removed_reactions"] = Value::Array(drops);
    let total = history
        .first()
        .and_then(|h| h["total"].as_u64())
        .unwrap_or_default();
    row["reaction_history_omitted"] = json!(total.saturating_sub(states.len() as u64));
    row["reaction_history"] = Value::Array(states);
}

pub async fn attach(
    chat: &Chat,
    rows: &mut [Value],
    ids: &[i64],
    date: bool,
    source: SenderSource,
) -> Result<()> {
    let targets: Vec<_> = rows
        .iter()
        .filter_map(|r| r["reply_to_msg_id"].as_i64())
        .filter(|n| *n != 0)
        .collect();
    let replies = if targets.is_empty() {
        ByMessage::new()
    } else {
        batch(
            chat,
            &targets,
            &REPLIES.replace("{sender}", &source.join("m")),
        )
        .await?
    };
    let active = batch(chat, ids, REACTIONS).await?;
    let (snap, history) = if date {
        (ByMessage::new(), ByMessage::new())
    } else {
        (
            batch(chat, ids, SNAPSHOTS).await?,
            batch(chat, ids, HISTORY).await?,
        )
    };
    for (row, id) in rows.iter_mut().zip(ids) {
        if let Some(target) = row["reply_to_msg_id"].as_i64().filter(|n| *n != 0) {
            reply(
                row,
                replies
                    .get(&target)
                    .and_then(|v| v.first())
                    .unwrap_or(&Value::Null),
            );
        }
        if !date {
            snapshots(row, snap.get(id).map_or(&[], Vec::as_slice));
        }
        reactions(
            row,
            active.get(id).map_or(&[], Vec::as_slice),
            (!date).then(|| history.get(id).map_or(&[][..], Vec::as_slice)),
        );
    }
    Ok(())
}
