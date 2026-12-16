use crate::{
    Backup, Error, PeerId, PeerRef, Result, cache,
    messages::{date, origin},
    tl,
};
use grammers_session::types::PeerKind;
use tl::{
    enums::{
        self, Dialog, ForumTopic,
        messages::{Dialogs, ForumTopics},
    },
    functions::{channels, contacts, messages, users},
    types,
};

pub struct Page<T, C> {
    pub raw: T,
    pub next: Option<C>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Folder {
    Main,
    Archived,
}

#[derive(Clone, Copy)]
pub struct DialogCursor {
    folder: Option<Folder>,
    limit: i32,
    offset: Option<(PeerRef, i32, i32)>,
    exclude_pinned: bool,
}

impl DialogCursor {
    pub fn first(folder: Folder) -> Self {
        Self {
            folder: Some(folder),
            limit: 100,
            offset: None,
            exclude_pinned: false,
        }
    }

    /// Leave folder_id unset to include archived dialogs in the same ordering.
    pub fn all() -> Self {
        Self {
            folder: None,
            ..Self::first(Folder::Main)
        }
    }

    /// Cap this request at the remaining positive dialog budget.
    pub fn with_limit(mut self, remaining: usize) -> Self {
        self.limit = remaining.clamp(1, 100) as i32;
        self
    }
}

#[derive(Clone, Copy)]
pub struct TopicCursor {
    peer: PeerRef,
    date: i32,
    id: i32,
    topic: i32,
    seen: usize,
    initial_count: Option<i32>,
    pages: u8,
}

impl TopicCursor {
    pub fn first(peer: PeerRef) -> Self {
        Self {
            peer,
            date: 0,
            id: 0,
            topic: 0,
            seen: 0,
            initial_count: None,
            pages: 0,
        }
    }
}

impl Backup<'_> {
    pub async fn dialogs(&self, cursor: DialogCursor) -> Result<Page<Dialogs, DialogCursor>> {
        let (offset_peer, offset_id, offset_date) = cursor
            .offset
            .map(|(peer, id, date)| (peer.into(), id, date))
            .unwrap_or((enums::InputPeer::Empty, 0, 0));
        let raw = self
            .read(&messages::GetDialogs {
                folder_id: cursor.folder.map(|folder| match folder {
                    Folder::Main => 0,
                    Folder::Archived => 1,
                }),
                exclude_pinned: cursor.exclude_pinned,
                offset_date,
                offset_id,
                offset_peer,
                limit: cursor.limit,
                hash: 0,
            })
            .await?;
        let next = match &raw {
            Dialogs::NotModified(_) => return Err(Error::Reply("uncached dialogs")),
            Dialogs::Dialogs(r) => {
                cache(self.session, &r.users, &r.chats).await?;
                None
            }
            Dialogs::Slice(r) => {
                cache(self.session, &r.users, &r.chats).await?;
                if r.dialogs.is_empty() || r.dialogs.len() as i32 >= r.count {
                    None
                } else {
                    // The message ID alone is not unique across channels.
                    let anchor = r.dialogs.iter().rev().find_map(|d| {
                        let Dialog::Dialog(d) = d else { return None };
                        if d.pinned {
                            return None;
                        }
                        r.messages
                            .iter()
                            .find(|m| m.id() == d.top_message && origin(m) == Some(&d.peer))
                            .and_then(|m| Some((PeerId::from(&d.peer), m.id(), date(m)?)))
                    });
                    let offset = if let Some((id, message, date)) = anchor {
                        Some((
                            self.peer(id)
                                .await?
                                .ok_or(Error::Reply("missing dialog peer"))?,
                            message,
                            date,
                        ))
                    } else if !cursor.exclude_pinned && r.dialogs.iter().all(Dialog::pinned) {
                        None
                    } else {
                        return Err(Error::Reply("missing dialog anchor"));
                    };
                    if cursor.exclude_pinned && offset == cursor.offset {
                        return Err(Error::Reply("repeated dialog page"));
                    }
                    Some(DialogCursor {
                        offset,
                        exclude_pinned: true,
                        ..cursor
                    })
                }
            }
        };
        Ok(Page { raw, next })
    }

    pub async fn dialog_filters(&self) -> Result<enums::messages::DialogFilters> {
        self.read(&messages::GetDialogFilters {}).await
    }

    pub async fn peer_dialogs(&self, peers: &[PeerRef]) -> Result<enums::messages::PeerDialogs> {
        if !(1..=100).contains(&peers.len()) {
            return Err(Error::Invalid("dialog batch"));
        }
        let raw = self
            .read(&messages::GetPeerDialogs {
                peers: peers
                    .iter()
                    .map(|p| types::InputDialogPeer { peer: p.into() }.into())
                    .collect(),
            })
            .await?;
        let enums::messages::PeerDialogs::Dialogs(r) = &raw;
        cache(self.session, &r.users, &r.chats).await?;
        Ok(raw)
    }

