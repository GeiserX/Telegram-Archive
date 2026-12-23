// SPDX-License-Identifier: GPL-3.0-or-later
use std::{collections::HashMap, path::Path};
use ta_backup::{
    Client, Document, Error, Folder, HistoryMetadata, Message, Result, SenderProfile, User,
};
use ta_capture::{Attachment, Names};
use ta_config::MediaConfig;
use ta_telegram::{
    Backup, PeerId, PeerRef, Retry,
    tl::enums::{self as e, messages::Messages},
};

pub(super) struct Entity {
    pub peer: PeerRef,
    pub name: String,
}

pub(super) struct Page {
    pub received: chrono::NaiveDateTime,
    pub messages: Vec<e::Message>,
    pub names: Names,
    pub profiles: HashMap<i64, SenderProfile>,
    pub next: Option<i32>,
}

pub(super) trait Source: ta_assets::map::Source + Sync {
    async fn resolve(&self, chat: i64) -> std::result::Result<Entity, Fault>;
    async fn page(
        &self,
        peer: PeerRef,
        after: i32,
        before: i32,
    ) -> std::result::Result<Page, Fault>;
    async fn session_names(&self, _ids: &[i64]) -> Names {
        Names::new()
    }
    fn rich(
        &self,
        peer: PeerRef,
        id: i32,
    ) -> impl Future<Output = std::result::Result<Vec<e::Message>, ta_telegram::Error>> + Send;
    fn download_to(
        &self,
        peer: PeerRef,
        id: i64,
        file: &Attachment,
        config: &MediaConfig,
        path: &Path,
    ) -> impl Future<Output = Result<()>> + Send;
}

impl Source for Backup<'_> {
    async fn resolve(&self, chat: i64) -> std::result::Result<Entity, Fault> {
        let id = PeerId::from_bot_api_dialog_id(chat).ok_or(Error::Invalid)?;
        let peer = self.peer(id).await?.ok_or(Error::Client)?;
        let e::messages::PeerDialogs::Dialogs(reply) = match self.peer_dialogs(&[peer]).await {
            Ok(reply) => reply,
            Err(e) => {
                return Err(match &e {
                    ta_telegram::Error::Rpc { name, .. }
                        if matches!(
                            name.as_str(),
                            "CHANNEL_PRIVATE" | "CHAT_FORBIDDEN" | "USER_BANNED_IN_CHANNEL"
                        ) =>
                    {
                        Fault::NoAccess(ta_capture::reason(&e))
                    }
                    _ => e.into(),
                });
            }
        };
        for user in reply.users {
            if let e::User::User(u) = user
                && PeerId::user(u.id) == Some(id)
            {
                let mut name = u.first_name.unwrap_or_default();
                if let Some(last) = u.last_name.filter(|s| !s.is_empty()) {
                    name.push_str(&format!(" {last}"));
                }
                if let Some(username) = u.username.filter(|s| !s.is_empty()) {
                    name.push_str(&format!(" (@{username})"));
                }
                if name.is_empty() {
                    name = format!("User {}", u.id);
                }
                return Ok(Entity { peer, name });
            }
        }
        for c in reply.chats {
            let (bare, title) = match c {
                e::Chat::Chat(c) if PeerId::chat(c.id) == Some(id) => (c.id, c.title),
                e::Chat::Channel(c) if PeerId::channel(c.id) == Some(id) => (c.id, c.title),
                e::Chat::Forbidden(c) if PeerId::chat(c.id) == Some(id) => return Err(closed()),
                e::Chat::ChannelForbidden(c) if PeerId::channel(c.id) == Some(id) => {
                    return Err(closed());
                }
                _ => continue,
            };
            let name = if title.is_empty() {
                format!("Chat {bare}")
            } else {
                title
            };
            return Ok(Entity { peer, name });
        }
        Err(Error::Client.into())
    }

    async fn page(
        &self,
        peer: PeerRef,
        after: i32,
        before: i32,
    ) -> std::result::Result<Page, Fault> {
        // ta-telegram applies its read retry policy and verifies peer, bounds
        // and ascending order even when the server ignores min_id/max_id.
        let history = self.history(peer, after, Some(before), 100).await?;
        let received = chrono::Utc::now().naive_utc();
        let (users, chats) = match history.raw() {
            Messages::Messages(p) => (&p.users, &p.chats),
            Messages::Slice(p) => (&p.users, &p.chats),
            Messages::ChannelMessages(p) => (&p.users, &p.chats),
            Messages::NotModified(_) => return Err(Error::Client.into()),
        };
        Ok(Page {
            received,
            messages: history.messages().cloned().collect(),
            names: ta_capture::names(users, chats),
            profiles: ta_capture::profiles(users),
            next: history.next_after,
        })
    }

    async fn session_names(&self, ids: &[i64]) -> Names {
        ta_capture::session_names(self, ids).await
    }

    async fn rich(
        &self,
        peer: PeerRef,
        id: i32,
    ) -> std::result::Result<Vec<e::Message>, ta_telegram::Error> {
        Ok(
            match self.with_retry(Retry::ONCE).rich_message(peer, id).await? {
                Messages::Messages(p) => p.messages,
                Messages::Slice(p) => p.messages,
                Messages::ChannelMessages(p) => p.messages,
                Messages::NotModified(_) => vec![],
            },
        )
    }

    async fn download_to(
        &self,
        peer: PeerRef,
        id: i64,
        file: &Attachment,
        config: &MediaConfig,
        path: &Path,
    ) -> Result<()> {
        ta_capture::download_attachment_to(*self, peer, id, file, config, path).await
    }
}

