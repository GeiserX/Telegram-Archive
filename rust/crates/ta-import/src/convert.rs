use jiff::{Timestamp, civil::DateTime, tz::TimeZone};
use serde_json::{Map, Value, json};

const CHANNEL_OFFSET: i64 = 1_000_000_000_000;

pub fn derive_chat_id(id: i64, kind: &str) -> Option<i64> {
    match kind {
        "private_group" => id.checked_neg(),
        "private_supergroup" | "public_supergroup" | "private_channel" | "public_channel" => {
            (-CHANNEL_OFFSET).checked_sub(id)
        }
        _ => Some(id),
    }
}

pub fn parse_from_id(id: &str) -> Option<i64> {
    for (prefix, kind) in [
        ("user", "personal_chat"),
        ("group", "private_group"),
        ("channel", "public_channel"),
    ] {
        if let Some(number) = id.strip_prefix(prefix) {
            return derive_chat_id(number.trim().parse().ok()?, kind);
        }
    }
    None
}

pub(crate) fn integer(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str()?.trim().parse().ok())
}

/// A number that is no usable ID: 9.x takes less than 2^63 on both sides
/// (telegram_import.py:1141).
pub(crate) fn out_of_range(value: &Value) -> bool {
    value.as_i64().is_none_or(|id| id == i64::MIN)
        && value.as_f64().is_some_and(|id| id.abs() >= 2_f64.powi(63))
}

pub fn flatten_text(text: &Value) -> String {
    match text {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| item.as_str().or_else(|| item["text"].as_str()))
            .collect(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => other.to_string(),
    }
}

fn naive_utc(ts: Timestamp) -> DateTime {
    TimeZone::UTC.to_datetime(ts)
}

fn timestamp(msg: &Value, unix: &str, iso: &str) -> Option<DateTime> {
    let valid = |dt: &DateTime| dt.year() > 0;
    if let Some(dt) = integer(&msg[unix])
        .and_then(|s| Timestamp::from_second(s).ok())
        .map(naive_utc)
        .filter(valid)
    {
        return Some(dt);
    }
    let text = msg[iso].as_str()?;
    let dt = text
        .parse::<Timestamp>()
        .map(naive_utc)
        .or_else(|_| text.parse::<DateTime>())
        .ok()
        .filter(valid)?;
    dt.with()
        .subsec_nanosecond(dt.subsec_nanosecond() / 1000 * 1000)
        .build()
        .ok()
}

pub fn parse_date(msg: &Value) -> Option<DateTime> {
    timestamp(msg, "date_unixtime", "date")
}

pub fn parse_edited_date(msg: &Value) -> Option<DateTime> {
    timestamp(msg, "edited_unixtime", "edited")
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

pub fn build_service_text(msg: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(actor) = nonempty(&msg["actor"]).or_else(|| nonempty(&msg["from"])) {
        parts.push(actor.to_owned());
    }
    let action = match msg["action"].as_str().unwrap_or_default() {
        "pin_message" => "pinned a message",
        "phone_call" => "made a phone call",
        "create_group" => "created the group",
        "invite_members" => "invited members",
        "remove_members" => "removed members",
        "join_group_by_link" => "joined the group via invite link",
        "join_group_by_request" => "joined the group via request",
        "migrate_to_supergroup" => "upgraded to supergroup",
        "migrate_from_group" => "migrated from group",
        "edit_group_title" => "changed the group title",
        "edit_group_photo" => "changed the group photo",
        "delete_group_photo" => "removed the group photo",
        "score_in_game" => "scored in a game",
        "custom_action" if msg.get("text").is_some() => &flatten_text(&msg["text"]),
        "" | "custom_action" => "performed an action",
        other => &other.replace('_', " "),
    };
    parts.push(action.to_owned());
    if let Some(title) = nonempty(&msg["title"]) {
        parts.push(format!("\"{title}\""));
    }
    if let Some(members) = msg["members"].as_array().filter(|m| !m.is_empty()) {
        parts.push(
            members
                .iter()
                .map(flatten_text)
                .collect::<Vec<_>>()
                .join(", "),
        );
    }
    parts.join(" ")
}

fn number(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_f64().map(|v| v as i64))
}

fn poll_payload(poll: &Value) -> Value {
    let mut answers = Vec::new();
    let mut tally = Vec::new();
    for (index, answer) in poll["answers"].as_array().into_iter().flatten().enumerate() {
        if !answer.is_object() {
            continue;
        }
        let option = index.to_string();
        answers.push(json!({"option": option, "text": flatten_text(&answer["text"])}));
        let mut entry = json!({"option": option, "voters": number(&answer["voters"]).unwrap_or(0)});
        if let Some(chosen) = answer["chosen"].as_bool() {
            entry["chosen"] = chosen.into();
        }
        tally.push(entry);
    }
    let mut payload = json!({"question": flatten_text(&poll["question"]), "answers": answers});
    if let Some(closed) = poll["closed"].as_bool() {
        payload["closed"] = closed.into();
    }
    if let Some(total) = number(&poll["total_voters"]) {
        payload["results"] = json!({"total_voters": total, "results": tally});
    }
    payload
}

