use crate::{Message, Result, media::Media};
use std::collections::HashMap;

pub const DEFAULT_ACCOUNT_ID: i64 = 1;

/// A trusted login may adopt the migrated account. Never pass an untrusted
/// export owner here. The exporter cannot establish account ownership.
pub trait Accounts {
    /// Lowest matching archive id, if multiple rows already exist.
    fn find_owner(&mut self, telegram_user_id: i64) -> Result<Option<i64>>;
    fn set_label(&mut self, id: i64, label: &str) -> Result<()>;
    /// Atomically set owner and label on row 1 only if its owner is NULL.
    fn claim_default(&mut self, telegram_user_id: i64, label: &str) -> Result<bool>;
    fn create_account(&mut self, telegram_user_id: i64, label: &str) -> Result<i64>;
}

pub fn ensure_account(
    db: &mut impl Accounts,
    telegram_user_id: i64,
    env_index: usize,
    label: &str,
) -> Result<i64> {
    if let Some(id) = db.find_owner(telegram_user_id)? {
        db.set_label(id, label)?;
        return Ok(id);
    }
    if env_index == 1 && db.claim_default(telegram_user_id, label)? {
        return Ok(DEFAULT_ACCOUNT_ID);
    }
    db.create_account(telegram_user_id, label)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChatKey {
    pub account_id: i64,
    pub chat_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Names {
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub title: Option<String>,
}

impl Names {
    pub(crate) fn blank(&self) -> bool {
        [&self.first_name, &self.last_name, &self.title]
            .into_iter()
            .all(|name| name.as_deref().is_none_or(|s| s.trim().is_empty()))
    }

    /// Only our own name for a private chat whose export had none.
    fn unnamed(&self) -> bool {
        self.first_name.as_deref() == Some(crate::importer::UNKNOWN)
            && [&self.last_name, &self.title]
                .into_iter()
                .all(|name| name.as_deref().is_none_or(|s| s.trim().is_empty()))
    }
}

/// Only Some fields are written on conflict. Never replace captured user
/// names, usernames, account-deleted state or opaque chat references.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChatPatch {
    pub kind: Option<&'static str>,
    pub first_name: Option<String>,
    pub title: Option<String>,
}

impl ChatPatch {
    pub fn new(kind: &str, name: Option<String>, existing: Option<&Names>) -> Self {
        let mut patch = Self::default();
        let fill = existing.is_none_or(Names::blank);
        let named = name.as_deref().is_some_and(|s| !s.trim().is_empty());
        if kind == "html_export" {
            if existing.is_none() {
                patch.title = name;
            }
            return patch;
        }
        patch.kind = Some(match kind {
            "personal_chat" | "bot_chat" | "saved_messages" => "private",
            "private_group" => "group",
            "private_supergroup" | "public_supergroup" => "supergroup",
            "private_channel" | "public_channel" => "channel",
            _ => "unknown",
        });
        if matches!(kind, "personal_chat" | "bot_chat") {
            if fill || named && existing.is_some_and(Names::unnamed) {
                patch.first_name = name;
            }
        } else if fill || named {
            patch.title = name;
        }
        patch
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncStatus {
    pub last_message_id: i64,
    pub message_count: usize,
}

/// Storage operations are synchronous and durable on return. Scope all rows
/// by the supplied account and chat. Users are global, metadata keys already
/// include account scope. Serialize imports per account.
pub trait Storage {
    fn metadata(&mut self, key: &str) -> Result<Option<String>>;
    fn set_metadata(&mut self, key: &str, value: &str) -> Result<()>;
    fn message_count(&mut self, key: ChatKey) -> Result<i64>;
    fn has_messages(&mut self, key: ChatKey) -> Result<bool> {
        Ok(self.message_count(key)? > 0)
    }
    fn chat_names(&mut self, key: ChatKey) -> Result<Option<Names>>;
    fn upsert_chat(&mut self, key: ChatKey, patch: ChatPatch) -> Result<()>;
    /// Set the chat's title only while it still is `placeholder`, as one
    /// step, so a title another writer set since is kept. Durable adapters
    /// must check and write in one statement.
    fn replace_placeholder_title(
        &mut self,
        key: ChatKey,
        placeholder: &str,
        title: &str,
    ) -> Result<()> {
        if self
            .chat_names(key)?
            .is_some_and(|names| names.title.as_deref() == Some(placeholder))
        {
            let patch = ChatPatch {
                title: Some(title.into()),
                ..Default::default()
            };
            self.upsert_chat(key, patch)?;
        }
        Ok(())
    }
    fn user_names(&mut self, id: i64) -> Result<Option<Names>>;
    fn set_first_name(&mut self, id: i64, name: &str) -> Result<()>;
    /// Upsert by (account, chat, id), using [`Message::merge_into`] on
    /// conflict. Skip unchanged rows. Keep any unrelated archive columns.
    /// Return the IDs the database refused for their value.
    fn upsert_messages(&mut self, key: ChatKey, messages: Vec<Message>) -> Result<Vec<i64>>;
    /// Return all rows for this message, irrespective of id or type.
    fn media_rows(&mut self, key: ChatKey, message_id: i64) -> Result<Vec<Media>>;
    /// Upsert by (account, opaque media id), retaining unrelated columns.
    fn upsert_media(&mut self, key: ChatKey, row: Media) -> Result<()>;
    /// Publish a copied attachment only if no other ID owns this message.
    /// Serialize the check and write with backup. False means backup won.
    fn publish_media(&mut self, key: ChatKey, row: Media) -> Result<bool>;
    /// Apply the same publication guard to a verified metadata refresh.
    /// False also means the row is gone, changed type or path, was
    /// requeued, or now records other bytes (size or hash) than the import
    /// verified.
    /// Durable adapters must also preserve byte-specific columns outside Media.
    fn refresh_media(&mut self, key: ChatKey, mut row: Media) -> Result<bool> {
        let Some(old) = self.unchanged_media(key, &row)? else {
            return Ok(false);
        };
        row.mime_type = row.mime_type.or(old.mime_type);
        row.width = row.width.or(old.width);
        row.height = row.height.or(old.height);
        row.duration = row.duration.or(old.duration);
        self.publish_media(key, row)
    }
    /// Publish new bytes over a row whose file was reusable when read, as
    /// `seen`. Apply refresh_media's guard to `seen`: false also means the
    /// row was removed or changed since. The old hash is not kept.
    fn replace_media(&mut self, key: ChatKey, seen: &Media, row: Media) -> Result<bool> {
        if self.unchanged_media(key, seen)?.is_none() {
            return Ok(false);
        }
        self.publish_media(key, row)
    }
    #[doc(hidden)]
    /// The archived row, if it still has the type, path, size and hash of
    /// `seen` and is downloaded. A row removed since stays removed.
    fn unchanged_media(&mut self, key: ChatKey, seen: &Media) -> Result<Option<Media>> {
        Ok(self
            .media_rows(key, seen.message_id)?
            .into_iter()
            .find(|old| {
                old.id == seen.id
                    && old.kind == seen.kind
                    && old.file_path == seen.file_path
                    && old.downloaded
                    && old.file_size == seen.file_size
                    && old.content_hash == seen.content_hash
            }))
    }
    /// Recount distinct archived messages even when a merge fills a gap
    /// at or below the existing cursor. Never move the cursor backwards.
    fn advance_sync(&mut self, key: ChatKey, last_message_id: i64) -> Result<()>;
}

/// In-memory implementation for small imports, tests and adapter examples.
/// A durable adapter is required for cross-process resume.
#[derive(Default)]
pub struct MemoryStore {
    pub metadata: HashMap<String, String>,
    pub chats: HashMap<ChatKey, (Option<&'static str>, Names)>,
    pub users: HashMap<i64, Names>,
    pub messages: HashMap<ChatKey, HashMap<i64, Message>>,
    pub media: HashMap<(ChatKey, i64), Vec<Media>>,
    pub sync: HashMap<ChatKey, SyncStatus>,
}

impl Storage for MemoryStore {
    fn metadata(&mut self, key: &str) -> Result<Option<String>> {
        Ok(self.metadata.get(key).cloned())
    }

    fn set_metadata(&mut self, key: &str, value: &str) -> Result<()> {
        self.metadata.insert(key.into(), value.into());
        Ok(())
    }

    fn message_count(&mut self, key: ChatKey) -> Result<i64> {
        Ok(self.messages.get(&key).map_or(0, |rows| rows.len() as i64))
    }

    fn chat_names(&mut self, key: ChatKey) -> Result<Option<Names>> {
        Ok(self.chats.get(&key).map(|(_, names)| names.clone()))
    }

    fn upsert_chat(&mut self, key: ChatKey, patch: ChatPatch) -> Result<()> {
        let (kind, names) = self.chats.entry(key).or_default();
        if patch.kind.is_some() {
            *kind = patch.kind;
        }
        if patch.first_name.is_some() {
            names.first_name = patch.first_name;
        }
        if patch.title.is_some() {
            names.title = patch.title;
        }
        Ok(())
    }

    fn user_names(&mut self, id: i64) -> Result<Option<Names>> {
        Ok(self.users.get(&id).cloned())
    }

    fn set_first_name(&mut self, id: i64, name: &str) -> Result<()> {
        self.users.entry(id).or_default().first_name = Some(name.into());
        Ok(())
    }

    fn upsert_messages(&mut self, key: ChatKey, messages: Vec<Message>) -> Result<Vec<i64>> {
        let rows = self.messages.entry(key).or_default();
        for message in messages {
            if let Some(old) = rows.get_mut(&message.id) {
                message.merge_into(old);
            } else {
                rows.insert(message.id, message);
            }
        }
        Ok(vec![])
    }

    fn media_rows(&mut self, key: ChatKey, message_id: i64) -> Result<Vec<Media>> {
        Ok(self
            .media
            .get(&(key, message_id))
            .cloned()
            .unwrap_or_default())
    }

    fn upsert_media(&mut self, key: ChatKey, row: Media) -> Result<()> {
        self.media.retain(|&(other, message), rows| {
            if other.account_id == key.account_id && (other, message) != (key, row.message_id) {
                rows.retain(|existing| existing.id != row.id);
            }
            !rows.is_empty()
        });
        let rows = self.media.entry((key, row.message_id)).or_default();
        if let Some(old) = rows.iter_mut().find(|m| m.id == row.id) {
            *old = row;
        } else {
            rows.push(row);
        }
        Ok(())
    }

    fn publish_media(&mut self, key: ChatKey, row: Media) -> Result<bool> {
        if self
            .media_rows(key, row.message_id)?
            .iter()
            .any(|other| other.id != row.id)
        {
            return Ok(false);
        }
        self.upsert_media(key, row)?;
        Ok(true)
    }

    fn advance_sync(&mut self, key: ChatKey, last_message_id: i64) -> Result<()> {
        let status = self.sync.entry(key).or_default();
        status.last_message_id = status.last_message_id.max(last_message_id);
        status.message_count = self.messages.get(&key).map_or(0, HashMap::len);
        Ok(())
    }
}
