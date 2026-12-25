// SPDX-License-Identifier: GPL-3.0-or-later
//! Project TL onto the public ta-messages input shape. Never persist a whole
//! peer, file reference or session access hash in message JSON.
use crate::Counts;
use chrono::{DateTime, NaiveDateTime};
use serde_json::{Value, json};
use ta_config::ChatKind;
use ta_telegram::{
    PeerId,
    tl::{self, enums as e, types as t},
};

pub fn marked(peer: &e::Peer) -> i64 {
    PeerId::from(peer).bot_api_dialog_id_unchecked()
}
fn date(v: i32) -> NaiveDateTime {
    DateTime::from_timestamp(i64::from(v), 0)
        .unwrap()
        .naive_utc()
}

fn constructor(obj: &impl tl::Serializable) -> String {
    // Boxed TL constructors begin with a little-endian type ID. Read the
    // tag without allocating a second copy of the serialized payload.
    let mut id = None;
    obj.serialize(&mut |part| {
        if id.is_none() {
            id = part.try_into().ok().map(u32::from_le_bytes)
        }
    });
    let mut name = tl::name_for_id(id.unwrap_or_default()).to_owned();
    if let Some(first) = name.get_mut(..1) {
        first.make_ascii_uppercase()
    }
    name
}

/// A deleted account has no name, also when its object still carries one.
/// `min` marks a partial user, which leaves fields out.
pub fn user(u: &t::User) -> Value {
    let name = |field: &Option<String>| field.clone().filter(|_| !u.deleted);
    json!({"id":u.id,"first_name":name(&u.first_name),"last_name":name(&u.last_name),
        "username":name(&u.username),"phone":u.phone,"bot":u.bot,"deleted":u.deleted,"min":u.min})
}

pub struct Peers<'a> {
    users: &'a [e::User],
    chats: &'a [e::Chat],
}
impl<'a> Peers<'a> {
    pub fn new(users: &'a [e::User], chats: &'a [e::Chat]) -> Self {
        Self { users, chats }
    }
    fn chat(&self, id: i64) -> Option<&e::Chat> {
        self.chats.iter().find(|c| match c {
            e::Chat::Chat(c) => -c.id == id,
            e::Chat::Channel(c) => -1_000_000_000_000 - c.id == id,
            _ => false,
        })
    }
    pub fn kind(&self, id: i64) -> Option<ChatKind> {
        let mut k = ChatKind::default();
        if id > 0 {
            k.is_user = true
        } else if id > -1_000_000_000_000 {
            k.is_group = true
        } else if let Some(e::Chat::Channel(c)) = self.chat(id) {
            k.is_group = c.megagroup;
            k.is_channel = !c.megagroup
        } else {
            return None;
        }
        Some(k)
    }
    pub fn identity(&self, id: i64) -> Value {
        if id > 0 {
            if let Some(e::User::User(u)) = self.users.iter().find(|u| u.id() == id) {
                return user(u);
            }
            return Value::Null;
        }
        match self.chat(id) {
            Some(e::Chat::Chat(c)) => json!({"id":id,"title":c.title}),
            Some(e::Chat::Channel(c)) => {
                json!({"id":id,"title":c.title,"username":c.username,"forum":c.forum})
            }
            _ => Value::Null,
        }
    }
}

pub fn counts(r: &e::MessageReactions) -> Option<Counts> {
    let e::MessageReactions::Reactions(r) = r;
    if r.min {
        return None;
    }
    Some(
        r.results
            .iter()
            .filter_map(|e::ReactionCount::Count(c)| {
                let emoji = match &c.reaction {
                    e::Reaction::Emoji(v) if !v.emoticon.is_empty() => v.emoticon.clone(),
                    e::Reaction::CustomEmoji(v) => format!("custom_{}", v.document_id),
                    e::Reaction::Paid => "paid".into(),
                    _ => return None,
                };
                (c.count > 0).then_some((emoji, c.count))
            })
            .collect(),
    )
}

fn entity(e: &e::MessageEntity) -> Value {
    use e::MessageEntity::*;
    let mut v = json!({"_":constructor(e),"offset":e.offset(),"length":e.length()});
    match e {
        Pre(a) => v["language"] = json!(a.language),
        TextUrl(a) => v["url"] = json!(a.url),
        MentionName(a) => v["user_id"] = a.user_id.into(),
        CustomEmoji(a) => v["document_id"] = a.document_id.into(),
        Blockquote(a) => v["collapsed"] = a.collapsed.into(),
        _ => {}
    }
    v
}

use ta_capture::rich_message as rich;

