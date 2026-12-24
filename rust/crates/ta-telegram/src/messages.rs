use crate::{Backup, Error, PeerId, PeerRef, Result, Retry, retry::Call, tl};
use grammers_session::types::PeerKind;
use std::time::Duration;
use tl::{
    enums::{
        Chat, Message, Peer,
        messages::{Chats, Messages},
    },
    functions::{channels, messages},
    types,
};
use tokio::time::Instant;

pub(crate) fn origin(message: &Message) -> Option<&Peer> {
    match message {
        Message::Message(m) => Some(&m.peer_id),
        Message::Service(m) => Some(&m.peer_id),
        Message::Empty(m) => m.peer_id.as_ref(),
    }
}

pub(crate) fn date(message: &Message) -> Option<i32> {
    match message {
        Message::Message(m) => Some(m.date),
        Message::Service(m) => Some(m.date),
        Message::Empty(_) => None,
    }
}

fn rows(reply: &Messages) -> &[Message] {
    match reply {
        Messages::Messages(r) => &r.messages,
        Messages::Slice(r) => &r.messages,
        Messages::ChannelMessages(r) => &r.messages,
        Messages::NotModified(_) => &[],
    }
}

fn belongs(message: &Message, peer: PeerId) -> bool {
    origin(message).is_none_or(|p| PeerId::from(p) == peer)
}

pub struct Lookup {
    peer: PeerId,
    ids: Vec<i32>,
    reply: Messages,
}

#[derive(Debug)]
pub enum Observation<'a> {
    Present(&'a Message),
    Deleted,
    Unknown,
}

impl Lookup {
    pub fn raw(&self) -> &Messages {
        &self.reply
    }

    /// The non-channel method has no peer argument. Validate every returned
    /// peer and ID before trusting even an explicit empty placeholder.
    pub fn observations(&self) -> impl Iterator<Item = (i32, Observation<'_>)> {
        let messages = rows(&self.reply);
        let aligned = messages.len() == self.ids.len()
            && messages
                .iter()
                .zip(&self.ids)
                .all(|(m, id)| m.id() == *id && belongs(m, self.peer))
            && match &self.reply {
                Messages::Messages(_) => true,
                Messages::ChannelMessages(r) => !r.inexact && r.count == messages.len() as i32,
                Messages::Slice(r) => !r.inexact && r.count == messages.len() as i32,
                Messages::NotModified(_) => false,
            };
        self.ids.iter().map(move |&id| {
            let mut matching = messages.iter().filter(|m| m.id() == id);
            let state = match (matching.next(), matching.next()) {
                (Some(m), None) if belongs(m, self.peer) => match m {
                    Message::Empty(empty)
                        if aligned
                            && (empty.peer_id.is_some()
                                || self.peer.kind() == PeerKind::Channel) =>
                    {
                        Observation::Deleted
                    }
                    Message::Empty(_) => Observation::Unknown,
                    _ => Observation::Present(m),
                },
                _ => Observation::Unknown,
            };
            (id, state)
        })
    }
}

/// One oldest-first page. Save the cursor only after committing the page.
/// The raw reply retains the original order, peer tables, topics and slice metadata.
pub struct History {
    raw: Messages,
    indices: Vec<usize>,
    pub next_after: Option<i32>,
}

impl History {
    pub fn raw(&self) -> &Messages {
        &self.raw
    }

    pub fn messages(&self) -> impl Iterator<Item = &Message> {
        self.indices.iter().map(|&i| &rows(&self.raw)[i])
    }
}

fn check_ids(ids: &[i32]) -> Result<()> {
    if ids.is_empty()
        || ids.len() > 100
        || ids
            .iter()
            .enumerate()
            .any(|(i, &id)| id <= 0 || ids[..i].contains(&id))
    {
        return Err(Error::Invalid("message IDs"));
    }
    Ok(())
}

