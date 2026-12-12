//! Message/chat/user extraction shared by the scheduled sweep and listener.
//!
//! Everything here is pure with respect to Telegram except `process_message`,
//! which also persists the sender and downloads media. The scheduled backup
//! and the live listener therefore store identical row shapes.

use chrono::NaiveDateTime;
use grammers_client::message::Message as TgMessage;
use grammers_client::peer::{Peer, User};
use grammers_client::tl;
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::db::Database;
use crate::error::Result;
use crate::telegram::connection::{DownloadPool, marked_id, naive_from_parts};
use crate::telegram::media;
use crate::telegram::store::{self, ChatData, MediaRow, MessageData, ReactionEntry, UserData};
use crate::util;

/// One processed message: the row, its media row (if any) and its reaction
/// snapshot (if extraction succeeded).
pub struct ProcessedMessage {
    pub data: MessageData,
    pub media: Option<MediaRow>,
    pub reactions: Option<Vec<ReactionEntry>>,
    /// The media row is actionable pending (capacity pause, transient
    /// failure, or a missing part) instead of an explicit skip, so the
    /// message cursor must stay behind this message.
    pub media_blocks_cursor: bool,
    /// The capacity guard was latched for this media row. Kept separately so
    /// the sweep can log a budget/disk pause rather than a generic failure.
    pub media_capacity_paused: bool,
}

fn date_of(message: &TgMessage) -> Option<NaiveDateTime> {
    let stamp = message.date();
    naive_from_parts(stamp.as_second(), stamp.subsec_nanosecond())
}

fn edit_date_of(message: &TgMessage) -> Option<NaiveDateTime> {
    let stamp = message.edit_date()?;
    naive_from_parts(stamp.as_second(), stamp.subsec_nanosecond())
}

fn group_participants(group: &grammers_client::peer::Group) -> Option<i64> {
    use tl::enums::Chat as C;
    match &group.raw {
        C::Chat(chat) => Some(chat.participants_count as i64),
        C::Channel(channel) => channel.participants_count.map(|value| value as i64),
        _ => None,
    }
}

/// The chat row for a live entity. `is_archived` is `None` when the caller
/// cannot know (whitelist-mode resolution), so the stored value is preserved.
pub fn chat_data_from_peer(peer: &Peer, is_archived: Option<bool>) -> ChatData {
    let id = marked_id(peer.id()).unwrap_or(0);
    let mut chat = ChatData::new(id, "unknown");
    chat.avatar_provided = true;
    chat.avatar_photo_id = media::peer_photo_id(peer);
    if let Some(archived) = is_archived {
        chat.is_archived_provided = true;
        chat.is_archived = Some(if archived { 1 } else { 0 });
    }

    match peer {
        Peer::User(user) => {
            chat.kind = "private".to_string();
            chat.first_name = user.first_name().map(str::to_string);
            chat.last_name = user.last_name().map(str::to_string);
            chat.username = user.username().map(str::to_string);
            chat.phone = user.phone().map(str::to_string);
            chat.account_deleted = user.deleted();
            chat.is_bot = user.is_bot();
        }
        Peer::Group(group) => {
            chat.kind = "group".to_string();
            chat.title = group.title().map(str::to_string);
            chat.username = group.username().map(str::to_string);
            chat.participants_count = group_participants(group);
        }
        Peer::Channel(channel) => {
            chat.kind = if channel.raw.broadcast {
                "channel".to_string()
            } else {
                "group".to_string()
            };
            chat.title = Some(channel.title().to_string());
            chat.username = channel.username().map(str::to_string);
            chat.participants_count = channel.raw.participants_count.map(|value| value as i64);
            chat.is_forum_provided = true;
            chat.is_forum = Some(if channel.raw.forum { 1 } else { 0 });
        }
        Peer::Community(community) => {
            chat.kind = "group".to_string();
            chat.title = Some(community.title().to_string());
        }
    }
    chat
}

