// SPDX-License-Identifier: GPL-3.0-or-later
use crate::wire;
use chrono::{DateTime, NaiveDateTime};
use serde_json::json;
use std::collections::HashMap;
use ta_backup::{Document, Error, Message, Result, User};
use ta_backup::{HistoryMetadata, MediaMetadata, SenderProfile};
use ta_config::{AccountScopedConfig, MediaConfig};
use ta_telegram::{
    Download, PeerId,
    tl::{self, enums as e},
};

pub type Names = HashMap<i64, String>;

pub(crate) fn marked(peer: &e::Peer) -> Result<i64> {
    // Sender and forward references are untrusted even on a valid history page.
    match peer {
        e::Peer::User(p) => PeerId::user(p.user_id),
        e::Peer::Chat(p) => PeerId::chat(p.chat_id),
        e::Peer::Channel(p) => PeerId::channel(p.channel_id),
    }
    .and_then(PeerId::bot_api_dialog_id)
    .ok_or(Error::Invalid)
}

pub fn names(users: &[e::User], chats: &[e::Chat]) -> Names {
    let mut names = Names::new();
    for user in users {
        if let e::User::User(u) = user
            && let Some(name) = ta_messages::sender_display_name(&json!({
                "first_name":u.first_name,"last_name":u.last_name,"username":u.username
            }))
        {
            names.insert(u.id, name);
        }
    }
    for chat in chats {
        let (id, title) = match chat {
            e::Chat::Chat(c) => (PeerId::chat(c.id), &c.title),
            e::Chat::Channel(c) => (PeerId::channel(c.id), &c.title),
            e::Chat::Forbidden(c) => (PeerId::chat(c.id), &c.title),
            e::Chat::ChannelForbidden(c) => (PeerId::channel(c.id), &c.title),
            _ => continue,
        };
        if let Some(id) = id.and_then(PeerId::bot_api_dialog_id) {
            names.insert(id, title.clone());
        }
    }
    names
}

/// The people a history page carries, by id.
pub fn profiles(users: &[e::User]) -> HashMap<i64, SenderProfile> {
    let mut profiles = HashMap::new();
    for user in users {
        if let e::User::User(u) = user {
            let profile = SenderProfile {
                first: u.first_name.clone(),
                last: u.last_name.clone(),
                username: u.username.clone(),
                phone: u.phone.clone(),
                bot: u.bot,
                deleted: u.deleted,
                partial: u.min,
            };
            profiles.insert(u.id, profile);
        }
    }
    profiles
}

pub struct Mapped {
    pub message: Message,
    pub file: Option<Attachment>,
    pub extra: Option<Extra>,
}

pub use ta_backup::Extra;

pub struct Attachment {
    pub id: i64,
    pub kind: &'static str,
    pub download: Download,
    /// Telegram's own thumbnail of a video, animation or round video.
    pub thumb: Option<Download>,
}

impl Attachment {
    /// The other one is this file, perhaps with a new reference. `id` alone
    /// does not tell: a preview's video has the id of the cover photo.
    pub fn same_file(&self, other: &Self) -> bool {
        use e::InputFileLocation as L;
        let source = |file: &Self| match &file.download.location {
            L::InputDocumentFileLocation(l) => Some(l.id),
            L::InputPhotoFileLocation(l) => Some(l.id),
            _ => None,
        };
        (self.id, self.kind, source(self)) == (other.id, other.kind, source(other))
    }
}

fn category(attrs: &[e::DocumentAttribute]) -> &'static str {
    use e::DocumentAttribute as A;
    if attrs.iter().any(|a| matches!(a, A::Sticker(_))) {
        return "sticker";
    }
    let mut animated = false;
    for attr in attrs {
        match attr {
            A::Animated => animated = true,
            A::Video(v) if v.round_message => return "video_note",
            A::Video(_) if animated => return "animation",
            A::Video(_) => return "video",
            A::Audio(a) => return if a.voice { "voice" } else { "audio" },
            _ => {}
        }
    }
    if animated { "animation" } else { "document" }
}

