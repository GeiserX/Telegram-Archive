//! Real-time Telegram update listener.
//!
//! Handles new messages, edits, deletions, reactions and pin changes, writes
//! them through the same `store`/`capture` helpers as the scheduled backup and
//! publishes JSON events on an optional broadcast channel (the viewer's
//! websocket bus can subscribe to it).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::telegram::session::JsonSession;
use chrono::NaiveDateTime;
use grammers_client::Client;
use grammers_client::tl;
use grammers_client::update::Update;
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::config::AccountConfig;
use crate::config::Config;
use crate::db::{Bind, Database};
use crate::error::{Error, Result};
use crate::telegram::capture;
use crate::telegram::connection::{self, DownloadPool, TelegramConnection};
use crate::telegram::event_webhook::WebhookSender;
use crate::telegram::media;
use crate::telegram::notify::{self, NotificationType};
use crate::telegram::store;
use crate::util;

/// Heartbeat interval read by `status` / the viewer.
const HEARTBEAT_SECONDS: u64 = 30;

struct DeletionLimiter {
    threshold: usize,
    window: Duration,
    per_chat: HashMap<i64, VecDeque<Instant>>,
}

impl DeletionLimiter {
    fn new(threshold: i64, window_seconds: i64) -> Self {
        Self {
            threshold: threshold.max(1) as usize,
            window: Duration::from_secs(window_seconds.max(1) as u64),
            per_chat: HashMap::new(),
        }
    }

    fn allow(&mut self, chat_id: i64) -> bool {
        let now = Instant::now();
        let entries = self.per_chat.entry(chat_id).or_default();
        while entries
            .front()
            .map(|time| now.duration_since(*time) > self.window)
            .unwrap_or(false)
        {
            entries.pop_front();
        }
        if entries.len() >= self.threshold {
            return false;
        }
        entries.push_back(now);
        true
    }
}

struct ListenerRun {
    cfg: Config,
    db: Database,
    client: Client,
    downloads: DownloadPool,
    reconnector: connection::Reconnector,
    #[allow(dead_code)]
    session: Arc<JsonSession>,
    updates: Option<tokio::sync::mpsc::Receiver<grammers_session::updates::UpdatesLike>>,
    account_id: i64,
    tx: Option<broadcast::Sender<Value>>,
    tracked: HashSet<i64>,
    limiter: DeletionLimiter,
    pending_reactions: HashMap<(i64, i64), Vec<store::ReactionEntry>>,
    deletions_blocked: i64,
    last_update: Option<NaiveDateTime>,
    webhook: WebhookSender,
}

/// The archived row state an event webhook needs before an edit or deletion
/// changes it. `None` means the message was never archived.
struct WebhookPrior {
    text: Option<String>,
    sender_id: Option<i64>,
    sender_name: Option<String>,
    is_deleted: bool,
}

fn metadata_key(base: &str, account_id: i64) -> String {
    if account_id == 1 {
        base.to_string()
    } else {
        format!("{base}_account_{account_id}")
    }
}

fn session_file_path(account: &AccountConfig) -> std::path::PathBuf {
    connection::json_session_file(&account.session_path)
}

fn emit(tx: &Option<broadcast::Sender<Value>>, event: Value) {
    if let Some(tx) = tx {
        let _ = tx.send(event);
    }
}

fn date_text(value: Option<NaiveDateTime>) -> Option<String> {
    value.map(|date| util::format_naive(&date))
}

fn media_json(media: &store::MediaRow) -> Value {
    json!({
        "id": media.id,
        "message_id": media.message_id,
        "chat_id": media.chat_id,
        "type": media.kind,
        "file_path": media.file_path,
        "file_name": media.file_name,
        "file_size": media.file_size,
        "mime_type": media.mime_type,
        "width": media.width,
        "height": media.height,
        "duration": media.duration,
        "content_hash": media.content_hash,
        "downloaded": media.downloaded,
        "download_date": date_text(media.download_date),
        "skip_reason": media.skip_reason,
        "telegram_file_id": media.telegram_file_id,
    })
}