pub fn user_data_from_user(user: &User) -> UserData {
    UserData {
        id: user.raw.id(),
        username: user.username().map(str::to_string),
        first_name: user.first_name().map(str::to_string),
        last_name: user.last_name().map(str::to_string),
        phone: user.phone().map(str::to_string),
        is_bot: user.is_bot(),
        account_deleted: user.deleted(),
    }
}

/// Display name used for `messages.sender_name` and service sentences.
pub fn peer_display_name(peer: &Peer) -> Option<String> {
    match peer {
        Peer::User(user) => {
            let name = user.full_name();
            let name = name.trim();
            if !name.is_empty() {
                Some(name.to_string())
            } else {
                user.username().map(str::to_string)
            }
        }
        Peer::Group(group) => group
            .title()
            .map(str::to_string)
            .filter(|value| !value.is_empty()),
        Peer::Channel(channel) => {
            Some(channel.title().to_string()).filter(|value| !value.is_empty())
        }
        Peer::Community(community) => {
            Some(community.title().to_string()).filter(|value| !value.is_empty())
        }
    }
}

fn sender_id_of(message: &TgMessage) -> Option<i64> {
    message.sender_id().and_then(marked_id)
}

fn action_title(action: &tl::enums::MessageAction) -> Option<String> {
    match action {
        tl::enums::MessageAction::ChatEditTitle(value) => Some(value.title.clone()),
        tl::enums::MessageAction::ChatCreate(value) => Some(value.title.clone()),
        tl::enums::MessageAction::ChannelCreate(value) => Some(value.title.clone()),
        tl::enums::MessageAction::TopicCreate(value) => Some(value.title.clone()),
        tl::enums::MessageAction::TopicEdit(value) => value.title.clone(),
        tl::enums::MessageAction::ChannelMigrateFrom(value) => Some(value.title.clone()),
        _ => None,
    }
}

/// Storage tag for a service action, mirroring Python's class-name snake case.
pub fn service_action_type(action: &tl::enums::MessageAction) -> &'static str {
    match action {
        tl::enums::MessageAction::Empty => "empty",
        tl::enums::MessageAction::ChatCreate(_) => "chat_create",
        tl::enums::MessageAction::ChatEditTitle(_) => "chat_edit_title",
        tl::enums::MessageAction::ChatEditPhoto(_) => "chat_edit_photo",
        tl::enums::MessageAction::ChatDeletePhoto => "chat_delete_photo",
        tl::enums::MessageAction::ChatAddUser(_) => "chat_add_user",
        tl::enums::MessageAction::ChatDeleteUser(_) => "chat_delete_user",
        tl::enums::MessageAction::ChatJoinedByLink(_) => "chat_joined_by_link",
        tl::enums::MessageAction::ChannelCreate(_) => "channel_create",
        tl::enums::MessageAction::ChatMigrateTo(_) => "chat_migrate_to",
        tl::enums::MessageAction::ChannelMigrateFrom(_) => "channel_migrate_from",
        tl::enums::MessageAction::PinMessage => "pin_message",
        tl::enums::MessageAction::HistoryClear => "history_clear",
        tl::enums::MessageAction::PhoneCall(_) => "phone_call",
        tl::enums::MessageAction::ScreenshotTaken => "screenshot_taken",
        tl::enums::MessageAction::GroupCall(_) => "group_call",
        tl::enums::MessageAction::InviteToGroupCall(_) => "invite_to_group_call",
        tl::enums::MessageAction::SetMessagesTtl(_) => "set_messages_t_t_l",
        tl::enums::MessageAction::SetChatTheme(_) => "set_chat_theme",
        tl::enums::MessageAction::TopicCreate(_) => "topic_create",
        tl::enums::MessageAction::TopicEdit(_) => "topic_edit",
        tl::enums::MessageAction::ChatJoinedByRequest => "chat_joined_by_request",
        tl::enums::MessageAction::ChatJoinedViaCommunity(_) => "chat_joined_via_community",
        _ => "other",
    }
}