pub(crate) fn attachment(
    media: Option<&e::MessageMedia>,
    config: &MediaConfig,
) -> Option<(Document, Attachment)> {
    observe(media?, config)?.1
}

type Observation = (MediaMetadata, Option<(Document, Attachment)>);

/// The photo or the document that a link preview stores. A video can come with
/// a cover photo. The file is then the video, stored under the photo's id, as
/// in 9.x (message_utils.py:1081-1094 and :2611-2614).
pub fn preview_file(
    page: &tl::types::WebPage,
) -> (Option<&e::Photo>, Option<&e::Document>, Option<i64>) {
    match (page.photo.as_ref(), page.document.as_ref()) {
        (Some(e::Photo::Photo(p)), doc @ Some(e::Document::Document(_))) => (None, doc, Some(p.id)),
        (photo, doc) => (photo, doc, None),
    }
}

fn observe(media: &e::MessageMedia, config: &MediaConfig) -> Option<Observation> {
    if !config.download_media {
        return None;
    }
    let max = config.get_max_media_size_bytes() as u64;
    let mut web = false;
    let (photo, doc, cover) = match media {
        e::MessageMedia::Document(m) => (None, m.document.as_ref(), None),
        e::MessageMedia::Photo(m) => (m.photo.as_ref(), None, None),
        e::MessageMedia::WebPage(m) => {
            let e::WebPage::Page(w) = &m.webpage else {
                return None;
            };
            if !config.download_youtube_videos
                && w.document.is_some()
                && ta_messages::is_youtube_url(&w.url)
            {
                return None;
            }
            web = true;
            preview_file(w)
        }
        _ => return None,
    };
    let mut meta = MediaMetadata::default();
    let mut thumb = None;
    let (id, name, download) = if let Some(e::Photo::Photo(p)) = photo {
        meta.kind = if web { "webpage" } else { "photo" };
        // 9.x reads a MIME type only from a document, so a photo has none.
        // The YouTube cleanup reads one on a link preview as a video file.
        let (size, w, h) = p
            .sizes
            .iter()
            .filter_map(|s| match s {
                e::PhotoSize::Size(t) => Some((t.size, t.w, t.h)),
                e::PhotoSize::Progressive(t) => Some((*t.sizes.iter().max()?, t.w, t.h)),
                _ => None,
            })
            .max_by_key(|s| s.0)?;
        meta.width = Some(w);
        meta.height = Some(h);
        meta.size = Some(i64::from(size));
        (p.id, String::new(), Download::photo(p, max).ok()?)
    } else if let Some(e::Document::Document(d)) = doc {
        meta.kind = if web {
            "webpage"
        } else {
            category(&d.attributes)
        };
        meta.mime = Some(d.mime_type.clone());
        meta.size = Some(d.size);
        let mut name = String::new();
        for a in &d.attributes {
            use e::DocumentAttribute as A;
            match a {
                A::Filename(n) if name.is_empty() => name = n.file_name.clone(),
                A::Audio(a) => meta.duration = Some(a.duration),
                A::Video(v) => {
                    meta.width = Some(v.w);
                    meta.height = Some(v.h);
                    // Unknown, as in 9.x, rather than a false length.
                    let seconds = v.duration.round_ties_even();
                    meta.duration = (seconds.abs() < 2_147_483_648.0).then_some(seconds as i32);
                }
                A::ImageSize(v) => {
                    meta.width = Some(v.w);
                    meta.height = Some(v.h);
                }
                _ => {}
            }
        }
        if matches!(meta.kind, "video" | "animation" | "video_note") {
            thumb = Download::video_thumb(d);
        }
        let id = cover.unwrap_or(d.id);
        (id, name, Download::document(d, max).ok()?)
    } else if let e::MessageMedia::Photo(_) = media {
        // Telegram no longer gives the photo, for example after its timer. As
        // in 9.x, its row tells the viewer that there was one.
        meta.kind = "photo";
        meta.file_id = photo.map(e::Photo::id);
        if !config.should_download_media_type(Some(meta.kind)) {
            meta.skip_reason = Some("filtered");
        }
        return Some((meta, None));
    } else {
        return None;
    };
    let kind = meta.kind;
    let size = download.expected_bytes?;
    meta.file_id = Some(id);
    meta.name = Some(if name.is_empty() {
        ta_messages::fallback_media_filename(
            Some(&id.to_string()),
            kind,
            meta.mime.as_deref(),
            None,
        )
    } else {
        let Ok(filename) = ta_messages::try_build_media_filename(
            &id.to_string(),
            &name,
            config.max_filename_bytes.max(0) as usize,
        ) else {
            meta.skip_reason = Some("filtered");
            return Some((meta, None));
        };
        filename
    });
    if !config.should_download_media_type(Some(kind))
        || (kind == "document" && !config.document_mime_allowed(meta.mime.as_deref(), Some(&name)))
    {
        meta.skip_reason = Some("filtered");
    } else if size > max {
        meta.skip_reason = Some("oversize");
    }
    let transfer = (meta.skip_reason.is_none() && size > 0).then(|| {
        (
            Document {
                id,
                name,
                size,
                mime_type: meta.mime.clone().unwrap_or_default(),
            },
            Attachment {
                id,
                kind,
                download,
                thumb,
            },
        )
    });
    Some((meta, transfer))
}

