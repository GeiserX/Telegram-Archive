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
    async fn confirm(&self, peer: PeerRef, deleted: &[i32]) -> Result<bool>;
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
    async fn confirm(&self, peer: PeerRef, deleted: &[i32]) -> Result<bool> {
        let e::messages::PeerDialogs::Dialogs(page) = self.peer_dialogs(&[peer]).await?;
        let [e::Dialog::Dialog(d)] = &page.dialogs[..] else {
            return Ok(false);
        };
        if PeerId::from(&d.peer) != peer.id
            || d.top_message <= 0
            || deleted.contains(&d.top_message)
            || !page
                .messages
                .iter()
                .any(|m| m.id() == d.top_message && wire::present(peer, m))
            || !accessible(peer, &page.users, &page.chats)
        {
            return Ok(false);
        }
        if matches!(d.peer, e::Peer::Channel(_)) {
            let e::messages::ChatFull::Full(page) = self.full_chat(peer).await?;
            let e::ChatFull::ChannelFull(c) = page.full_chat else {
                return Ok(false);
            };
            return Ok(Some(c.id) == peer.id.bare_id()
                && !c.hidden_prehistory
                && deleted
                    .iter()
                    .all(|&id| id > c.available_min_id.unwrap_or(0))
                && accessible(peer, &page.users, &page.chats));
        }
        Ok(true)
    }

    async fn pins(&self, peer: PeerRef) -> Result<Messages> {
        self.pinned(peer, 0).await
    }

    async fn reactions(&self, peer: PeerRef, ids: &[i32]) -> Result<e::Updates> {
        self.with_retry(Retry::ONCE).reactions(peer, ids).await
    }
}

pub(crate) fn accessible(peer: PeerRef, users: &[e::User], chats: &[e::Chat]) -> bool {
    match e::Peer::from(peer.id) {
        e::Peer::User(p) => {
            let mut found = users.iter().filter(|u| u.id() == p.user_id);
            matches!(found.next(), Some(e::User::User(u)) if !u.min && !u.deleted && !u.restricted)
                && found.next().is_none()
        }
        kind => {
            let mut found = chats.iter().filter(|c| Some(c.id()) == peer.id.bare_id());
            let allowed = match (kind, found.next()) {
                (e::Peer::Chat(_), Some(e::Chat::Chat(c))) => {
                    !c.left && !c.deactivated && c.migrated_to.is_none()
                }
                (e::Peer::Channel(_), Some(e::Chat::Channel(c))) => {
                    !c.left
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