/// Human-readable text stored for a service message.
pub fn service_message_text(
    action: &tl::enums::MessageAction,
    actor_name: Option<&str>,
    affected_left: bool,
) -> String {
    let who = actor_name.unwrap_or("Someone");
    match action {
        tl::enums::MessageAction::ChatCreate(value) => {
            format!("created the group \"{}\"", value.title)
        }
        tl::enums::MessageAction::ChannelCreate(value) => {
            format!("created the channel \"{}\"", value.title)
        }
        tl::enums::MessageAction::ChatEditTitle(value) => {
            format!("changed the group title to \"{}\"", value.title)
        }
        tl::enums::MessageAction::ChatAddUser(_) => "added a member".to_string(),
        tl::enums::MessageAction::ChatDeleteUser(_) if affected_left => {
            format!("{who} left the group")
        }
        tl::enums::MessageAction::ChatDeleteUser(_) => format!("{who} was removed from the group"),
        tl::enums::MessageAction::ChatJoinedByLink(_) => {
            format!("{who} joined the group via invite link")
        }
        tl::enums::MessageAction::ChatJoinedByRequest => {
            format!("{who} joined the group by request")
        }
        tl::enums::MessageAction::ChatJoinedViaCommunity(_) => format!("{who} joined the group"),
        tl::enums::MessageAction::ChatMigrateTo(_) => {
            "migrated the group to a supergroup".to_string()
        }
        tl::enums::MessageAction::ChannelMigrateFrom(_) => {
            "migrated the group to a supergroup".to_string()
        }
        tl::enums::MessageAction::PinMessage => "pinned a message".to_string(),
        tl::enums::MessageAction::HistoryClear => "cleared the chat history".to_string(),
        tl::enums::MessageAction::ScreenshotTaken => "took a screenshot".to_string(),
        tl::enums::MessageAction::TopicCreate(value) => {
            format!("created topic \"{}\"", value.title)
        }
        tl::enums::MessageAction::TopicEdit(value) => match &value.title {
            Some(title) => format!("renamed the topic to \"{title}\""),
            None => "edited a topic".to_string(),
        },
        tl::enums::MessageAction::SetChatTheme(_) => "changed the chat theme".to_string(),
        tl::enums::MessageAction::SetMessagesTtl(_) => "changed messages auto-delete".to_string(),
        tl::enums::MessageAction::GroupCall(_) => "started a group call".to_string(),
        tl::enums::MessageAction::PhoneCall(_) => "made a phone call".to_string(),
        _ => String::new(),
    }
}

fn service_migrate_id(action: &tl::enums::MessageAction) -> Option<(&'static str, i64)> {
    match action {
        tl::enums::MessageAction::ChatMigrateTo(value) => {
            Some(("migrate_to_id", -(1_000_000_000_000i64 + value.channel_id)))
        }
        tl::enums::MessageAction::ChannelMigrateFrom(value) => {
            Some(("migrate_from_id", -value.chat_id))
        }
        _ => None,
    }
}

fn topic_id(message: &TgMessage, action: Option<&tl::enums::MessageAction>) -> Option<i64> {
    if matches!(action, Some(tl::enums::MessageAction::TopicCreate(_))) {
        return Some(message.id() as i64);
    }
    if let Some(tl::enums::MessageReplyHeader::Header(header)) = message.reply_header() {
        if header.forum_topic {
            return header
                .reply_to_top_id
                .or(header.reply_to_msg_id)
                .map(|value| value as i64);
        }
    }
    None
}

fn reply_raw_data(message: &TgMessage) -> (Option<i64>, Option<String>) {
    if let Some(tl::enums::MessageReplyHeader::Header(header)) = message.reply_header() {
        (
            header.reply_to_msg_id.map(|value| value as i64),
            header
                .quote_text
                .map(|value| util::truncate_chars(&value, 100)),
        )
    } else {
        (None, None)
    }
}

fn forward_id(message: &TgMessage) -> Option<i64> {
    match message.forward_header() {
        Some(tl::enums::MessageFwdHeader::Header(header)) => header
            .from_id
            .as_ref()
            .or(header.saved_from_peer.as_ref())
            .map(grammers_session::types::PeerId::from)
            .and_then(marked_id),
        None => None,
    }
}

