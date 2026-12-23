use chrono::{NaiveDateTime, Timelike};
use serde_json::{Value, json};
use sqlx::FromRow;
use ta_db::SenderSource;

pub(crate) fn iso(date: Option<NaiveDateTime>) -> Option<String> {
    date.map(|d| {
        let format = if d.nanosecond() == 0 {
            "%FT%T"
        } else {
            "%FT%T%.6f"
        };
        d.format(format).to_string()
    })
}

#[derive(FromRow)]
pub(crate) struct Chat {
    pub id: i64,
    pub account_id: i32,
    #[sqlx(rename = "ref")]
    pub chat_ref: String,
    #[sqlx(rename = "type")]
    pub kind: String,
    title: Option<String>,
    username: Option<String>,
    first_name: Option<String>,
    last_name: Option<String>,
    phone: Option<String>,
    description: Option<String>,
    participants_count: Option<i32>,
    is_forum: Option<i32>,
    is_archived: Option<i32>,
    pub avatar_photo_id: Option<i64>,
    account_deleted_at: Option<NaiveDateTime>,
}

impl Chat {
    pub fn wire(&self, holders: Option<&Vec<i32>>, has_avatar: bool) -> Value {
        let url = (has_avatar && !self.chat_ref.is_empty())
            .then(|| format!("/media/avatar/{}", self.chat_ref));
        let accounts = holders.map_or_else(|| json!([self.account_id]), |ids| json!(ids));
        json!({
            "id": self.id, "account_id":self.account_id, "ref":self.chat_ref, "type":self.kind,
            "title":self.title, "username": self.username, "first_name":self.first_name,
            "last_name":self.last_name, "phone":self.phone, "description": self.description,
            "participants_count": self.participants_count, "is_forum": self.is_forum,
            "is_archived":self.is_archived, "avatar_photo_id":self.avatar_photo_id,
            "account_deleted_at": iso(self.account_deleted_at), "avatar_url":url, "accounts":accounts
        })
    }
}

#[derive(FromRow)]
pub(crate) struct PageRow {
    #[sqlx(flatten)]
    pub chat: Chat,
    last_synced_message_id: Option<i64>,
    created_at: Option<NaiveDateTime>,
    updated_at: Option<NaiveDateTime>,
    last_message_date: Option<NaiveDateTime>,
    #[sqlx(flatten)]
    preview: Preview,
}

impl PageRow {
    pub fn add_list_fields(self, row: &mut Value, source: SenderSource) {
        row["last_synced_message_id"] = json!(self.last_synced_message_id);
        row["created_at"] = json!(iso(self.created_at));
        row["updated_at"] = json!(iso(self.updated_at));
        row["last_message_date"] = json!(iso(self.last_message_date));
        row["preview"] = self.preview.wire(&self.chat.kind, source.own());
    }
}

#[derive(FromRow, Default)]
struct Preview {
    message_id: Option<i64>,
    message_date: Option<NaiveDateTime>,
    message_text: Option<String>,
    raw_data: Option<String>,
    is_outgoing: Option<i32>,
    sender_name: Option<String>,
    sender_first: Option<String>,
    sender_last: Option<String>,
    sender_username: Option<String>,
    media_type: Option<String>,
}