impl ListenerRun {
    /// The `message` object of a `new_message` notification, shaped like the API
    /// row plus the flat sender fields Python enriches it with. The viewer renders
    /// this immediately instead of waiting for its next poll.
    async fn ws_message_json(
        db: &Database,
        data: &store::MessageData,
        media: Option<&store::MediaRow>,
    ) -> Value {
        let sender = match data.sender_id {
            Some(sender_id) => db
                .fetch_one(
                    "SELECT first_name, last_name, username FROM users WHERE id = ? LIMIT 1",
                    &[Bind::I64(sender_id)],
                )
                .await
                .ok()
                .flatten(),
            None => None,
        };
        let sender_field = |key: &str| {
            sender
                .as_ref()
                .and_then(|row| row.get(key).cloned())
                .unwrap_or(Value::Null)
        };
        json!({
            "id": data.id,
            "chat_id": data.chat_id,
            "sender_id": data.sender_id,
            "sender_name": data.sender_name,
            "date": util::format_naive(&data.date),
            "text": data.text,
            "reply_to_msg_id": data.reply_to_msg_id,
            "reply_to_top_id": data.reply_to_top_id,
            "reply_to_text": data.reply_to_text,
            "forward_from_id": data.forward_from_id,
            "edit_date": date_text(data.edit_date),
            "edit_hide": data.edit_hide,
            "raw_data": data.raw_data,
            "is_outgoing": if data.is_outgoing { 1 } else { 0 },
            "is_pinned": if data.is_pinned { 1 } else { 0 },
            "version_source": "listener",
            "first_name": sender_field("first_name"),
            "last_name": sender_field("last_name"),
            "username": sender_field("username"),
            "media": media.map(media_json).unwrap_or(Value::Null),
        })
    }

    async fn load_tracked_chats(&mut self) {
        match store::get_tracked_chat_ids(&self.db, self.account_id).await {
            Ok(ids) => {
                self.tracked = ids.into_iter().collect();
                tracing::info!(
                    "Tracking {} chats for real-time updates",
                    self.tracked.len()
                );
            }
            Err(error) => {
                tracing::warn!(
                    "Could not load tracked chats: {error}; live capture stays disabled"
                );
            }
        }
    }

    fn should_process(&self, chat_id: i64, peer: Option<&grammers_client::peer::Peer>) -> bool {
        if self.cfg.whitelist_mode {
            return self.cfg.chat_ids.contains(&chat_id);
        }
        if self.tracked.contains(&chat_id) {
            return true;
        }
        if let Some(peer) = peer {
            let chat = capture::chat_data_from_peer(peer, None);
            return store::should_backup_chat(&self.cfg, &chat);
        }
        self.cfg.global_include_ids.contains(&chat_id)
            || self.cfg.private_include_ids.contains(&chat_id)
            || self.cfg.groups_include_ids.contains(&chat_id)
            || self.cfg.channels_include_ids.contains(&chat_id)
    }

    async fn ensure_chat(
        &mut self,
        message: &grammers_client::message::Message,
        chat_id: i64,
    ) -> Result<()> {
        if let Some(peer) = message.peer() {
            let chat = capture::chat_data_from_peer(peer, None);
            store::upsert_chat(&self.db, self.account_id, &chat).await?;
            self.tracked.insert(chat_id);
            return Ok(());
        }
        if let Ok(Some(reference)) = message.peer_ref().await {
            match self.client.resolve_peer(reference).await {
                Ok(peer) => {
                    let chat = capture::chat_data_from_peer(&peer, None);
                    store::upsert_chat(&self.db, self.account_id, &chat).await?;
                    self.tracked.insert(chat_id);
                }
                Err(error) => tracing::debug!("Could not resolve an unknown chat peer: {error}"),
            }
        }
        Ok(())
    }

