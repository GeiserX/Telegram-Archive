use crate::{
    extract_media_payload, extract_webpage_preview, items, kind, marked_peer_id,
    message_rich_payload, nonempty, payload::plain_label, rich::message_content,
    sender_display_name, snake_case,
};
use serde_json::{Value, json};
use time::{
    Date, OffsetDateTime, PrimitiveDateTime, UtcOffset, format_description::well_known::Iso8601,
};

/// Normalize an ISO date or datetime to the archive's naive UTC representation.
pub fn parse_utc_timestamp(value: &str) -> Option<String> {
    let input = value.trim().replacen(' ', "T", 1);
    let iso = Iso8601::DEFAULT;
    let dt = if !input.contains('T') {
        Date::parse(&input, &iso).ok()?.midnight()
    } else if let Ok(dt) = OffsetDateTime::parse(&input, &iso) {
        if dt.year() < 1 {
            return None;
        }
        let utc = dt.checked_to_offset(UtcOffset::UTC)?;
        PrimitiveDateTime::new(utc.date(), utc.time())
    } else {
        PrimitiveDateTime::parse(&input, &iso).ok()?
    };
    if !(1..=9999).contains(&dt.year()) {
        return None;
    }
    let mut out = format!(
        "{}T{:02}:{:02}:{:02}",
        dt.date(),
        dt.hour(),
        dt.minute(),
        dt.second()
    );
    if dt.microsecond() > 0 {
        out.push_str(&format!(".{:06}", dt.microsecond()));
    }
    Some(out)
}

pub fn message_edit_hide(message: &Value) -> u8 {
    u8::from(message["edit_hide"] == true)
}

pub fn message_seen_at(message: &Value) -> Option<String> {
    ["edit_date", "date"]
        .iter()
        .find_map(|&key| message[key].as_str().and_then(parse_utc_timestamp))
}

pub fn media_read_date(message: &Value) -> Option<String> {
    if message_edit_hide(message) == 1 {
        message["date"].as_str().and_then(parse_utc_timestamp)
    } else {
        message_seen_at(message)
    }
}

pub fn extract_topic_id(message: &Value) -> Option<i64> {
    if kind(&message["action"]) == "MessageActionTopicCreate" {
        return message["id"].as_i64();
    }
    let reply = &message["reply_to"];
    if reply["forum_topic"] != true {
        return None;
    }
    reply["reply_to_top_id"]
        .as_i64()
        .or_else(|| reply["reply_to_msg_id"].as_i64())
}

pub fn extract_forward_origin(message: &Value) -> Option<Value> {
    let fwd = &message["fwd_from"];
    for (id, peer) in [
        ("channel_post", "from_id"),
        ("saved_from_msg_id", "saved_from_peer"),
    ] {
        if let Some(message_id) = fwd[id].as_i64().filter(|&n| n > 0)
            && !fwd[peer].is_null()
        {
            return Some(json!({"chat_id":marked_peer_id(&fwd[peer])?, "message_id":message_id}));
        }
    }
    None
}

pub fn service_action_type(action: &Value) -> String {
    let name = kind(action);
    snake_case(name.strip_prefix("MessageAction").unwrap_or(name))
}

/// For add/remove events the subject is the affected user.
pub fn service_message_text(
    action: &Value,
    actor_name: Option<&str>,
    affected_left: bool,
    affected_joined_self: bool,
) -> Option<String> {
    let who = actor_name.filter(|s| !s.is_empty()).unwrap_or("Someone");
    let title = plain_label(&action["title"]);
    Some(match kind(action) {
        "MessageActionChatJoinedByLink" => format!("{who} joined the group via invite link"),
        "MessageActionChatJoinedByRequest" => format!("{who} joined the group"),
        "MessageActionChatAddUser" if affected_joined_self => format!("{who} joined the group"),
        "MessageActionChatAddUser" => format!("{who} was added to the group"),
        "MessageActionChatDeleteUser" if affected_left => format!("{who} left the group"),
        "MessageActionChatDeleteUser" => format!("{who} was removed from the group"),
        "MessageActionChatEditTitle" => format!("{who} changed the group name to \"{title}\""),
        "MessageActionChatEditPhoto" => format!("{who} changed the group photo"),
        "MessageActionChatDeletePhoto" => format!("{who} removed the group photo"),
        "MessageActionChatCreate" => format!("{who} created the group \"{title}\""),
        "MessageActionChannelCreate" => format!("{who} created the channel \"{title}\""),
        _ => return None,
    })
}