fn whitespace(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

fn line(raw: &str) -> Option<String> {
    let folded = raw
        .split(whitespace)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if folded.is_empty() {
        return None;
    }
    if let Some((end, _)) = folded.char_indices().nth(100) {
        return Some(format!("{}…", folded[..end].trim_end()));
    }
    Some(folded)
}

impl Preview {
    // `own` puts the stored name first: the sender row then only fills a gap.
    fn wire(&self, chat_type: &str, own: bool) -> Value {
        let Some(id) = self.message_id else {
            return Value::Null;
        };
        let raw: Value = self
            .raw_data
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let outgoing = self.is_outgoing.unwrap_or_default() != 0;
        let mut text = self.message_text.as_deref().and_then(line);
        let mut action = None;
        let mut title = None;
        let kind = if raw["service_type"] == "service" {
            if text.is_none() {
                action = raw["action_type"].as_str();
                title = raw["new_title"].as_str();
            }
            "service"
        } else if raw["poll"].is_object() {
            text = text.or_else(|| raw["poll"]["question"].as_str().and_then(line));
            "poll"
        } else {
            self.media_type
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    ["geo_live", "venue", "geo", "contact"]
                        .into_iter()
                        .find(|key| raw[*key].is_object())
                })
                .unwrap_or(if text.is_some() { "text" } else { "message" })
        };
        let sender = if chat_type == "channel" || kind == "service" {
            None
        } else if outgoing {
            Some("You")
        } else if chat_type == "private" {
            None
        } else {
            let (first, second) = if own {
                (&self.sender_name, &self.sender_first)
            } else {
                (&self.sender_first, &self.sender_name)
            };
            [first, second, &self.sender_last, &self.sender_username]
                .into_iter()
                .filter_map(|v| v.as_deref())
                .map(|s| s.trim_matches(whitespace))
                .find(|v| !v.is_empty())
        };
        json!({"message_id":id, "date":iso(self.message_date), "text":text,
            "sender":sender, "kind":kind, "outgoing":outgoing, "action":action, "action_title":title})
    }
}

#[derive(FromRow)]
pub(crate) struct Topic {
    id: i64,
    chat_id: i64,
    title: String,
    icon_color: Option<i32>,
    icon_emoji_id: Option<i64>,
    icon_emoji: Option<String>,
    is_closed: i32,
    is_pinned: i32,
    is_hidden: i32,
    date: Option<NaiveDateTime>,
    message_count: i64,
    last_message_date: Option<NaiveDateTime>,
}

impl Topic {
    pub fn wire(self) -> Value {
        json!({"id": self.id, "chat_id":self.chat_id, "title":self.title, "icon_color":self.icon_color,
            "icon_emoji_id":self.icon_emoji_id, "icon_emoji":self.icon_emoji, "is_closed":self.is_closed,
            "is_pinned":self.is_pinned, "is_hidden":self.is_hidden, "date":iso(self.date),
            "message_count": self.message_count, "last_message_date":iso(self.last_message_date)})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_kinds_senders_and_unicode() {
        assert_eq!(super::line("a\x1f\x1eb").as_deref(), Some("a b"));
        let mut preview = Preview {
            message_id: Some(1),
            sender_name: Some(" Snapshot ".into()),
            sender_first: Some(" First ".into()),
            ..Default::default()
        };
        assert_eq!(preview.wire("group", false)["sender"], "First");
        assert_eq!(preview.wire("group", true)["sender"], "Snapshot");
        assert_eq!(preview.wire("private", false)["sender"], Value::Null);
        preview.is_outgoing = Some(1);
        preview.raw_data = Some(r#"{"venue":{},"contact":{}}"#.into());
        assert_eq!(preview.wire("private", false)["kind"], "venue");
        assert_eq!(preview.wire("private", false)["sender"], "You");
        assert_eq!(preview.wire("channel", false)["sender"], Value::Null);
        preview.raw_data = Some(r#"{"poll":{"question":"  Q\n ? "}}"#.into());
        preview.media_type = Some("file".into());
        assert_eq!(preview.wire("group", false)["text"], "Q ?");
        preview.raw_data = Some(
            r#"{"service_type":"service","action_type":"rename","new_title":"Example"}"#.into(),
        );
        let service = preview.wire("group", false);
        assert_eq!(service["action"], "rename");
        assert_eq!(service["action_title"], "Example");
        assert_eq!(service["sender"], Value::Null);
        assert_eq!(
            line(&"🍒".repeat(101)),
            Some(format!("{}…", "🍒".repeat(100)))
        );
    }
}