impl Backup<'_> {
    async fn remember(&self, reply: &Messages) -> Result<()> {
        let (users, chats) = match reply {
            Messages::Messages(r) => (&r.users, &r.chats),
            Messages::Slice(r) => (&r.users, &r.chats),
            Messages::ChannelMessages(r) => (&r.users, &r.chats),
            Messages::NotModified(_) => return Ok(()),
        };
        self.cache(users, chats).await
    }

    pub async fn lookup(&self, peer: PeerRef, ids: &[i32]) -> Result<Lookup> {
        check_ids(ids)?;
        if peer.id.bare_id().is_none() {
            return Err(Error::Invalid("unresolved self peer"));
        }
        let id = ids
            .iter()
            .map(|&id| types::InputMessageId { id }.into())
            .collect();
        let reply = if peer.id.kind() == PeerKind::Channel {
            self.read(&channels::GetMessages {
                channel: peer.into(),
                id,
            })
            .await?
        } else {
            self.read(&messages::GetMessages { id }).await?
        };
        self.remember(&reply).await?;
        Ok(Lookup {
            peer: peer.id,
            ids: ids.to_vec(),
            reply,
        })
    }

    /// The full profile of the user who sent `message` in `chat`, for an
    /// update that named the sender only by id. It sends one request, once.
    ///
    /// As 9.x's Telethon does (`SenderGetter.get_sender`), a cached access
    /// hash asks for the user. Without one, also when only a min constructor
    /// was seen, the message is read again and its reply names the sender.
    pub async fn sender(
        &self,
        chat: PeerId,
        message: i32,
        user: i64,
    ) -> Result<Option<types::User>> {
        let id = PeerId::user(user).ok_or(Error::Invalid("sender"))?;
        let once = self.with_retry(Retry::ONCE);
        let users = if let Some(peer) = self.peer(id).await? {
            let users = once
                .read(&tl::functions::users::GetUsers {
                    id: vec![peer.into()],
                })
                .await?;
            self.cache(&users, &[]).await?;
            users
        } else {
            // Only a channel's messages are read through its access hash.
            let chat = if chat.kind() == PeerKind::Channel {
                let Some(channel) = self.peer(chat).await? else {
                    return Ok(None);
                };
                channel
            } else {
                chat.to_ambient_ref()
            };
            match once.lookup(chat, &[message]).await?.reply {
                Messages::Messages(r) => r.users,
                Messages::Slice(r) => r.users,
                Messages::ChannelMessages(r) => r.users,
                Messages::NotModified(_) => vec![],
            }
        };
        Ok(users.into_iter().find_map(|found| match found {
            tl::enums::User::User(found) if found.id == user => Some(found),
            _ => None,
        }))
    }

    /// The title of a channel, by its marked id. It sends one request, once,
    /// and none without a cached access hash.
    pub async fn title(&self, channel: i64) -> Result<Option<String>> {
        let id = PeerId::from_bot_api_dialog_id(channel).ok_or(Error::Invalid("channel"))?;
        let Some(peer) = self.peer(id).await? else {
            return Ok(None);
        };
        let request = channels::GetChannels {
            id: vec![peer.into()],
        };
        let chats = match self.with_retry(Retry::ONCE).read(&request).await? {
            Chats::Chats(r) => r.chats,
            Chats::Slice(r) => r.chats,
        };
        self.cache(&[], &chats).await?;
        let title = chats.into_iter().find_map(|found| match found {
            Chat::Channel(c) if Some(c.id) == id.bare_id() => Some(c.title),
            Chat::ChannelForbidden(c) if Some(c.id) == id.bare_id() => Some(c.title),
            _ => None,
        });
        title.ok_or(Error::Reply("no such channel")).map(Some)
    }

    /// Fetch IDs strictly above after and strictly below before. Telegram
    /// can ignore min_id/max_id, so enforce the interval again locally.
    pub async fn history(
        &self,
        peer: PeerRef,
        after: i32,
        before: Option<i32>,
        limit: i32,
    ) -> Result<History> {
        if !(1..=100).contains(&limit)
            || after < 0
            || after == i32::MAX
            || before.is_some_and(|b| b <= after)
            || peer.id.bare_id().is_none()
        {
            return Err(Error::Invalid("history bounds or peer"));
        }
        let request = messages::GetHistory {
            peer: peer.into(),
            offset_id: after + 1,
            offset_date: 0,
            add_offset: -limit,
            limit,
            max_id: before.unwrap_or(0),
            min_id: after,
            hash: 0,
        };
        let dc = self.session.home_dc_id().map_err(|_| Error::Store)?;
        let raw = self.read_as(Call::History(after), dc, &request).await?;
        if matches!(raw, Messages::NotModified(_)) {
            return Err(Error::Reply("history without messages"));
        }
        self.remember(&raw).await?;
        let messages = rows(&raw);
        let mut indices = Vec::new();
        let mut highest = after;
        for (i, m) in messages.iter().enumerate() {
            if !belongs(m, peer.id) {
                return Err(Error::Reply("wrong history peer"));
            }
            if m.id() <= after || before.is_some_and(|b| m.id() >= b) {
                continue;
            }
            highest = highest.max(m.id());
            if !matches!(m, Message::Empty(_)) {
                indices.push(i);
            }
        }
        indices.sort_by_key(|&i| messages[i].id());
        if indices.len() > limit as usize
            || indices
                .windows(2)
                .any(|p| messages[p[0]].id() == messages[p[1]].id())
        {
            return Err(Error::Reply("invalid history page"));
        }
        // Sparse pages can be short. A page of empty messages can still advance.
        let next_after =
            (highest > after && highest < i32::MAX && before.is_none_or(|b| highest < b - 1))
                .then_some(highest);
        Ok(History {
            raw,
            indices,
            next_after,
        })
    }

    fn rich_paused(&self) -> bool {
        let pause = self.account.map(|account| &account.rich_pause);
        pause.is_some_and(|end| Some(Instant::now()) < *end.lock().unwrap())
    }

    /// [`Self::rich_message`] in a chat of the store. It looks the chat up
    /// only when no FloodWait pauses the request (telegram_backup.py:809-818).
    pub async fn rich_message_in(&self, chat: PeerId, id: i32) -> Result<Messages> {
        if self.rich_paused() {
            return Ok(types::messages::MessagesNotModified { count: 0 }.into());
        }
        let peer = self.peer(chat).await?;
        self.rich_message(peer.ok_or(Error::Invalid("unknown peer"))?, id)
            .await
    }

    /// Expand a partial rich-message tree without dropping attached entities.
    /// A FloodWait pauses this for all readers of the account. Until its end
    /// the answer is `NotModified`, without a request. Each FloodWait has its
    /// line here, for the caller too (telegram_backup.py:801-826).
    pub async fn rich_message(&self, peer: PeerRef, id: i32) -> Result<Messages> {
        check_ids(&[id])?;
        if self.rich_paused() {
            return Ok(types::messages::MessagesNotModified { count: 0 }.into());
        }
        let peer = peer.into();
        let reply = self.read(&messages::GetRichMessage { peer, id }).await;
        if let (Some(account), Err(Error::Flood { seconds, .. })) = (self.account, &reply) {
            let now = Instant::now();
            let end = now + Duration::from_secs((*seconds).into());
            // A request in flight beside this one may have set a later end.
            let end = {
                let mut pause = account.rich_pause.lock().unwrap();
                let end = pause.map_or(end, |until| until.max(end));
                *pause = Some(end);
                end
            };
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Partial rich messages stay partial for {:.0}s after a FloodWait",
                (end - now).as_secs_f64()
            );
        }
        let reply = reply?;
        self.remember(&reply).await?;
        Ok(reply)
    }

    pub async fn replies(&self, request: &messages::GetReplies) -> Result<Messages> {
        if !(1..=100).contains(&request.limit) || request.msg_id <= 0 {
            return Err(Error::Invalid("reply page"));
        }
        let reply = self.read(request).await?;
        self.remember(&reply).await?;
        Ok(reply)
    }

    pub async fn reactions(&self, peer: PeerRef, ids: &[i32]) -> Result<tl::enums::Updates> {
        check_ids(ids)?;
        self.read(&messages::GetMessagesReactions {
            peer: peer.into(),
            id: ids.to_vec(),
        })
        .await
    }

    pub async fn pinned(&self, peer: PeerRef, offset_id: i32) -> Result<Messages> {
        let reply = self
            .read(&messages::Search {
                peer: peer.into(),
                q: String::new(),
                from_id: None,
                saved_peer_id: None,
                saved_reaction: None,
                top_msg_id: None,
                filter: tl::enums::MessagesFilter::InputMessagesFilterPinned,
                min_date: 0,
                max_date: 0,
                offset_id,
                add_offset: 0,
                limit: 100,
                max_id: 0,
                min_id: 0,
                hash: 0,
            })
            .await?;
        self.remember(&reply).await?;
        Ok(reply)
    }
}