fn label(e::TextWithEntities::Entities(t): &e::TextWithEntities) -> &str {
    &t.text
}
pub fn poll(p: Option<&e::Poll>, e::PollResults::Results(r): &e::PollResults) -> Value {
    let poll = p.map(|e::Poll::Poll(p)| {
        let answers = p
            .answers
            .iter()
            .filter_map(|a| {
                let e::PollAnswer::Answer(a) = a else {
                    return None;
                };
                Some(json!({"text":label(&a.text),"option":a.option}))
            })
            .collect::<Vec<_>>();
        json!({"id":p.id,"answers":answers,"question":label(&p.question),"closed":p.closed,
            "public_voters":p.public_voters,"multiple_choice":p.multiple_choice,"quiz":p.quiz})
    });
    let results=r.results.iter().flatten().map(|e::PollAnswerVoters::Voters(a)|
        json!({"option":a.option,"voters":a.voters,"correct":a.correct})).collect::<Vec<_>>();
    json!({"_":"MessageMediaPoll","poll":poll,"results":{"total_voters":r.total_voters,"results":results}})
}

fn geo(point: &e::GeoPoint) -> Value {
    match point {
        e::GeoPoint::Point(g) => {
            json!({"lat":g.lat,"long":g.long,"accuracy_radius":g.accuracy_radius})
        }
        _ => Value::Null,
    }
}
fn media(m: &e::MessageMedia) -> Value {
    use e::MessageMedia::*;
    match m {
        Poll(v) => poll(Some(&v.poll), &v.results),
        WebPage(v) => {
            let e::WebPage::Page(p) = &v.webpage else {
                return Value::Null;
            };
            json!({"_":"MessageMediaWebPage","webpage":{"_":"WebPage","url":p.url,"display_url":p.display_url,
                "site_name":p.site_name,"title":p.title,"description":p.description}})
        }
        Geo(v) => json!({"_":"MessageMediaGeo","geo":geo(&v.geo)}),
        GeoLive(v) => {
            json!({"_":"MessageMediaGeoLive","geo":geo(&v.geo),"period":v.period,"heading":v.heading})
        }
        Venue(v) => {
            json!({"_":"MessageMediaVenue","geo":geo(&v.geo),"title":v.title,"address":v.address,"provider":v.provider,"venue_id":v.venue_id,"venue_type":v.venue_type})
        }
        Contact(v) => {
            json!({"_":"MessageMediaContact","user_id":v.user_id,"first_name":v.first_name,"last_name":v.last_name,"phone_number":v.phone_number,"vcard":v.vcard})
        }
        Dice(v) => json!({"_":"MessageMediaDice","emoticon":v.emoticon,"value":v.value}),
        Story(v) => json!({"_":"MessageMediaStory","id":v.id,"peer":marked(&v.peer)}),
        Invoice(v) => {
            json!({"_":"MessageMediaInvoice","title":v.title,"description":v.description,"test":v.test,"currency":v.currency,"total_amount":v.total_amount})
        }
        Game(v) => {
            let e::Game::Game(g) = &v.game;
            json!({"_":"MessageMediaGame","game":{"title":g.title,"description":g.description,"short_name":g.short_name}})
        }
        Giveaway(v) => {
            json!({"_":"MessageMediaGiveaway","quantity":v.quantity,"months":v.months,"channels":v.channels,"until_date":ta_capture::giveaway_until(v.until_date)})
        }
        GiveawayResults(v) => {
            json!({"_":"MessageMediaGiveawayResults","winners_count":v.winners_count,"months":v.months})
        }
        Unsupported => json!({"_":"MessageMediaUnsupported"}),
        _ => Value::Null,
    }
}

