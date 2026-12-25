// SPDX-License-Identifier: GPL-3.0-or-later
use crate::wire;
use ta_telegram::{
    Backup, Error, PeerId, PeerRef, Result, Retry,
    tl::enums::{self as e, messages::Messages},
};

pub(crate) trait Source {
    async fn resolve(&self, chat: i64) -> Result<PeerRef>;
    async fn lookup(&self, peer: PeerRef, ids: &[i32], once: bool) -> Result<Messages>;
    async fn rich(&self, peer: PeerRef, id: i32) -> Result<Messages>;
    /// The last id this account may no longer read. Only a missing message
    /// above it is a deletion. None: nothing in the chat can be confirmed.
    async fn confirm(&self, peer: PeerRef, batch: &wire::Batch<'_>) -> Result<Option<i32>>;
    async fn pins(&self, peer: PeerRef) -> Result<Messages>;
    async fn reactions(&self, peer: PeerRef, ids: &[i32]) -> Result<e::Updates>;
}

impl Source for Backup<'_> {
    async fn resolve(&self, chat: i64) -> Result<PeerRef> {
        let id = PeerId::from_bot_api_dialog_id(chat).ok_or(Error::Invalid("chat"))?;
        self.peer(id)
            .await?
            .ok_or(Error::Invalid("unresolved peer"))
    }

    async fn lookup(&self, peer: PeerRef, ids: &[i32], once: bool) -> Result<Messages> {
        let client = if once {
            self.with_retry(Retry::ONCE)
        } else {
            *self
        };
        Ok(client.lookup(peer, ids).await?.raw().clone())
    }

    async fn rich(&self, peer: PeerRef, id: i32) -> Result<Messages> {
        self.with_retry(Retry::ONCE).rich_message(peer, id).await
    }

    // An ID lookup alone cannot prove access. In particular messages.getMessages
    // has no peer parameter, and a channel can hide pre-join history.
    async fn confirm(&self, peer: PeerRef, batch: &wire::Batch<'_>) -> Result<Option<i32>> {
        if !readable(peer, &batch.deleted, &self.peer_dialogs(&[peer]).await?) {
            return Ok(None);
        }
        if matches!(e::Peer::from(peer.id), e::Peer::Channel(_)) {
            return Ok(limit(peer, &self.full_chat(peer).await?));
        }
        Ok(Some(0))
    }

    async fn pins(&self, peer: PeerRef) -> Result<Messages> {
        self.pinned(peer, 0).await
    }

    async fn reactions(&self, peer: PeerRef, ids: &[i32]) -> Result<e::Updates> {
        self.with_retry(Retry::ONCE).reactions(peer, ids).await
    }
}

/// The missing ids of `batch` that are deleted. An error confirms none.
pub(crate) async fn confirmed(
    source: &impl Source,
    peer: PeerRef,
    batch: &wire::Batch<'_>,
) -> Result<Vec<i32>> {
    let Some(limit) = source.confirm(peer, batch).await? else {
        return Ok(vec![]);
    };
    let ids: Vec<i32> = batch
        .deleted
        .iter()
        .copied()
        .filter(|&id| id > limit)
        .collect();
    if ids.is_empty() || !matches!(e::Peer::from(peer.id), e::Peer::Channel(_)) {
        return Ok(ids);
    }
    // An admin can open the history after the first lookup and before the
    // access check. An id must then still be missing in a second lookup, which
    // passes the same checks as the first.
    let again = source.lookup(peer, &ids, false).await?;
    Ok(wire::batch(peer, &ids, &again).deleted)
}

/// The chat is open to this account and still returns its last message.
pub(crate) fn readable(
    peer: PeerRef,
    deleted: &[i32],
    e::messages::PeerDialogs::Dialogs(page): &e::messages::PeerDialogs,
) -> bool {
    let [e::Dialog::Dialog(d)] = &page.dialogs[..] else {
        return false;
    };
    PeerId::from(&d.peer) == peer.id
        && d.top_message > 0
        && !deleted.contains(&d.top_message)
        && page
            .messages
            .iter()
            .any(|m| m.id() == d.top_message && wire::present(peer, m))
        && accessible(peer, &page.users, &page.chats)
}

/// A channel's `available_min_id`, the last message this account may not read.
/// A group that hides its history and sends no such id gives no way to tell a
/// deleted message from an unreadable one, so nothing in it is confirmed.
pub(crate) fn limit(
    peer: PeerRef,
    e::messages::ChatFull::Full(page): &e::messages::ChatFull,
) -> Option<i32> {
    let e::ChatFull::ChannelFull(c) = &page.full_chat else {
        return None;
    };
    if Some(c.id) != peer.id.bare_id() || !accessible(peer, &page.users, &page.chats) {
        return None;
    }
    let hidden = c.available_min_id.filter(|&id| id > 0);
    hidden.or((!c.hidden_prehistory).then_some(0))
}

// Used for the lookup reply and for the access check, so both follow one rule.
pub(crate) fn accessible(peer: PeerRef, users: &[e::User], chats: &[e::Chat]) -> bool {
    match e::Peer::from(peer.id) {
        e::Peer::User(p) => {
            let mut found = users.iter().filter(|u| u.id() == p.user_id);
            matches!(found.next(), Some(e::User::User(u)) if !u.min && !u.restricted)
                && found.next().is_none()
        }
        kind => {
            let mut found = chats.iter().filter(|c| Some(c.id()) == peer.id.bare_id());
            let allowed = match (kind, found.next()) {
                (e::Peer::Chat(_), Some(e::Chat::Chat(c))) => {
                    !c.left && !c.deactivated && c.migrated_to.is_none()
                }
                (e::Peer::Channel(_), Some(e::Chat::Channel(c))) => {
                    // Anyone can read a channel with a public name. A channel's
                    // direct messages (monoforum) are private.
                    let public = c.username.as_deref().is_some_and(|name| !name.is_empty())
                        || c.usernames
                            .iter()
                            .flatten()
                            .any(|e::Username::Username(name)| name.active);
                    (!c.left || (public && !c.monoforum))
                        && !c.min
                        && !c.restricted
                        && !matches!(&c.banned_rights, Some(e::ChatBannedRights::Rights(r)) if r.view_messages)
                }
                _ => false,
            };
            allowed && found.next().is_none()
        }
    }
}