    async fn store_new_message(
        &mut self,
        message: &grammers_client::message::Message,
        backfill: bool,
    ) -> bool {
        let chat_id = match message.peer_id().bot_api_dialog_id() {
            Some(id) => id,
            None => return false,
        };
        let topic = topic_id(message);
        if store::should_skip_topic(&self.cfg, chat_id, topic) {
            return false;
        }
        if !self.should_process(chat_id, message.peer()) {
            return false;
        }
        if !self.cfg.listen_new_messages && !backfill {
            return false;
        }
        if message.action().is_some() && !self.cfg.listen_chat_actions {
            return false;
        }

        if let Err(error) = self.ensure_chat(message, chat_id).await {
            tracing::warn!("Could not store chat metadata: {error}");
            return false;
        }

        let download = self.cfg.listen_new_messages_media
            && capture::should_download_media_for_chat(&self.cfg, chat_id);
        let processed = match capture::process_message(
            &self.downloads,
            &self.cfg,
            &self.db,
            self.account_id,
            message,
            chat_id,
            download,
        )
        .await
        {
            Ok(processed) => processed,
            Err(error) => {
                tracing::warn!("Could not process a live message: {error}");
                return false;
            }
        };

        if let Err(error) = store::upsert_message(&self.db, self.account_id, &processed.data).await
        {
            tracing::warn!("Could not write a live message: {error}");
            return false;
        }
        if let Some(media) = processed.media.as_ref() {
            if let Err(error) = store::upsert_media(&self.db, self.account_id, media).await {
                tracing::warn!("Could not write live media metadata: {error}");
            }
        }
        if self.cfg.listen_reactions {
            if let Some(reactions) = processed.reactions.as_ref() {
                let _ = store::reconcile_reactions(
                    &self.db,
                    self.account_id,
                    chat_id,
                    processed.data.id,
                    reactions,
                    "listener",
                )
                .await;
            }
        }

        if !backfill {
            let message =
                Self::ws_message_json(&self.db, &processed.data, processed.media.as_ref()).await;
            let frame = json!({
                "type": "new_message",
                "account_id": self.account_id,
                "chat_id": chat_id,
                "message_id": processed.data.id,
                "date": date_text(Some(processed.data.date)),
                "text": processed.data.text,
                "sender_id": processed.data.sender_id,
                "sender_name": processed.data.sender_name,
                "is_outgoing": processed.data.is_outgoing,
                "is_pinned": processed.data.is_pinned,
                "raw_data": processed.data.raw_data,
                "media": processed.media.as_ref().map(media_json),
            });
            emit(&self.tx, frame);

            notify::notify(
                &self.db,
                NotificationType::NewMessage,
                chat_id,
                json!({"message": message}),
                Some(self.account_id),
            )
            .await;
        }
        true
    }