pub(crate) fn time(seconds: i32) -> Result<NaiveDateTime> {
    DateTime::from_timestamp(i64::from(seconds), 0)
        .map(|d| d.naive_utc())
        .ok_or(Error::Invalid)
}

fn counts(reactions: Option<e::MessageReactions>) -> Option<Vec<(String, i32)>> {
    let e::MessageReactions::Reactions(r) = reactions?;

    Some(
        r.results
            .into_iter()
            .filter_map(|e::ReactionCount::Count(c)| {
                let key = match c.reaction {
                    e::Reaction::Emoji(e) => e.emoticon,
                    e::Reaction::CustomEmoji(e) => format!("custom_{}", e.document_id),
                    e::Reaction::Paid => "paid".into(),
                    e::Reaction::Empty => return None,
                };
                (c.count > 0 && !key.is_empty()).then_some((key, c.count))
            })
            .collect(),
    )
}

pub fn topic(raw: &e::Message) -> Option<i64> {
    let reply = match raw {
        e::Message::Service(m) if matches!(m.action, e::MessageAction::TopicCreate(_)) => {
            return Some(i64::from(m.id));
        }
        e::Message::Service(m) => &m.reply_to,
        e::Message::Message(m) => &m.reply_to,
        _ => return None,
    };
    match reply {
        Some(e::MessageReplyHeader::Header(r)) if r.forum_topic => {
            r.reply_to_top_id.or(r.reply_to_msg_id).map(i64::from)
        }
        _ => None,
    }
}

pub fn convert(
    raw: e::Message,
    names: &Names,
    config: &AccountScopedConfig<'_>,
    owner: i64,
    chat: i64,
) -> Result<Option<(Mapped, HistoryMetadata)>> {
    map_history(raw, names, config, owner, chat)
}

/// Validate the envelope before filtering or attempting fallible payload conversion.
pub(crate) fn validate(raw: &e::Message, chat: i64) -> Result<()> {
    let peer = match raw {
        e::Message::Message(m) => &m.peer_id,
        e::Message::Service(m) => &m.peer_id,
        e::Message::Empty(_) => return Ok(()),
    };
    if raw.id() <= 0 || marked(peer)? != chat {
        return Err(Error::Invalid);
    }
    Ok(())
}

pub(crate) fn map_history(
    raw: e::Message,
    names: &Names,
    config: &AccountScopedConfig<'_>,
    owner: i64,
    chat: i64,
) -> Result<Option<(Mapped, HistoryMetadata)>> {
    validate(&raw, chat)?;
    if config.base.should_skip_topic(chat, topic(&raw)) {
        return Ok(None);
    }
    map_content(raw, names, config, owner, chat)
}