#[derive(Clone, Copy)]
pub enum Message<'a> {
    Regular(&'a t::Message),
    Service(&'a t::MessageService),
}
impl Message<'_> {
    pub fn chat(self) -> i64 {
        marked(match self {
            Self::Regular(m) => &m.peer_id,
            Self::Service(m) => &m.peer_id,
        })
    }
    pub fn id(self) -> i64 {
        i64::from(match self {
            Self::Regular(m) => m.id,
            Self::Service(m) => m.id,
        })
    }
    pub fn date(self) -> NaiveDateTime {
        date(match self {
            Self::Regular(m) => m.date,
            Self::Service(m) => m.date,
        })
    }
    pub fn edit_date(self) -> Option<NaiveDateTime> {
        match self {
            Self::Regular(m) => m.edit_date.map(date),
            _ => None,
        }
    }
    pub fn metadata_kind(self) -> Option<&'static str> {
        let Self::Regular(m) = self else { return None };
        ta_messages::classify_media_type(&media(m.media.as_ref()?))
    }
    pub fn reactions(self) -> Option<Counts> {
        match self {
            Self::Regular(m) => m.reactions.as_ref().and_then(counts),
            _ => None,
        }
    }
    fn reply(self) -> Value {
        let reply = match self {
            Self::Regular(m) => &m.reply_to,
            Self::Service(m) => &m.reply_to,
        };
        if let Some(e::MessageReplyHeader::Header(h)) = reply {
            json!({"reply_to_msg_id":h.reply_to_msg_id,"reply_to_top_id":h.reply_to_top_id,"forum_topic":h.forum_topic})
        } else {
            Value::Null
        }
    }
    pub fn topic(self) -> Option<i64> {
        if let Self::Service(m) = self
            && matches!(m.action, e::MessageAction::TopicCreate(_))
        {
            return Some(self.id());
        }
        ta_messages::extract_topic_id(&json!({"reply_to":self.reply()}))
    }
    pub fn service(&self) -> Option<&t::MessageService> {
        match self {
            Self::Service(m) => Some(m),
            Self::Regular(_) => None,
        }
    }
    /// The person a service line is about. As 9.x's `event.user_id`: the first
    /// one added, the one removed, and otherwise the sender.
    pub fn subject(self) -> Option<i64> {
        let Self::Service(m) = self else { return None };
        match &m.action {
            e::MessageAction::ChatAddUser(v) => v.users.first().copied(),
            e::MessageAction::ChatDeleteUser(v) => Some(v.user_id),
            _ => m.from_id.as_ref().map(marked),
        }
    }
    pub fn snapshot(self, peers: &Peers<'_>, owner: i64) -> Value {
        let chat = self.chat();
        let (from, out) = match self {
            Self::Regular(m) => (&m.from_id, m.out),
            Self::Service(m) => (&m.from_id, m.out),
        };
        // Without from_id, a group or channel message comes from the chat
        // itself: a channel post, or an anonymous admin posting as the group
        // (#862). As in 9.15.1, that holds for the account's own messages too.
        let sender = Some(
            from.as_ref()
                .map_or(if out && chat > 0 { owner } else { chat }, marked),
        );
        let mut input = json!({"id":self.id(),"chat_id":chat,"sender_id":sender,"sender":sender.map(|id|peers.identity(id)),
            "out":out,"date":self.date().format("%FT%T").to_string(),"reply_to":self.reply()});
        match self {
            Self::Regular(m) => {
                input["message"] = json!(m.message);
                // The signature of a channel post or an anonymous admin, as the sweep keeps it.
                input["post_author"] = json!(m.post_author);
                input["edit_date"] = json!(self.edit_date().map(|d| d.format("%FT%T").to_string()));
                input["edit_hide"] = m.edit_hide.into();
                input["entities"] = m.entities.iter().flatten().map(entity).collect();
                input["grouped_id"] = m.grouped_id.into();
                input["media"] = m.media.as_ref().map(media).into();
                input["rich_message"] = m.rich_message.as_ref().map(rich).into();
                if let Some(e::MessageFwdHeader::Header(f)) = &m.fwd_from {
                    input["fwd_from"] = json!({"from_id":f.from_id.as_ref().map(marked),"channel_post":f.channel_post,
                        "saved_from_peer":f.saved_from_peer.as_ref().map(marked),"saved_from_msg_id":f.saved_from_msg_id});
                }
            }
            Self::Service(m) => {
                let actor = match &m.action {
                    e::MessageAction::ChatAddUser(v) => v.users.first().copied(),
                    e::MessageAction::ChatDeleteUser(v) => Some(v.user_id),
                    _ => None,
                };
                input["affected_name"] = actor
                    .and_then(|id| ta_messages::sender_display_name(&peers.identity(id)))
                    .into();
                input["action"] = ta_capture::service_action(&m.action);
            }
        }
        let mut row = ta_messages::message_snapshot(&input);
        row["forward_from_id"] = Value::Null;
        // As in 9.x, a live service message has no formatting list. The next
        // backup that reads it adds one.
        if let (Self::Service(_), Some(raw)) = (self, row["raw_data"].as_object_mut()) {
            raw.shift_remove("entities");
        }
        row
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 9.x stores a giveaway's end with isoformat() of Telethon's UTC datetime
    // (message_utils.py:1683-1687), on the live path as on history.
    #[test]
    fn a_live_giveaway_ends_at_an_iso_utc_time() {
        let giveaway = e::MessageMedia::Giveaway(t::MessageMediaGiveaway {
            only_new_subscribers: false,
            winners_are_visible: false,
            channels: vec![1, 2],
            countries_iso2: None,
            prize_description: None,
            quantity: 3,
            months: Some(3),
            stars: None,
            until_date: 1_788_220_800,
        });
        assert_eq!(
            media(&giveaway)["until_date"],
            json!("2026-09-01T00:00:00+00:00")
        );
    }
}