fn forward_name(message: &TgMessage) -> Option<String> {
    match message.forward_header() {
        Some(tl::enums::MessageFwdHeader::Header(header)) => {
            header.from_name.filter(|value| !value.is_empty())
        }
        None => None,
    }
}

fn entity_type(entity: &tl::enums::MessageEntity) -> (&'static str, Map<String, Value>) {
    let mut extra = Map::new();
    let kind = match entity {
        tl::enums::MessageEntity::Unknown(_) => "unknown",
        tl::enums::MessageEntity::Mention(_) => "mention",
        tl::enums::MessageEntity::Hashtag(_) => "hashtag",
        tl::enums::MessageEntity::BotCommand(_) => "bot_command",
        tl::enums::MessageEntity::Url(_) => "url",
        tl::enums::MessageEntity::Email(_) => "email",
        tl::enums::MessageEntity::Bold(_) => "bold",
        tl::enums::MessageEntity::Italic(_) => "italic",
        tl::enums::MessageEntity::Code(_) => "code",
        tl::enums::MessageEntity::Pre(value) => {
            if !value.language.is_empty() {
                extra.insert("language".into(), json!(value.language));
            }
            "pre"
        }
        tl::enums::MessageEntity::TextUrl(value) => {
            if !value.url.is_empty() {
                extra.insert("url".into(), json!(value.url));
            }
            "text_url"
        }
        tl::enums::MessageEntity::MentionName(value) => {
            extra.insert("user_id".into(), json!(value.user_id));
            "mention_name"
        }
        tl::enums::MessageEntity::InputMessageEntityMentionName(value) => {
            if let tl::enums::InputUser::User(user) = &value.user_id {
                extra.insert("user_id".into(), json!(user.user_id));
            }
            "mention_name"
        }
        tl::enums::MessageEntity::Phone(_) => "phone",
        tl::enums::MessageEntity::Cashtag(_) => "cashtag",
        tl::enums::MessageEntity::Underline(_) => "underline",
        tl::enums::MessageEntity::Strike(_) => "strikethrough",
        tl::enums::MessageEntity::BankCard(_) => "bank_card",
        tl::enums::MessageEntity::Spoiler(_) => "spoiler",
        tl::enums::MessageEntity::CustomEmoji(value) => {
            extra.insert("document_id".into(), json!(value.document_id));
            "custom_emoji"
        }
        tl::enums::MessageEntity::Blockquote(value) => {
            if value.collapsed {
                extra.insert("collapsed".into(), json!(true));
            }
            "blockquote"
        }
        tl::enums::MessageEntity::FormattedDate(value) => {
            extra.insert("date".into(), json!(value.date));
            "formatted_date"
        }
        tl::enums::MessageEntity::DiffInsert(_) => "diff_insert",
        tl::enums::MessageEntity::DiffReplace(_) => "diff_replace",
        tl::enums::MessageEntity::DiffDelete(_) => "diff_delete",
        tl::enums::MessageEntity::TonAddress(_) => "ton_address",
    };
    (kind, extra)
}