/// A closed chat comes as an empty entry, without an error code.
fn closed() -> Fault {
    Fault::NoAccess("Telegram lists it as closed for this account".into())
}

/// Why a chat or a range could not be read, in words that are safe to log.
///
/// A rejected session ends the gap fill, as it ends the sweep: no later chat
/// can succeed, so the caller stops and reports a sign-in problem. Any other
/// Telegram error costs only the chat or range it hit. That includes a
/// FloodWait, on a history page here or on a media refresh (ta-capture
/// `gap_transfer`), as 9.14.2 counts any failed range as one error.
#[derive(Debug)]
pub(super) enum Fault {
    SignedOut,
    NoAccess(String),
    Other(String),
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SignedOut => write!(f, "{}", Error::Unauthorized),
            Self::NoAccess(why) | Self::Other(why) => f.write_str(why),
        }
    }
}

impl From<ta_telegram::Error> for Fault {
    fn from(error: ta_telegram::Error) -> Self {
        match error {
            ta_telegram::Error::Unauthorized | ta_telegram::Error::CodeExpired => Self::SignedOut,
            e => Self::Other(ta_capture::reason(&e)),
        }
    }
}

impl From<Error> for Fault {
    fn from(error: Error) -> Self {
        match error {
            Error::Unauthorized => Self::SignedOut,
            e => Self::Other(e.to_string()),
        }
    }
}

impl From<Fault> for Error {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::SignedOut => Self::Unauthorized,
            _ => Self::Client,
        }
    }
}

/// The writer can reuse an existing local file or request the one attachment
/// on this row. It must never open unbounded history or perform a sweep.
pub(super) struct DownloadOnly<'a, S> {
    pub received: chrono::NaiveDateTime,
    pub source: &'a S,
    pub peer: PeerRef,
    pub message: i64,
    pub file: Option<Attachment>,
    pub metadata: Option<HistoryMetadata>,
    pub config: &'a MediaConfig,
}

impl<S: Source> Client for DownloadOnly<'_, S> {
    fn history_observed_at(&self) -> chrono::NaiveDateTime {
        self.received
    }

    fn take_metadata(&mut self) -> Option<HistoryMetadata> {
        self.metadata.take()
    }

    async fn download(&mut self, chat: i64, id: i64, doc: &Document) -> Result<Vec<u8>> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("payload");
        self.download_to(chat, id, doc, &path).await?;
        let bytes = tokio::fs::read(path).await?;
        if bytes.len() as u64 != doc.size {
            return Err(Error::ShortDownload);
        }
        Ok(bytes)
    }

    async fn download_to(&mut self, chat: i64, id: i64, doc: &Document, path: &Path) -> Result<()> {
        let file = self.file.as_ref().ok_or(Error::Invalid)?;
        if Some(chat) != self.peer.id.bot_api_dialog_id()
            || self.message != id
            || doc.id != file.id
            || file.download.expected_bytes != Some(doc.size)
        {
            return Err(Error::Invalid);
        }
        self.source
            .download_to(self.peer, id, file, self.config, path)
            .await
    }

    async fn dialogs(&mut self, _: bool) -> Result<Vec<User>> {
        Err(Error::Client)
    }
    async fn history(&mut self, _: i64, _: i64) -> Result<()> {
        Err(Error::Client)
    }
    async fn next_message(&mut self) -> Result<Option<Message>> {
        Err(Error::Client)
    }
    async fn pinned(&mut self, _: i64, _: usize) -> Result<Vec<i64>> {
        Err(Error::Client)
    }
    async fn folders(&mut self) -> Result<Vec<Folder>> {
        Err(Error::Client)
    }
}