    /// Archive-sourced chat title for webhook contexts. Private chats compose
    /// `First Last (@username)`; a missing chat renders blank.
    async fn webhook_chat_title(&self, chat_id: i64) -> String {
        let row = self
            .db
            .fetch_one(
                "SELECT title, first_name, last_name, username FROM chats
                 WHERE account_id = ? AND id = ? LIMIT 1",
                &[Bind::I64(self.account_id), Bind::I64(chat_id)],
            )
            .await
            .ok()
            .flatten();
        let Some(row) = row else {
            return String::new();
        };
        let field = |key: &str| {
            row.get(key)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        let title = field("title");
        if !title.is_empty() {
            return title;
        }
        let first = field("first_name");
        let last = field("last_name");
        let name = [first, last]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let username = field("username");
        if username.is_empty() {
            name
        } else if name.is_empty() {
            username
        } else {
            format!("{name} (@{username})")
        }
    }

    /// Snapshot the archived row before an edit or deletion changes it.
    async fn webhook_prior(&self, chat_id: i64, message_id: i64) -> Option<WebhookPrior> {
        let row = self
            .db
            .fetch_one(
                "SELECT text, sender_id, sender_name, is_deleted FROM messages
                 WHERE account_id = ? AND chat_id = ? AND id = ? LIMIT 1",
                &[
                    Bind::I64(self.account_id),
                    Bind::I64(chat_id),
                    Bind::I64(message_id),
                ],
            )
            .await
            .ok()
            .flatten()?;
        Some(WebhookPrior {
            text: row.get("text").and_then(Value::as_str).map(str::to_string),
            sender_id: row.get("sender_id").and_then(Value::as_i64),
            sender_name: row
                .get("sender_name")
                .and_then(Value::as_str)
                .map(str::to_string),
            is_deleted: matches!(
                row.get("is_deleted").and_then(Value::as_i64),
                Some(flag) if flag != 0
            ),
        })
    }

    /// The archived media type of one message, if any.
    async fn webhook_archived_media_type(&self, chat_id: i64, message_id: i64) -> Option<String> {
        self.db
            .fetch_one(
                "SELECT type FROM media
                 WHERE account_id = ? AND chat_id = ? AND message_id = ?
                 ORDER BY id LIMIT 1",
                &[
                    Bind::I64(self.account_id),
                    Bind::I64(chat_id),
                    Bind::I64(message_id),
                ],
            )
            .await
            .ok()
            .flatten()
            .and_then(|row| row.get("type").and_then(Value::as_str).map(str::to_string))
    }

    /// Build the common context and hand off to the sender. Never raises into
    /// a handler and never logs ids, titles or message content.
    async fn fire_event_webhook(
        &self,
        event: &str,
        chat_id: i64,
        mut fields: HashMap<String, String>,
    ) {
        if !self.webhook.wants(event, chat_id) {
            return;
        }
        fields.insert("event".to_string(), event.to_string());
        fields.insert("chat_id".to_string(), chat_id.to_string());
        fields.insert("account_id".to_string(), self.account_id.to_string());
        fields.insert(
            "chat_title".to_string(),
            self.webhook_chat_title(chat_id).await,
        );
        self.webhook.fire(event, &fields);
    }

    async fn handle_edit(&mut self, message: &grammers_client::message::Message) {
        let chat_id = match message.peer_id().bot_api_dialog_id() {
            Some(id) => id,
            None => return,
        };
        if !self.should_process(chat_id, message.peer()) {
            return;
        }
        if store::should_skip_topic(&self.cfg, chat_id, topic_id(message)) {
            return;
        }
        if !self.cfg.listen_edits {
            return;
        }

        let data = capture::extract_message(message, chat_id);
        // Snapshot the superseded row (old text and sender) before apply_edit
        // rewrites it, only when the webhook actually wants this event.
        let webhook_wanted = self.webhook.wants("message_edited", chat_id);
        let prior = if webhook_wanted {
            self.webhook_prior(chat_id, data.id).await
        } else {
            None
        };
        let media_type = if webhook_wanted {
            message
                .media()
                .and_then(|media| media::describe(&media))
                .map(|info| info.kind)
        } else {
            None
        };
        match store::apply_edit(
            &self.db,
            self.account_id,
            chat_id,
            data.id,
            data.text.clone(),
            data.edit_date,
            data.edit_hide,
            data.raw_data.clone(),
            "listener",
        )
        .await
        {
            Ok(outcome) if outcome == store::EDIT_APPLIED => {
                let entities = data
                    .raw_data
                    .get("entities")
                    .cloned()
                    .unwrap_or(Value::Null);
                let frame = json!({
                    "type": "edit",
                    "account_id": self.account_id,
                    "chat_id": chat_id,
                    "message_id": data.id,
                    "new_text": data.text,
                    "edit_date": date_text(data.edit_date),
                    "edit_hide": data.edit_hide,
                    "entities": entities.clone(),
                });
                emit(&self.tx, frame);
                notify::notify(
                    &self.db,
                    NotificationType::Edit,
                    chat_id,
                    json!({
                        "chat_id": chat_id,
                        "message_id": data.id,
                        "new_text": data.text,
                        "edit_date": date_text(data.edit_date),
                        "edit_hide": data.edit_hide,
                        "entities": entities,
                    }),
                    Some(self.account_id),
                )
                .await;

                if webhook_wanted {
                    let mut fields = HashMap::new();
                    fields.insert("message_id".to_string(), data.id.to_string());
                    fields.insert(
                        "sender_id".to_string(),
                        prior
                            .as_ref()
                            .and_then(|prior| prior.sender_id)
                            .or(data.sender_id)
                            .map(|id| id.to_string())
                            .unwrap_or_default(),
                    );
                    fields.insert(
                        "sender_name".to_string(),
                        prior
                            .as_ref()
                            .and_then(|prior| prior.sender_name.clone())
                            .unwrap_or_default(),
                    );
                    fields.insert(
                        "date".to_string(),
                        data.edit_date
                            .map(|date| util::format_naive(&date))
                            .unwrap_or_default(),
                    );
                    let new_text = data.text.clone().unwrap_or_default();
                    fields.insert("text".to_string(), new_text.clone());
                    fields.insert("new_text".to_string(), new_text);
                    fields.insert(
                        "old_text".to_string(),
                        prior
                            .as_ref()
                            .and_then(|prior| prior.text.clone())
                            .unwrap_or_default(),
                    );
                    fields.insert("media_type".to_string(), media_type.unwrap_or_default());
                    self.fire_event_webhook("message_edited", chat_id, fields)
                        .await;
                }
            }
            Ok(outcome) if outcome == store::EDIT_NOT_FOUND => {
                // The archive had not reached this message yet. Store the
                // current state quietly instead of losing the newest text.
                if self.cfg.listen_new_messages {
                    let _ = self.store_new_message(message, true).await;
                }
            }
            Ok(_) => {}
            Err(error) => tracing::warn!("Could not apply a live edit: {error}"),
        }
    }

    async fn apply_deletion(&mut self, chat_id: i64, message_id: i64) {
        if !self.limiter.allow(chat_id) {
            self.deletions_blocked += 1;
            tracing::warn!("Mass-deletion guard blocked a deletion");
            return;
        }
        // Snapshot before the row is tombstoned or destroyed: the webhook
        // carries the deleted text, sender and media type in both modes.
        let webhook_wanted = self.webhook.wants("message_deleted", chat_id);
        let prior = if webhook_wanted {
            self.webhook_prior(chat_id, message_id).await
        } else {
            None
        };
        let media_type = if webhook_wanted {
            self.webhook_archived_media_type(chat_id, message_id).await
        } else {
            None
        };
        let observed_at = util::now_naive();

        let mut data = json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "deletion_mode": self.cfg.deletion_mode,
        });
        let applied;
        let event_date;
        if self.cfg.deletion_mode == "hard" {
            applied = store::delete_message_cascade(&self.db, self.account_id, chat_id, message_id)
                .await
                .unwrap_or(false);
            // Telegram delete events carry no timestamp; observation time it is.
            event_date = util::format_naive(&observed_at);
        } else {
            applied = store::mark_message_deleted(&self.db, self.account_id, chat_id, message_id)
                .await
                .unwrap_or(false);
            let deleted_at = self
                .db
                .fetch_one(
                    "SELECT deleted_at FROM messages
                     WHERE account_id = ? AND chat_id = ? AND id = ? LIMIT 1",
                    &[
                        Bind::I64(self.account_id),
                        Bind::I64(chat_id),
                        Bind::I64(message_id),
                    ],
                )
                .await
                .ok()
                .flatten()
                .and_then(|row| {
                    row.get("deleted_at")
                        .and_then(Value::as_str)
                        .and_then(util::parse_naive)
                });
            event_date = deleted_at
                .map(|deleted_at| util::format_naive(&deleted_at))
                .unwrap_or_default();
            data["deleted_at"] = deleted_at
                .map(|deleted_at| json!(util::format_naive(&deleted_at)))
                .unwrap_or(Value::Null);
        }
        let frame = json!({
            "type": "delete",
            "account_id": self.account_id,
            "chat_id": chat_id,
            "message_id": message_id,
            "deletion_mode": self.cfg.deletion_mode,
        });
        emit(&self.tx, frame);
        notify::notify(
            &self.db,
            NotificationType::Delete,
            chat_id,
            data,
            Some(self.account_id),
        )
        .await;