pub fn export_media_payload(
    msg: &Value,
    seen_at: Option<DateTime>,
) -> Option<(&'static str, Value)> {
    if msg["poll"].is_object() {
        return Some(("poll", poll_payload(&msg["poll"])));
    }
    let mut payload = json!({});
    let contact = &msg["contact_information"];
    if contact.is_object() {
        for key in ["first_name", "last_name", "phone_number"] {
            if let Some(s) = contact[key].as_str() {
                payload[key] = s.into();
            }
        }
        return Some(("contact", payload));
    }
    let point = &msg["location_information"];
    if let (Some(lat), Some(long)) = (point["latitude"].as_f64(), point["longitude"].as_f64()) {
        payload = json!({"lat": lat, "long": long});
    }
    if msg.get("place_name").is_some() || msg.get("address").is_some() {
        for (from, to) in [("place_name", "title"), ("address", "address")] {
            if let Some(s) = msg[from].as_str() {
                payload[to] = s.into();
            }
        }
        return Some(("venue", payload));
    }
    msg.get("location_information")?;
    if let Some(period) = number(&msg["live_location_period_seconds"]) {
        payload["period"] = period.into();
        if let Some(at) = seen_at {
            let precision = if at.subsec_nanosecond() == 0 { 0 } else { 6 };
            payload["at"] = format!("{at:.precision$}").into();
        }
        return Some(("geo_live", payload));
    }
    Some(("geo", payload))
}

/// Only columns observed by the importer. Times are naive UTC. Storage should
/// tag superseded text versions with [`Message::VERSION_SOURCE`].
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    pub id: i64,
    pub date: DateTime,
    pub sender_id: Option<i64>,
    pub sender_name: Option<String>,
    pub text: String,
    pub edit_date: Option<DateTime>,
    pub reply_to_msg_id: Option<i64>,
    pub is_outgoing: Option<bool>,
    pub raw_data: Map<String, Value>,
}

impl Message {
    pub const VERSION_SOURCE: &'static str = "import";

    /// Apply the export to an existing row. Unobserved columns (pins, forward
    /// ids, topics, deletion state) are deliberately outside this projection.
    pub fn merge_into(self, old: &mut Self) {
        let changed = old.text != self.text;
        let fill = old.text.is_empty() && !self.text.is_empty();
        let edited = self.edit_date.is_some() && self.edit_date >= old.edit_date;
        // Even identical text can establish a newer edit. Filling an empty
        // capture from an older export must not move that boundary back.
        old.edit_date = old.edit_date.max(self.edit_date);
        if changed && (fill || edited) {
            old.text = self.text;
            old.raw_data.remove("entities");
            old.raw_data.remove("rich_message");
        }
        if old
            .sender_name
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        {
            old.sender_name = self.sender_name.or(old.sender_name.take());
        }
        old.sender_id = self.sender_id.or(old.sender_id);
        old.is_outgoing = self.is_outgoing.or(old.is_outgoing);
        old.reply_to_msg_id = self.reply_to_msg_id.or(old.reply_to_msg_id);
        old.date = self.date;
        for (key, value) in self.raw_data {
            old.raw_data.entry(key).or_insert(value);
        }
    }
}

pub fn convert_message(msg: &Value, owner: Option<i64>) -> Option<Message> {
    let id = integer(&msg["id"])?;
    let date = parse_date(msg)?;
    let edit_date = parse_edited_date(msg);
    let service = msg["type"] == "service";
    let sender = |actor: &str, from: &str| {
        if service && let Some(value) = nonempty(&msg[actor]) {
            return Some(value);
        }
        nonempty(&msg[from])
    };
    let sender_id = sender("actor_id", "from_id").and_then(parse_from_id);
    let mut raw_data = Map::new();
    if let Some(name) = msg["forwarded_from"].as_str().filter(|s| !s.is_empty()) {
        raw_data.insert("forward_from_name".into(), name.into());
    }
    if !service
        && let Some((key, payload)) = export_media_payload(msg, Some(edit_date.unwrap_or(date)))
    {
        raw_data.insert(key.into(), payload);
    }
    Some(Message {
        id,
        date,
        edit_date,
        sender_id,
        sender_name: sender("actor", "from").map(str::to_owned),
        text: if service {
            build_service_text(msg)
        } else {
            flatten_text(&msg["text"])
        },
        reply_to_msg_id: integer(&msg["reply_to_message_id"]),
        is_outgoing: owner
            .filter(|id| *id != 0)
            .zip(sender_id)
            .map(|(a, b)| a == b),
        raw_data,
    })
}
