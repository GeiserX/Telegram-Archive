// SPDX-License-Identifier: GPL-3.0-or-later
//! Small profile photos are shared files. Only the observing account owns the
//! pointer and history. Absence on a partial or inaccessible peer is unknown.
use crate::{directory, receive};
use sqlx::Acquire;
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use ta_config::AccountScopedConfig;
use ta_db::{Database, clean};
use ta_telegram::{
    Backup, Download, FileOutcome, PeerId, PeerRef, Result as Rpc,
    tl::{enums as e, types as t},
};

#[derive(Clone, Copy)]
struct Photo {
    id: i64,
    dc: i32,
}

/// Retain this from the matched dialog entity, never from a sender or a
/// service message's historical photo payload. None means no observation.
#[derive(Clone, Copy)]
pub struct Avatar {
    peer: PeerRef,
    photo: Option<Photo>,
}

impl Avatar {
    pub fn user(u: &t::User) -> Option<Self> {
        PeerId::user(u.id)?;
        if u.min && !u.apply_min_photo {
            return None;
        }
        let photo = match &u.photo {
            Some(e::UserProfilePhoto::Photo(p)) => Some(Photo {
                id: p.photo_id,
                dc: p.dc_id,
            }),
            _ => None,
        };
        Some(Self {
            peer: u.into(),
            photo,
        })
    }

    pub fn chat(c: &t::Chat) -> Option<Self> {
        PeerId::chat(c.id)?;
        Some(Self::group(c.into(), &c.photo))
    }

    pub fn channel(c: &t::Channel) -> Option<Self> {
        PeerId::channel(c.id)?;
        (!c.min).then(|| Self::group(c.into(), &c.photo))
    }

    fn group(peer: PeerRef, photo: &e::ChatPhoto) -> Self {
        Self {
            peer,
            photo: match photo {
                e::ChatPhoto::Photo(p) => Some(Photo {
                    id: p.photo_id,
                    dc: p.dc_id,
                }),
                e::ChatPhoto::Empty => None,
            },
        }
    }

    // A failed avatar never stops the capture. Report it, as 9.x does.
    async fn save<F: Future<Output = Rpc<FileOutcome>>>(
        &self,
        root: &Path,
        chat: i64,
        save: impl Fn(Download, PathBuf) -> F,
        live: bool,
    ) {
        let dir = match folder(root, chat) {
            Err(e) if !live => {
                return ta_say::say!(
                    Error,
                    "telegram_backup",
                    "Error downloading profile photo: {}",
                    ta_telegram::Error::from(e).describe()
                );
            }
            dir => dir,
        };
        let saved = match dir {
            Ok(dir) => self.download(&dir, chat, save).await,
            Err(e) => Err(e.into()),
        };
        let Err(e) = saved else {
            return;
        };
        let e = e.describe();
        if live {
            ta_say::say!(Warn, "listener", "Failed to download avatar: {e}");
        } else {
            ta_say::say!(Warn, "telegram_backup", "Failed to download avatar: {e}");
        }
    }

    async fn download<F: Future<Output = Rpc<FileOutcome>>>(
        &self,
        dir: &Path,
        chat: i64,
        save: impl Fn(Download, PathBuf) -> F,
    ) -> Rpc<()> {
        let Some(photo) = self.photo else {
            return Ok(());
        };
        let suffix = if photo.id == 0 {
            "current".to_owned()
        } else {
            photo.id.to_string()
        };
        let path = dir.join(format!("{chat}_{suffix}.jpg"));
        match path.symlink_metadata() {
            Ok(m) if !m.is_file() || m.len() != 0 => return Ok(()),
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let request = Download {
            location: t::InputPeerPhotoFileLocation {
                big: false,
                peer: self.peer.into(),
                photo_id: photo.id,
            }
            .into(),
            dc: (photo.dc > 0).then_some(photo.dc),
            expected_bytes: None,
            max_bytes: 8 * 1024 * 1024,
        };
        receive(request, &path, 1, true, save).await?;
        Ok(())
    }
}

/// The archive ID comes from Archive::account_id, the owner from Account::me.
/// The config index is never an archive key.
pub struct Capture<'a> {
    pub db: &'a Database,
    pub account: i32,
    pub owner: i64,
    pub scope: &'a AccountScopedConfig<'a>,
}