        // Post-commit, exactly once per archived message: a missing row was
        // never archived and an already-tombstoned row was already announced.
        if let Some(prior) = prior {
            if applied && !prior.is_deleted {
                let mut fields = HashMap::new();
                fields.insert("message_id".to_string(), message_id.to_string());
                fields.insert(
                    "sender_id".to_string(),
                    prior.sender_id.map(|id| id.to_string()).unwrap_or_default(),
                );
                fields.insert(
                    "sender_name".to_string(),
                    prior.sender_name.unwrap_or_default(),
                );
                fields.insert("date".to_string(), event_date);
                fields.insert("text".to_string(), prior.text.unwrap_or_default());
                fields.insert("media_type".to_string(), media_type.unwrap_or_default());
                self.fire_event_webhook("message_deleted", chat_id, fields)
                    .await;
            }
        }
    }

    async fn handle_deletion(&mut self, deletion: &grammers_client::update::MessageDeletion) {
        if !self.cfg.listen_deletions {
            return;
        }
        let channel_chat = deletion.channel_id().map(|id| -(1_000_000_000_000i64 + id));
        for message_id in deletion.messages() {
            let message_id = *message_id as i64;
            let chat_id = match channel_chat {
                Some(chat) => chat,
                None => match store::resolve_message_chat_id(&self.db, self.account_id, message_id)
                    .await
                {
                    Ok(Some(chat)) => chat,
                    _ => {
                        tracing::debug!("Peerless deletion skipped (not found or ambiguous)");
                        continue;
                    }
                },
            };
            if !self.should_process(chat_id, None) {
                continue;
            }
            self.apply_deletion(chat_id, message_id).await;
        }
    }

    async fn handle_raw_update(&mut self, update: &tl::enums::Update) {
        match update {
            tl::enums::Update::MessageReactions(value) => {
                if !self.cfg.listen_reactions {
                    return;
                }
                let chat_id =
                    match connection::marked_id(grammers_session::types::PeerId::from(&value.peer))
                    {
                        Some(id) => id,
                        None => return,
                    };
                if !self.should_process(chat_id, None) {
                    return;
                }
                if store::should_skip_topic(
                    &self.cfg,
                    chat_id,
                    value.top_msg_id.map(|id| id as i64),
                ) {
                    return;
                }
                if let Some(observed) = capture::extract_reactions_object(&value.reactions) {
                    self.pending_reactions
                        .insert((chat_id, value.msg_id as i64), observed);
                }
            }
            tl::enums::Update::PinnedMessages(value) => {
                let Some(chat_id) =
                    connection::marked_id(grammers_session::types::PeerId::from(&value.peer))
                else {
                    return;
                };
                if !self.should_process(chat_id, None) {
                    return;
                }
                for id in &value.messages {
                    let _ = store::update_message_pinned(
                        &self.db,
                        self.account_id,
                        chat_id,
                        *id as i64,
                        value.pinned,
                    )
                    .await;
                }
                emit(
                    &self.tx,
                    json!({
                        "type": "pin",
                        "account_id": self.account_id,
                        "chat_id": chat_id,
                        "message_ids": value.messages.clone(),
                        "pinned": value.pinned,
                    }),
                );
                notify::notify(
                    &self.db,
                    NotificationType::Pin,
                    chat_id,
                    json!({
                        "chat_id": chat_id,
                        "message_ids": value.messages.iter().map(|id| *id as i64).collect::<Vec<_>>(),
                        "pinned": value.pinned,
                    }),
                    Some(self.account_id),
                )
                .await;
            }
            tl::enums::Update::PinnedChannelMessages(value) => {
                let chat_id = -(1_000_000_000_000i64 + value.channel_id);
                if !self.should_process(chat_id, None) {
                    return;
                }
                for id in &value.messages {
                    let _ = store::update_message_pinned(
                        &self.db,
                        self.account_id,
                        chat_id,
                        *id as i64,
                        value.pinned,
                    )
                    .await;
                }
                emit(
                    &self.tx,
                    json!({
                        "type": "pin",
                        "account_id": self.account_id,
                        "chat_id": chat_id,
                        "message_ids": value.messages.clone(),
                        "pinned": value.pinned,
                    }),
                );
                notify::notify(
                    &self.db,
                    NotificationType::Pin,
                    chat_id,
                    json!({
                        "chat_id": chat_id,
                        "message_ids": value.messages.iter().map(|id| *id as i64).collect::<Vec<_>>(),
                        "pinned": value.pinned,
                    }),
                    Some(self.account_id),
                )
                .await;
            }
            _ => {}
        }
    }

    async fn flush_reactions(&mut self) {
        if self.pending_reactions.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_reactions);
        for ((chat_id, message_id), observed) in pending {
            match store::reconcile_reactions(
                &self.db,
                self.account_id,
                chat_id,
                message_id,
                &observed,
                "listener",
            )
            .await
            {
                Ok(true) => {
                    let reactions = observed
                        .iter()
                        .map(|entry| {
                            json!({
                                "emoji": entry.emoji,
                                "count": entry.count,
                            })
                        })
                        .collect::<Vec<_>>();
                    emit(
                        &self.tx,
                        json!({
                            "type": "reaction",
                            "account_id": self.account_id,
                            "chat_id": chat_id,
                            "message_id": message_id,
                            "reactions": reactions.clone(),
                        }),
                    );
                    notify::notify(
                        &self.db,
                        NotificationType::Reaction,
                        chat_id,
                        json!({
                            "chat_id": chat_id,
                            "message_id": message_id,
                            "reactions": reactions,
                        }),
                        Some(self.account_id),
                    )
                    .await;
                }
                Ok(false) => {}
                Err(error) => tracing::warn!("Could not reconcile live reactions: {error}"),
            }
        }
    }

    async fn write_state(&self, heartbeat: bool) -> Result<()> {
        let key = metadata_key("listener_last_update", self.account_id);
        if let Some(last) = self.last_update {
            let _ = store::set_metadata(&self.db, &key, &util::format_naive(&last)).await;
        }
        let _ = store::set_metadata(
            &self.db,
            &metadata_key("listener_deletions_blocked", self.account_id),
            &self.deletions_blocked.to_string(),
        )
        .await;
        if heartbeat {
            let _ = store::set_metadata(
                &self.db,
                &metadata_key("listener_heartbeat", self.account_id),
                &util::format_naive(&util::now_naive()),
            )
            .await;
        }
        Ok(())
    }

    async fn run(mut self) -> Result<()> {
        self.load_tracked_chats().await;
        let _ = store::set_metadata(
            &self.db,
            &metadata_key("listener_active_since", self.account_id),
            &util::format_naive(&util::now_naive()),
        )
        .await;

        // Take the receiver before the immutable borrow of self.client.
        let receiver = self.take_updates_receiver()?;
        let updates = self
            .client
            .stream_updates(
                receiver,
                grammers_client::sender::UpdatesConfiguration { catch_up: true },
            )
            .await
            .map_err(|error| Error::Telegram(format!("starting the update stream: {error}")))?;
        let mut updates = updates;
        let reconnector = self.reconnector.clone();

        let debounce = Duration::from_secs_f64(self.cfg.reaction_debounce_seconds.max(0.1));
        let mut reaction_tick = tokio::time::interval(debounce);
        let mut heartbeat_tick = tokio::time::interval(Duration::from_secs(HEARTBEAT_SECONDS));

        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => break,
                _ = heartbeat_tick.tick() => {
                    let _ = self.write_state(true).await;
                }
                _ = reaction_tick.tick() => {
                    self.flush_reactions().await;
                }
                next = connection::next_update_with_retry(&mut updates, Some(&reconnector)) => {
                    match next {
                        Ok(Update::NewMessage(message)) => {
                            self.last_update = Some(util::now_naive());
                            self.store_new_message(&message, false).await;
                        }
                        Ok(Update::MessageEdited(message)) => {
                            self.last_update = Some(util::now_naive());
                            self.handle_edit(&message).await;
                        }
                        Ok(Update::MessageDeleted(deletion)) => {
                            self.last_update = Some(util::now_naive());
                            self.handle_deletion(&deletion).await;
                        }
                        Ok(Update::Raw(raw)) => {
                            self.last_update = Some(util::now_naive());
                            self.handle_raw_update(&raw.raw).await;
                        }
                        Ok(_) => {}
                        Err(error) => {
                            tracing::warn!("Update stream ended: {error}");
                            break;
                        }
                    }
                }
            }
        }

        let _ = updates.sync_update_state().await;
        self.flush_reactions().await;
        let _ = self.write_state(false).await;
        let _ = store::set_metadata(
            &self.db,
            &metadata_key("listener_active_since", self.account_id),
            "",
        )
        .await;
        Ok(())
    }

    fn take_updates_receiver(
        &mut self,
    ) -> Result<tokio::sync::mpsc::Receiver<grammers_session::updates::UpdatesLike>> {
        self.updates.take().ok_or_else(|| {
            Error::Other(anyhow::anyhow!(
                "the sender pool did not provide an update receiver"
            ))
        })
    }
}