fn service_fields(
    message: &Value,
    sender: Option<i64>,
    name: Option<&str>,
    raw: &mut Value,
    text: &mut String,
) {
    let action = &message["action"];
    raw["service_type"] = "service".into();
    raw["action_type"] = service_action_type(action).into();
    if !action["title"].is_null() {
        raw["new_title"] = plain_label(&action["title"]).into();
    }
    match kind(action) {
        "MessageActionChatMigrateTo" => {
            raw["migrate_to_id"] =
                marked_peer_id(&json!({"_":"PeerChannel","channel_id":action["channel_id"]})).into()
        }
        "MessageActionChannelMigrateFrom" => {
            raw["migrate_from_id"] =
                marked_peer_id(&json!({"_":"PeerChat","chat_id":action["chat_id"]})).into()
        }
        _ => {}
    }
    if !text.is_empty() {
        return;
    }
    let users = items(&action["users"]);
    let joined = sender.is_some() && users.len() == 1 && users[0].as_i64() == sender;
    let left = sender.is_some() && action["user_id"].as_i64() == sender;
    let subject = match kind(action) {
        "MessageActionChatAddUser" if !joined => nonempty(&message["affected_name"]),
        "MessageActionChatDeleteUser" if !left => nonempty(&message["affected_name"]),
        _ => name,
    };
    *text = service_message_text(action, subject, left, joined).unwrap_or_default();
}

/// Build an archive row from one message. Explicit marked chat_id and sender_id
/// override peer_id and from_id. Optional sender and affected_name supply
/// offline display names. Reactions and downloadable files are separate rows.
pub fn message_snapshot(message: &Value) -> Value {
    let (mut text, entities) = message_content(message);
    let mut raw = json!({"entities":entities});
    let sender = message["sender_id"]
        .as_i64()
        .or_else(|| marked_peer_id(&message["from_id"]));
    let name = sender_display_name(&message["sender"]);
    let date = message["date"].as_str().and_then(parse_utc_timestamp);
    let edit_date = message["edit_date"].as_str().and_then(parse_utc_timestamp);
    let seen_at = edit_date.as_deref().or(date.as_deref());
    let media = &message["media"];
    if let Some(preview) = extract_webpage_preview(media) {
        raw["webpage"] = preview;
    }
    if let Some((key, payload)) = extract_media_payload(media, seen_at) {
        raw[key] = payload;
    }
    if let Some(rich) = message_rich_payload(message) {
        raw["rich_message"] = rich;
    }
    if !kind(&message["action"]).is_empty() {
        service_fields(message, sender, name.as_deref(), &mut raw, &mut text);
    }
    if let Some(id) = message["grouped_id"].as_i64().filter(|&i| i != 0) {
        raw["grouped_id"] = id.to_string().into();
    }
    if let Some(author) = nonempty(&message["post_author"]) {
        raw["post_author"] = author.into();
    }
    if let Some(from) = nonempty(&message["fwd_from"]["from_name"]) {
        raw["forward_from_name"] = from.into();
    }
    if let Some(origin) = extract_forward_origin(message) {
        raw["forward_origin"] = origin;
    }
    let reply = &message["reply_to"];
    let target = message["reply_to_msg_id"]
        .as_i64()
        .or_else(|| reply["reply_to_msg_id"].as_i64());
    let quote = target
        .and_then(|_| nonempty(&reply["quote_text"]))
        .map(|q| q.chars().take(100).collect::<String>());
    json!({
        "id": message["id"],
        "chat_id": message["chat_id"].as_i64().or_else(|| marked_peer_id(&message["peer_id"])),
        "sender_id": sender,
        "sender_name": name,
        "text": text,
        "date": date,
        "edit_date": edit_date,
        "edit_hide": message_edit_hide(message),
        "reply_to_msg_id": target,
        "reply_to_top_id": extract_topic_id(message),
        "reply_to_text": quote,
        "forward_from_id": marked_peer_id(&message["fwd_from"]["from_id"]),
        "is_outgoing": u8::from(message["out"] == true),
        "is_pinned": u8::from(message["pinned"] == true),
        "text_may_be_truncated": raw["rich_message"]["part"] == true,
        "raw_data": raw,
    })
}