/// The folder of the avatars of this kind of chat.
fn folder(root: &Path, chat: i64) -> io::Result<PathBuf> {
    fs::create_dir_all(root)?;
    let base = directory(&root.canonicalize()?, "avatars")?;
    directory(&base, if chat > 0 { "users" } else { "chats" })
}

fn log_refresh(reason: &str) {
    ta_say::say!(Warn, "listener", "Failed to update chat metadata: {reason}");
}

struct Metadata<'a> {
    kind: &'static str,
    title: &'a str,
    username: Option<&'a str>,
}

impl Capture<'_> {
    /// Call after the admitted dialog's chat upsert. The caller owns
    /// admission: a followed or whitelisted chat counts even when the chat
    /// filters alone would skip it. A failed file transfer never rolls back a
    /// sighting. An unchanged pointer still retries a file.
    pub async fn dialog<F: Future<Output = Rpc<FileOutcome>>>(
        &self,
        avatar: Avatar,
        save: impl Fn(Download, PathBuf) -> F,
    ) -> Result<(), sqlx::Error> {
        let Some(chat) = avatar.peer.id.bot_api_dialog_id() else {
            return Ok(());
        };
        if self.record(chat, avatar.photo, None).await? {
            avatar
                .save(&self.scope.base.media_path, chat, save, false)
                .await;
        }
        Ok(())
    }

    /// Call only after the listener's tracked/followed, topic and service-row
    /// gates. A failed refresh is isolated from update acknowledgement.
    pub async fn chat_action(&self, source: Backup<'_>, service: &t::MessageService) {
        let refreshed = self
            .refresh(
                service,
                |id| async move {
                    let peer = match source.peer(id).await? {
                        Some(peer) => peer,
                        None if matches!(service.peer_id, e::Peer::Chat(_)) => id.to_ambient_ref(),
                        None => return Err(ta_telegram::Error::Invalid("unresolved channel")),
                    };
                    let e::messages::ChatFull::Full(reply) = source.full_chat(peer).await?;
                    Ok(reply.chats)
                },
                |req, path| async move { source.download(&req, &path).await },
            )
            .await;
        if let Err(e) = refreshed {
            log_refresh(&ta_db::describe_sqlx_error(&e));
        }
    }

    async fn refresh<
        C: Future<Output = Rpc<Vec<e::Chat>>>,
        F: Future<Output = Rpc<FileOutcome>>,
    >(
        &self,
        service: &t::MessageService,
        fetch: impl Fn(PeerId) -> C,
        save: impl Fn(Download, PathBuf) -> F,
    ) -> Result<(), sqlx::Error> {
        let cfg = &self.scope.base.listener;
        if !cfg.enable_listener || !cfg.listen_chat_actions || service.id <= 0 {
            return Ok(());
        }
        let download = match &service.action {
            e::MessageAction::ChatEditPhoto(a) => matches!(a.photo, e::Photo::Photo(_)),
            e::MessageAction::ChatDeletePhoto | e::MessageAction::ChatEditTitle(_) => false,
            _ => return Ok(()),
        };
        let id = match &service.peer_id {
            e::Peer::Chat(p) => PeerId::chat(p.chat_id),
            e::Peer::Channel(p) => PeerId::channel(p.channel_id),
            _ => None,
        };
        let Some(id) = id else { return Ok(()) };
        let Some(chat) = id.bot_api_dialog_id() else {
            return Ok(());
        };
        let topic = match &service.reply_to {
            Some(e::MessageReplyHeader::Header(h)) if h.forum_topic => {
                h.reply_to_top_id.or(h.reply_to_msg_id).map(i64::from)
            }
            _ => None,
        };
        if self.scope.base.should_skip_topic(chat, topic) {
            return Ok(());
        }
        if !with_pool!(
            self.db,
            pool,
            sqlx::query(
                "SELECT 1 FROM chats c JOIN accounts a ON a.id=c.account_id
             WHERE c.account_id=$1 AND c.id=$2 AND a.telegram_user_id=$3"
            )
            .bind(self.account)
            .bind(chat)
            .bind(self.owner)
            .fetch_optional(pool)
            .await?
            .is_some()
        ) {
            return Ok(());
        }
        let chats = match fetch(id).await {
            Ok(chats) => chats,
            Err(e) => {
                log_refresh(&e.describe());
                return Ok(());
            }
        };
        for entity in &chats {
            let (avatar, meta) = match entity {
                e::Chat::Chat(c) if PeerId::chat(c.id) == Some(id) => (
                    Avatar::chat(c),
                    Metadata {
                        kind: "group",
                        title: &c.title,
                        username: None,
                    },
                ),
                e::Chat::Channel(c) if PeerId::channel(c.id) == Some(id) => (
                    Avatar::channel(c),
                    Metadata {
                        kind: if c.megagroup { "group" } else { "channel" },
                        title: &c.title,
                        username: c.username.as_deref(),
                    },
                ),
                _ => continue,
            };
            if let Some(avatar) = avatar
                && self.record(chat, avatar.photo, Some(meta)).await?
                && download
            {
                avatar
                    .save(&self.scope.base.media_path, chat, save, true)
                    .await;
            }
            break;
        }
        Ok(())
    }

    async fn record(
        &self,
        chat: i64,
        photo: Option<Photo>,
        meta: Option<Metadata<'_>>,
    ) -> Result<bool, sqlx::Error> {
        if self.owner <= 0 || self.account <= 0 {
            return Ok(false);
        }
        let photo = photo.map(|p| p.id).filter(|&id| id != 0);
        let pg = self.db.is_postgres();
        let stored = |name| clean::text(pg, name, 255);
        // Serialize comparison and append on the chat, never across network I/O.
        macro_rules! record {
            ($tx:expr, $lock:literal, $now:expr) => {{
                let mut tx = $tx;
                let prior: Option<Option<i64>> = sqlx::query_scalar(concat!(
                    "SELECT avatar_photo_id FROM chats WHERE account_id=$1 AND id=$2
                     AND EXISTS(SELECT 1 FROM accounts WHERE id=$1 AND telegram_user_id=$3)", $lock))
                    .bind(self.account).bind(chat).bind(self.owner).fetch_optional(&mut *tx).await?;
                let Some(old) = prior else { return Ok(false) };
                let now = $now;
                if let Some(m) = meta {
                    sqlx::query("UPDATE chats SET type=$3,title=$4,username=$5,updated_at=$6
                        WHERE account_id=$1 AND id=$2")
                        .bind(self.account).bind(chat).bind(m.kind).bind(stored(m.title)).bind(m.username.map(stored))
                        .bind(&now).execute(&mut *tx).await?;
                }
                if old != photo {
                    sqlx::query("UPDATE chats SET avatar_photo_id=$3,updated_at=$4
                        WHERE account_id=$1 AND id=$2")
                        .bind(self.account).bind(chat).bind(photo).bind(&now).execute(&mut *tx).await?;
                    let mut sighting = tx.begin().await?;
                    let inserted = sqlx::query("INSERT INTO avatar_history(account_id,chat_id,photo_id,seen_at)
                        VALUES($1,$2,$3,$4)").bind(self.account).bind(chat).bind(photo)
                        .bind(&now).execute(&mut *sighting).await;
                    if let Err(e) = inserted {
                        sighting.rollback().await?;
                        ta_say::say!(
                            Warn,
                            "db.adapter",
                            "Could not record an avatar sighting ({}); chat update continues",
                            ta_db::describe_sqlx_error(&e)
                        );
                    } else {
                        sighting.commit().await?;
                    }
                }
                tx.commit().await?;
                Ok(true)
            }};
        }
        match self.db {
            Database::Sqlite(p) => record!(
                ta_db::begin_write(p).await?,
                "",
                ta_db::Stamp(ta_clock::now().naive_utc())
            ),
            Database::Postgres(p) => {
                record!(
                    p.begin().await?,
                    " FOR UPDATE",
                    ta_db::Stamp(ta_clock::now().naive_utc())
                )
            }
        }
    }
}

#[cfg(test)]
mod tests;