fn topic_id(message: &grammers_client::message::Message) -> Option<i64> {
    if let Some(tl::enums::MessageReplyHeader::Header(header)) = message.reply_header() {
        if header.forum_topic {
            return header
                .reply_to_top_id
                .or(header.reply_to_msg_id)
                .map(|value| value as i64);
        }
    }
    match message.action() {
        Some(tl::enums::MessageAction::TopicCreate(_)) => Some(message.id() as i64),
        _ => None,
    }
}

/// Run the listener for one account until the task is aborted or Ctrl+C.
async fn run_account(
    cfg: Config,
    account: AccountConfig,
    tx: Option<broadcast::Sender<Value>>,
) -> Result<()> {
    let connection = TelegramConnection::open(&cfg, &account, true).await?;
    run_with_connection(cfg, account, connection, tx).await
}

/// Run the listener on a caller-provided connection. This is the shared-client
/// entry point a scheduler can use when it already owns one session per account.
pub async fn run_with_connection(
    cfg: Config,
    account: AccountConfig,
    mut connection: TelegramConnection,
    tx: Option<broadcast::Sender<Value>>,
) -> Result<()> {
    if !connection.is_authorized().await? {
        connection.close().await;
        return Err(Error::Telegram(
            "session is not authorized; run `telegram-archive auth` first".into(),
        ));
    }
    let client = connection.client.clone();
    let reconnector = connection.reconnector();
    let session = Arc::clone(&connection.session);
    let downloads = connection.download_pool(&cfg)?;
    let updates = connection
        .updates
        .take()
        .ok_or_else(|| Error::Other(anyhow::anyhow!("sender pool returned no update receiver")))?;

    let me = client
        .get_me()
        .await
        .map_err(|error| Error::Telegram(format!("reading the logged-in user: {error}")))?;
    let owner_id = me.id().bare_id_unchecked();
    let db = Database::connect().await?;
    db.init_schema().await?;
    let account_id = store::ensure_account(&db, owner_id, account.index, &account.label).await?;

    let run = ListenerRun {
        cfg: cfg.clone(),
        db,
        client,
        downloads,
        reconnector,
        session,
        updates: Some(updates),
        account_id,
        tx,
        tracked: HashSet::new(),
        limiter: DeletionLimiter::new(
            cfg.mass_operation_threshold,
            cfg.mass_operation_window_seconds,
        ),
        pending_reactions: HashMap::new(),
        deletions_blocked: 0,
        last_update: None,
        webhook: WebhookSender::from_config(&cfg),
    };

    tracing::info!(
        "Real-time listener started for account {} (session {})",
        account.index,
        session_file_path(&account).display()
    );
    crate::telegram::media::reset_media_capacity_guard();
    let result = run.run().await;
    connection.close().await;
    result
}