    pub async fn topics(&self, cursor: TopicCursor) -> Result<Page<ForumTopics, TopicCursor>> {
        if cursor.pages >= 50 {
            return Err(Error::Reply("topic page cap reached"));
        }
        let raw = self
            .read(&messages::GetForumTopics {
                peer: cursor.peer.into(),
                q: None,
                offset_date: cursor.date,
                offset_id: cursor.id,
                offset_topic: cursor.topic,
                limit: 100,
            })
            .await?;
        let ForumTopics::Topics(r) = &raw;
        cache(self.session, &r.users, &r.chats).await?;
        // Deleting topics already seen can shrink later counts without
        // reducing the number of topics still beyond the cursor.
        let initial_count = cursor.initial_count.unwrap_or(r.count);
        let seen = cursor.seen + r.topics.len();
        let next = match r.topics.last() {
            None => None,
            Some(_) if initial_count > 0 && seen >= initial_count as usize => None,
            Some(last) => {
                if last.id() == cursor.topic {
                    return Err(Error::Reply("repeated topic page"));
                }
                // Deleted topics carry just the ID. Use the last available
                // message anchor but include deleted topics in the cursor.
                let (id, date) = r
                    .topics
                    .iter()
                    .rev()
                    .find_map(|t| {
                        let ForumTopic::Topic(t) = t else { return None };
                        if t.top_message == 0 {
                            return None;
                        }
                        let stamp = r
                            .messages
                            .iter()
                            .find(|m| m.id() == t.top_message && origin(m) == Some(&t.peer))
                            .and_then(date)
                            .unwrap_or(t.date);
                        Some((
                            t.top_message,
                            if r.order_by_create_date {
                                t.date
                            } else {
                                stamp
                            },
                        ))
                    })
                    .unwrap_or((0, cursor.date));
                Some(TopicCursor {
                    id,
                    date,
                    topic: last.id(),
                    seen,
                    initial_count: Some(initial_count),
                    pages: cursor.pages + 1,
                    ..cursor
                })
            }
        };
        Ok(Page { raw, next })
    }

    pub async fn custom_emoji(&self, ids: &[i64]) -> Result<Vec<enums::Document>> {
        if !(1..=100).contains(&ids.len()) {
            return Err(Error::Invalid("emoji batch"));
        }
        self.read(&messages::GetCustomEmojiDocuments {
            document_id: ids.to_vec(),
        })
        .await
    }

    pub async fn resolve_username(&self, username: &str) -> Result<enums::contacts::ResolvedPeer> {
        let username = username.trim_start_matches('@');
        if username.is_empty() {
            return Err(Error::Invalid("username"));
        }
        let raw = self
            .read(&contacts::ResolveUsername {
                username: username.into(),
                referer: None,
            })
            .await?;
        let enums::contacts::ResolvedPeer::Peer(r) = &raw;
        cache(self.session, &r.users, &r.chats).await?;
        Ok(raw)
    }

    pub async fn contacts(&self) -> Result<enums::contacts::Contacts> {
        let raw = self.read(&contacts::GetContacts { hash: 0 }).await?;
        if let enums::contacts::Contacts::Contacts(c) = &raw {
            cache(self.session, &c.users, &[]).await?;
        }
        Ok(raw)
    }

    pub async fn full_chat(&self, peer: PeerRef) -> Result<enums::messages::ChatFull> {
        match peer.id.kind() {
            PeerKind::Channel => {
                self.read(&channels::GetFullChannel {
                    channel: peer.into(),
                })
                .await
            }
            PeerKind::Chat => {
                self.read(&messages::GetFullChat {
                    chat_id: peer.into(),
                })
                .await
            }
            PeerKind::User => Err(Error::Invalid("chat peer")),
        }
    }

    pub async fn full_user(&self, peer: PeerRef) -> Result<enums::users::UserFull> {
        if peer.id.kind() != PeerKind::User {
            return Err(Error::Invalid("user peer"));
        }
        self.read(&users::GetFullUser { id: peer.into() }).await
    }
}

impl Page<Dialogs, DialogCursor> {
    /// Collect these from both folders before starting the listener.
    pub fn channel_states(&self) -> impl Iterator<Item = crate::ChannelState> + '_ {
        let dialogs: &[Dialog] = match &self.raw {
            Dialogs::Dialogs(r) => &r.dialogs,
            Dialogs::Slice(r) => &r.dialogs,
            Dialogs::NotModified(_) => &[],
        };
        dialogs.iter().filter_map(|dialog| {
            let Dialog::Dialog(d) = dialog else {
                return None;
            };
            let enums::Peer::Channel(c) = &d.peer else {
                return None;
            };
            Some(crate::ChannelState {
                id: c.channel_id,
                pts: d.pts.filter(|&p| p > 0)?,
            })
        })
    }
}