fn entity_parts(entity: &tl::enums::MessageEntity) -> (i32, i32) {
    match entity {
        tl::enums::MessageEntity::Unknown(value) => (value.offset, value.length),
        tl::enums::MessageEntity::Mention(value) => (value.offset, value.length),
        tl::enums::MessageEntity::Hashtag(value) => (value.offset, value.length),
        tl::enums::MessageEntity::BotCommand(value) => (value.offset, value.length),
        tl::enums::MessageEntity::Url(value) => (value.offset, value.length),
        tl::enums::MessageEntity::Email(value) => (value.offset, value.length),
        tl::enums::MessageEntity::Bold(value) => (value.offset, value.length),
        tl::enums::MessageEntity::Italic(value) => (value.offset, value.length),
        tl::enums::MessageEntity::Code(value) => (value.offset, value.length),
        tl::enums::MessageEntity::Pre(value) => (value.offset, value.length),
        tl::enums::MessageEntity::TextUrl(value) => (value.offset, value.length),
        tl::enums::MessageEntity::MentionName(value) => (value.offset, value.length),
        tl::enums::MessageEntity::InputMessageEntityMentionName(value) => {
            (value.offset, value.length)
        }
        tl::enums::MessageEntity::Phone(value) => (value.offset, value.length),
        tl::enums::MessageEntity::Cashtag(value) => (value.offset, value.length),
        tl::enums::MessageEntity::Underline(value) => (value.offset, value.length),
        tl::enums::MessageEntity::Strike(value) => (value.offset, value.length),
        tl::enums::MessageEntity::BankCard(value) => (value.offset, value.length),
        tl::enums::MessageEntity::Spoiler(value) => (value.offset, value.length),
        tl::enums::MessageEntity::CustomEmoji(value) => (value.offset, value.length),
        tl::enums::MessageEntity::Blockquote(value) => (value.offset, value.length),
        tl::enums::MessageEntity::FormattedDate(value) => (value.offset, value.length),
        tl::enums::MessageEntity::DiffInsert(value) => (value.offset, value.length),
        tl::enums::MessageEntity::DiffReplace(value) => (value.offset, value.length),
        tl::enums::MessageEntity::DiffDelete(value) => (value.offset, value.length),
        tl::enums::MessageEntity::TonAddress(value) => (value.offset, value.length),
    }
}

/// `[{type, offset, length, ...}]` in Telegram's UTF-16 offsets.
pub fn serialize_entities(message: &TgMessage) -> Value {
    let mut out: Vec<Value> = Vec::new();
    if let Some(entities) = message.fmt_entities() {
        for entity in entities {
            let (offset, length) = entity_parts(entity);
            if offset < 0 || length <= 0 {
                continue;
            }
            let (kind, extra) = entity_type(entity);
            let mut record = Map::new();
            record.insert("type".into(), json!(kind));
            record.insert("offset".into(), json!(offset));
            record.insert("length".into(), json!(length));
            for (key, value) in extra {
                record.insert(key, value);
            }
            out.push(Value::Object(record));
        }
    }
    Value::Array(out)
}

fn reaction_emoji(reaction: &tl::enums::Reaction) -> Option<String> {
    match reaction {
        tl::enums::Reaction::Emoji(value) if !value.emoticon.is_empty() => {
            Some(value.emoticon.clone())
        }
        tl::enums::Reaction::CustomEmoji(value) => Some(format!("custom_{}", value.document_id)),
        tl::enums::Reaction::Paid => Some("paid".to_string()),
        _ => None,
    }
}

/// `None` means extraction failed (do not reconcile); `Some(vec![])` is an
/// authoritative empty snapshot.
pub fn extract_reactions(message: &TgMessage) -> Option<Vec<ReactionEntry>> {
    let raw = match &message.raw {
        tl::enums::Message::Message(raw) => raw,
        _ => return Some(Vec::new()),
    };
    match &raw.reactions {
        Some(reactions) => extract_reactions_object(reactions),
        None => Some(Vec::new()),
    }
}

/// Reaction extraction from the object carried by messages and live updates.
pub fn extract_reactions_object(
    reactions: &tl::enums::MessageReactions,
) -> Option<Vec<ReactionEntry>> {
    let tl::enums::MessageReactions::Reactions(reactions) = reactions;
    if reactions.min {
        return None;
    }
    let mut out = Vec::new();
    for row in &reactions.results {
        let tl::enums::ReactionCount::Count(count) = row;
        if let Some(emoji) = reaction_emoji(&count.reaction) {
            if count.count > 0 {
                out.push(ReactionEntry {
                    emoji,
                    count: count.count as i64,
                });
            }
        }
    }
    Some(out)
}