/// Start one listener per configured account. The future completes on Ctrl+C,
/// when every listener stops, or when the first listener reports an error.
pub async fn run_with_broadcast(cfg: Config, tx: Option<broadcast::Sender<Value>>) -> Result<()> {
    if !cfg.enable_listener {
        tracing::info!("ENABLE_LISTENER is false; real-time listener not started");
        return Ok(());
    }
    let accounts = cfg.active_accounts().to_vec();
    if accounts.is_empty() {
        return Err(Error::Config("no Telegram accounts are configured".into()));
    }

    let mut tasks = tokio::task::JoinSet::new();
    for account in accounts {
        let account_cfg = cfg.clone();
        let account_tx = tx.clone();
        tasks.spawn(async move { run_account(account_cfg, account, account_tx).await });
    }

    let mut first_error: Option<Error> = None;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("Listener stopped by Ctrl+C");
                tasks.abort_all();
                break;
            }
            next = tasks.join_next() => {
                match next {
                    Some(Ok(Ok(()))) => {
                        if tasks.is_empty() {
                            break;
                        }
                    }
                    Some(Ok(Err(error))) => {
                        tracing::error!("Listener stopped: {error}");
                        first_error = Some(error);
                        tasks.abort_all();
                        break;
                    }
                    Some(Err(error)) if error.is_panic() => {
                        tracing::error!("Listener task panicked");
                        first_error = Some(Error::Other(anyhow::anyhow!("listener task panicked")));
                        tasks.abort_all();
                        break;
                    }
                    Some(Err(_)) => {}
                    None => break,
                }
            }
        }
    }

    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Standalone listener with no websocket broadcast fan-out.
pub async fn run(cfg: Config) -> Result<()> {
    run_with_broadcast(cfg, None).await
}

/// Run one account's listener; useful to a scheduler that owns the accounts.
pub async fn run_account_with_broadcast(
    cfg: Config,
    account: AccountConfig,
    tx: Option<broadcast::Sender<Value>>,
) -> Result<()> {
    run_account(cfg, account, tx).await
}