/// Only for a validated, in-scope message. No transport or storage operations.
pub fn map_content(
    raw: e::Message,
    names: &Names,
    config: &AccountScopedConfig<'_>,
    owner: i64,
    chat: i64,
) -> Result<Option<(Mapped, HistoryMetadata)>> {
    let id = i64::from(raw.id());
    let top = topic(&raw);
    let (peer, from, out, date, edited, reply, reactions, media, mut input) = match raw {
        e::Message::Message(m) => {
            let input = wire::regular(&m, names)?;
            (
                m.peer_id,
                m.from_id,
                m.out,
                m.date,
                m.edit_date,
                m.reply_to,
                m.reactions,
                m.media,
                input,
            )
        }
        e::Message::Service(m) => (
            m.peer_id,
            m.from_id,
            m.out,
            m.date,
            None,
            m.reply_to,
            m.reactions,
            None,
            wire::service(&m.action, names),
        ),
        e::Message::Empty(_) => return Ok(None),
    };
    // Without from_id, a group or channel message comes from the chat itself:
    // a channel post, or an anonymous admin posting as the group (#862). As in
    // 9.15.1, that holds for the account's own messages too.
    let sender_id = match from.as_ref().map(marked).transpose()? {
        Some(id) => id,
        None if out && matches!(peer, e::Peer::User(_)) => owner,
        None => chat,
    };
    let sender = User {
        id: sender_id,
        first_name: names
            .get(&sender_id)
            .map(|s| s.trim().to_owned())
            .unwrap_or_default(),
    };
    let date = time(date)?;
    let edit_date = edited.map(time).transpose()?;
    input["id"] = id.into();
    input["sender_id"] = sender_id.into();
    input["sender"] = json!({"title":sender.first_name});
    input["date"] = date.format("%FT%T").to_string().into();
    input["edit_date"] = json!(edit_date.map(|d| d.format("%FT%T").to_string()));
    if let Some(e::MessageReplyHeader::Header(r)) = reply {
        input["reply_to"] = json!({"reply_to_msg_id":r.reply_to_msg_id,"reply_to_top_id":r.reply_to_top_id,
            "forum_topic":r.forum_topic,"quote_text":r.quote_text});
    }
    let mut row = ta_messages::message_snapshot(&input);
    let mut meta = HistoryMetadata {
        top,
        quote: row["reply_to_text"].as_str().map(str::to_owned),
        forward_from: row["forward_from_id"].as_i64(),
        hidden: row["edit_hide"] == 1,
        pinned: row["is_pinned"] == 1,
        outgoing: out,
        reactions_min: matches!(&reactions,Some(e::MessageReactions::Reactions(r)) if r.min),
        raw: row["raw_data"].take(),
        ..Default::default()
    };
    let mut transfer = None;
    if config.should_download_media_for_chat(chat)
        && let Some(m) = &media
    {
        if let Some((info, file)) = observe(m, &config.base.media) {
            meta.media = Some(info);
            transfer = file;
        } else if let Some(kind) = ta_messages::METADATA_ONLY_MEDIA_TYPES
            .iter()
            .copied()
            .find(|&k| k != "poll" && meta.raw.get(k).is_some())
        {
            meta.media = Some(MediaMetadata {
                kind,
                size: (!ta_messages::MAP_PREVIEW_TYPES.contains(&kind)).then_some(0),
                ..Default::default()
            });
        }
    }
    let (document, file) = transfer.unzip();
    let media = file
        .as_ref()
        .filter(|f| f.kind != "document")
        .map(|f| (f.kind, f.id));
    let extra =
        (top.is_some() || meta.quote.is_some() || meta.hidden || media.is_some()).then(|| Extra {
            id,
            top,
            quote: meta.quote.clone(),
            hidden: meta.hidden,
            media,
        });
    let message = Message {
        id,
        date,
        sender,
        text: row["text"].as_str().unwrap_or_default().to_owned(),
        reply_to: row["reply_to_msg_id"].as_i64(),
        edit_date,
        document,
        reactions: counts(reactions),
    };
    Ok(Some((
        Mapped {
            message,
            file,
            extra,
        },
        meta,
    )))
}