/// Build the complete message row from a grammers message.
pub fn extract_message(message: &TgMessage, chat_id: i64) -> MessageData {
    let date = date_of(message).unwrap_or_else(util::now_naive);
    let edit_date = edit_date_of(message);
    let action = message.action();
    let reply = reply_raw_data(message);
    let sender_name = message.sender().and_then(peer_display_name);
    let topic = topic_id(message, action);

    let mut raw = Map::new();
    raw.insert("entities".into(), serialize_entities(message));
    if let Some(grouped) = message.grouped_id() {
        raw.insert("grouped_id".into(), json!(grouped.to_string()));
    }
    if let Some(name) = forward_name(message) {
        raw.insert("forward_from_name".into(), json!(name));
    }
    if let Some(author) = message.post_author() {
        raw.insert("post_author".into(), json!(author));
    }
    if let Some((key, payload)) =
        media::extract_message_media_payload(message, edit_date.or(Some(date)))
    {
        raw.insert(key, payload);
    }

    let mut text = message.text().to_string();
    if let Some(action) = action {
        raw.insert("service_type".into(), json!("service"));
        raw.insert("action_type".into(), json!(service_action_type(action)));
        if let Some(title) = action_title(action) {
            raw.insert("new_title".into(), json!(title));
        }
        if let Some((key, value)) = service_migrate_id(action) {
            raw.insert(key.into(), json!(value));
        }
        let affected_left = match action {
            tl::enums::MessageAction::ChatDeleteUser(value) => {
                Some(value.user_id) == message.sender_id().and_then(|id| id.bare_id())
            }
            _ => false,
        };
        if text.is_empty() {
            text = service_message_text(action, sender_name.as_deref(), affected_left);
            raw.insert("service_text".into(), json!(text.clone()));
        }
    }

    MessageData {
        id: message.id() as i64,
        chat_id,
        sender_id: sender_id_of(message),
        sender_name,
        date,
        text: if text.is_empty() { None } else { Some(text) },
        reply_to_msg_id: reply.0,
        reply_to_top_id: topic,
        reply_to_text: reply.1,
        forward_from_id: forward_id(message),
        edit_date,
        edit_hide: Some(if message.edit_hide() { 1 } else { 0 }),
        raw_data: Value::Object(raw),
        is_outgoing: message.outgoing(),
        is_pinned: message.pinned(),
    }
}

/// Persist a sender when the update carries their entity.
pub async fn persist_sender(db: &Database, message: &TgMessage) -> Result<()> {
    if let Some(Peer::User(user)) = message.sender() {
        let data = user_data_from_user(user);
        store::upsert_user(db, &data).await?;
    }
    Ok(())
}

/// Persist a message (and, when allowed, its media). Used by both capture lanes.
pub async fn process_message(
    downloads: &DownloadPool,
    cfg: &Config,
    db: &Database,
    account_id: i64,
    message: &TgMessage,
    chat_id: i64,
    download_media: bool,
) -> Result<ProcessedMessage> {
    persist_sender(db, message).await?;

    let data = extract_message(message, chat_id);
    let reactions = extract_reactions(message);

    let mut media_row = None;
    if download_media {
        if let Some(media) = message.media() {
            if let Some(info) = media::describe(&media) {
                // The session-backed reference is what a refresh of a channel
                // message needs (an ambient one has no access hash). It is
                // cached on the message, so this costs no request.
                let peer = message.peer_ref().await.ok().flatten();
                media_row = media::download_for_message_with_peer(
                    downloads,
                    cfg,
                    db,
                    account_id,
                    chat_id,
                    message.id() as i64,
                    &media,
                    &info,
                    peer,
                )
                .await;
            }
        }
    }

    let media_blocks_cursor = media_row
        .as_ref()
        .is_some_and(|row| media::media_row_blocks_cursor(row, cfg.max_media_download_attempts));
    let media_capacity_paused = media_blocks_cursor && media::media_capacity_paused(cfg);

    Ok(ProcessedMessage {
        data,
        media: media_row,
        reactions,
        media_blocks_cursor,
        media_capacity_paused,
    })
}

/// Whether media is downloaded for this chat at all.
pub fn should_download_media_for_chat(cfg: &Config, chat_id: i64) -> bool {
    cfg.download_media && !cfg.skip_media_chat_ids.contains(&chat_id)
}
