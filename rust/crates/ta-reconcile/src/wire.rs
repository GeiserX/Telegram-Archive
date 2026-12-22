// SPDX-License-Identifier: GPL-3.0-or-later
//! Only complete ordered ID responses may supply deletion candidates.
//! An independent access check must still succeed before writing any of them.
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use ta_telegram::{
    PeerId, PeerRef,
    tl::{
        self,
        enums::{self as e, messages::Messages},
        types as t,
    },
};

pub(crate) type Counts = Vec<(String, i32)>;
pub(crate) struct Batch<'a> {
    pub present: Vec<&'a e::Message>,
    pub expanded: BTreeMap<i32, Value>,
    pub deleted: Vec<i32>,
    pub unknown: usize,
}

pub(crate) fn present(peer: PeerRef, message: &e::Message) -> bool {
    let origin = match message {
        e::Message::Message(m) if m.restriction_reason.is_none() => &m.peer_id,
        e::Message::Service(m) => &m.peer_id,
        e::Message::Empty(_) | e::Message::Message(_) => return false,
    };
    PeerId::from(origin) == peer.id && message.id() > 0
}

fn page(peer: PeerRef, reply: &Messages, pins: bool) -> (&[e::Message], bool) {
    // Only a search tells how much it found. For a lookup by ids, `batch` asks
    // for one row per id, and Telegram documents no meaning for its `count`.
    let counted = |count: i32, rows| !pins || count.min(100) as usize == rows;
    let (rows, exact, users, chats) = match reply {
        Messages::Messages(r) => (&r.messages, true, &r.users, &r.chats),
        Messages::ChannelMessages(r) => (
            &r.messages,
            !r.inexact
                && r.offset_id_offset.unwrap_or(0) == 0
                && counted(r.count, r.messages.len()),
            &r.users,
            &r.chats,
        ),
        Messages::Slice(r) => (
            &r.messages,
            !r.inexact
                && r.next_rate.is_none()
                && r.search_flood.is_none()
                && r.offset_id_offset.unwrap_or(0) == 0
                && counted(r.count, r.messages.len()),
            &r.users,
            &r.chats,
        ),
        Messages::NotModified(_) => return (&[], false),
    };
    let mentions_peer = match e::Peer::from(peer.id) {
        e::Peer::User(p) => users.iter().any(|u| u.id() == p.user_id),
        _ => chats.iter().any(|c| Some(c.id()) == peer.id.bare_id()),
    };
    (
        rows,
        exact && (!mentions_peer || crate::source::accessible(peer, users, chats)),
    )
}

pub(crate) fn batch<'a>(peer: PeerRef, ids: &[i32], reply: &'a Messages) -> Batch<'a> {
    let (rows, exact) = page(peer, reply, false);
    let channel = matches!(e::Peer::from(peer.id), e::Peer::Channel(_));
    let aligned = exact
        && (channel == matches!(reply, Messages::ChannelMessages(_)))
        && rows.len() == ids.len()
        && rows.iter().zip(ids).all(|(m, id)| {
            m.id() == *id
                && match m {
                    e::Message::Empty(v) => v
                        .peer_id
                        .as_ref()
                        .is_none_or(|p| PeerId::from(p) == peer.id),
                    _ => present(peer, m),
                }
        });
    let mut result = Batch {
        present: vec![],
        expanded: BTreeMap::new(),
        deleted: vec![],
        unknown: 0,
    };
    for &id in ids {
        let mut found = rows.iter().filter(|m| m.id() == id);
        match (found.next(), found.next()) {
            (Some(e::Message::Empty(_)), None) if aligned => result.deleted.push(id),
            (Some(m), None) if present(peer, m) => result.present.push(m),
            _ => result.unknown += 1,
        }
    }
    result
}

pub(crate) fn pins(peer: PeerRef, reply: &Messages) -> Option<BTreeSet<i32>> {
    let (rows, exact) = page(peer, reply, true);
    let mut ids = BTreeSet::new();
    (exact && rows.len() <= 100 && rows.iter().all(|m| present(peer, m) && ids.insert(m.id())))
        .then_some(ids)
}

pub(crate) fn counts(r: &e::MessageReactions) -> Option<Counts> {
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

pub(crate) fn reactions(m: &e::Message) -> Option<Counts> {
    match m {
        e::Message::Message(m) => m.reactions.as_ref(),
        e::Message::Service(m) => m.reactions.as_ref(),
        e::Message::Empty(_) => return None,
    }
    .map_or_else(|| Some(vec![]), counts)
}

pub(crate) fn updates(peer: PeerRef, ids: &[i32], updates: e::Updates) -> BTreeMap<i32, Counts> {
    let list = match updates {
        e::Updates::Updates(u) => u.updates,
        e::Updates::Combined(u) => u.updates,
        e::Updates::UpdateShort(u) => vec![u.update],
        _ => vec![],
    };
    list.into_iter()
        .filter_map(|u| {
            let e::Update::MessageReactions(r) = u else {
                return None;
            };
            if !ids.contains(&r.msg_id) || PeerId::from(&r.peer) != peer.id {
                return None;
            }
            Some((r.msg_id, counts(&r.reactions)?))
        })
        .collect()
}

// Like ta-listener's private TL adapter, project only fields consumed by
// ta-messages. Do not retain peer tables or file references.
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

fn label(e::TextWithEntities::Entities(t): &e::TextWithEntities) -> &str {
    &t.text
}
fn poll(p: Option<&e::Poll>, e::PollResults::Results(r): &e::PollResults) -> Value {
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

pub(crate) fn edit_date(m: &t::Message) -> Option<crate::Time> {
    // Telethon treats a zero TL date as absent.
    let seconds = m.edit_date.filter(|&s| s != 0)?;
    chrono::DateTime::from_timestamp(seconds.into(), 0).map(|d| d.naive_utc())
}

pub(crate) fn snapshot(m: &t::Message, expanded: Option<Value>) -> Value {
    let media = match &m.media {
        Some(e::MessageMedia::Poll(v)) => poll(Some(&v.poll), &v.results),
        Some(e::MessageMedia::WebPage(v)) => match &v.webpage {
            e::WebPage::Page(p) => json!({"_":"MessageMediaWebPage","webpage":{"_":"WebPage",
                "url":p.url,"display_url":p.display_url,"site_name":p.site_name,"title":p.title,
                "description":p.description,"type":p.r#type,"author":p.author}}),
            _ => Value::Null,
        },
        _ => Value::Null,
    };
    ta_messages::message_snapshot(&json!({"message":m.message,"media":media,
        "entities":m.entities.iter().flatten().map(entity).collect::<Vec<_>>(),
        "rich_message":expanded.or_else(|| m.rich_message.as_ref().map(ta_capture::rich_message))}))
}
