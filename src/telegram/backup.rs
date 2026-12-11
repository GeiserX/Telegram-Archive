//! Scheduled backup: dialog sweep, incremental message storage, media,
//! reactions, pins, topics, folders, sync status and maintenance commands.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::telegram::session::JsonSession;
use chrono::NaiveDateTime;
use grammers_client::Client;
use grammers_client::peer::Peer;
use grammers_client::tl;
use grammers_session::Session;
use grammers_session::types::PeerId;
use serde_json::{Map, Value, json};

use crate::config::{Config, FolderIncludeChatIds, FolderIncludeRequests, FolderPeers};
use crate::db::{Bind, Database};
use crate::error::{Error, Result};
use crate::media_requests::{self, MediaDownloadRequest};
use crate::telegram::capture;
use crate::telegram::connection::{self, TelegramConnection};
use crate::telegram::media;
use crate::telegram::store::{self, ChatData, ForumTopicRow, MessageData};
use crate::util;

#[derive(Debug, Clone)]
struct ChatInfo {
    peer: Peer,
    is_archived: Option<bool>,
    chat: ChatData,
    last_date: Option<NaiveDateTime>,
}

/// Why the in-memory batch was committed before `BATCH_SIZE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchFlushReason {
    /// The configured message count was reached.
    Full,
    /// The next message belongs to a different album.
    AlbumBoundary,
    /// `CHECKPOINT_MAX_SECONDS` elapsed with a partial batch.
    Elapsed,
    /// `CHECKPOINT_MAX_MEDIA_MB` of completed media accumulated.
    MediaBytes,
    /// The current message's media stayed pending (capacity or retryable
    /// failure), so the cursor is held behind it.
    MediaPending,
}

impl BatchFlushReason {
    fn is_partial(self) -> bool {
        !matches!(self, Self::Full)
    }
}

/// Decide whether to commit a partial batch for visibility.
///
/// A full batch keeps its existing `CHECKPOINT_INTERVAL` behavior; a partial
/// flush is a deliberate progress checkpoint and is written immediately.
fn batch_flush_reason(
    processed: usize,
    batch_size: usize,
    elapsed: Duration,
    media_bytes: i64,
    max_seconds: i64,
    max_media_mb: i64,
) -> Option<BatchFlushReason> {
    if processed == 0 {
        return None;
    }
    if processed >= batch_size {
        return Some(BatchFlushReason::Full);
    }
    if max_seconds > 0 && elapsed >= Duration::from_secs(max_seconds as u64) {
        return Some(BatchFlushReason::Elapsed);
    }
    if max_media_mb > 0 {
        let limit = i128::from(max_media_mb) * 1024 * 1024;
        if i128::from(media_bytes.max(0)) >= limit {
            return Some(BatchFlushReason::MediaBytes);
        }
    }
    None
}

/// True when the next message starts a different album than the buffered one.
///
/// A `None` previous group is not a boundary (single messages and the first
/// album both just accumulate); a `Some` previous group followed by any
/// different group (including `None`) closes the previous album.
fn album_boundary(previous: Option<i64>, current: Option<i64>, buffered: usize) -> bool {
    buffered > 0 && previous.is_some() && previous != current
}

/// Completed media bytes of one processed message.
fn processed_media_bytes(entry: &capture::ProcessedMessage) -> i64 {
    entry
        .media
        .as_ref()
        .filter(|media| media.downloaded && media.freshly_downloaded)
        .and_then(|media| media.file_size)
        .unwrap_or(0)
        .max(0)
}

/// Completed media bytes in one batch, used by the byte-based flush threshold.
fn batch_media_bytes(batch: &[capture::ProcessedMessage]) -> i64 {
    batch.iter().fold(0i64, |total, entry| {
        total.saturating_add(processed_media_bytes(entry))
    })
}

/// Per-account backup state for one run.
struct BackupRun {
    cfg: Config,
    db: Database,
    client: Client,
    downloads: connection::DownloadPool,
    session: Arc<JsonSession>,
    reconnector: connection::Reconnector,
    account_id: i64,
    owner_id: i64,
}

fn naive_from_epoch(seconds: i64) -> Option<NaiveDateTime> {
    connection::naive_from_parts(seconds, 0)
}

fn message_date(message: &grammers_client::message::Message) -> Option<NaiveDateTime> {
    let stamp = message.date();
    connection::naive_from_parts(stamp.as_second(), stamp.subsec_nanosecond())
}

fn edit_date(message: &grammers_client::message::Message) -> Option<NaiveDateTime> {
    let stamp = message.edit_date()?;
    connection::naive_from_parts(stamp.as_second(), stamp.subsec_nanosecond())
}

fn raw_dialog_peer(dialog: &tl::enums::Dialog) -> Option<tl::enums::Peer> {
    match dialog {
        tl::enums::Dialog::Dialog(value) => Some(value.peer.clone()),
        tl::enums::Dialog::Folder(value) => Some(value.peer.clone()),
        tl::enums::Dialog::Community(_) => None,
    }
}

fn raw_dialog_top_message(dialog: &tl::enums::Dialog) -> Option<i32> {
    match dialog {
        tl::enums::Dialog::Dialog(value) => Some(value.top_message),
        tl::enums::Dialog::Folder(value) => Some(value.top_message),
        tl::enums::Dialog::Community(_) => None,
    }
}

fn text_with_entities(value: &tl::enums::TextWithEntities) -> String {
    match value {
        tl::enums::TextWithEntities::Entities(text) => text.text.clone(),
    }
}

fn input_peer_marked(peer: &tl::enums::InputPeer, own_id: i64) -> Option<i64> {
    match peer {
        tl::enums::InputPeer::Empty => None,
        tl::enums::InputPeer::PeerSelf => Some(own_id),
        tl::enums::InputPeer::User(value) => Some(value.user_id),
        tl::enums::InputPeer::Chat(value) => Some(-value.chat_id),
        tl::enums::InputPeer::Channel(value) => Some(-(1_000_000_000_000i64 + value.channel_id)),
        tl::enums::InputPeer::UserFromMessage(value) => Some(value.user_id),
        tl::enums::InputPeer::ChannelFromMessage(value) => {
            Some(-(1_000_000_000_000i64 + value.channel_id))
        }
    }
}

fn messages_of(result: &tl::enums::messages::Messages) -> &[tl::enums::Message] {
    match result {
        tl::enums::messages::Messages::Messages(value) => &value.messages,
        tl::enums::messages::Messages::Slice(value) => &value.messages,
        tl::enums::messages::Messages::ChannelMessages(value) => &value.messages,
        tl::enums::messages::Messages::NotModified(_) => &[],
    }
}

fn forum_topics_of(result: &tl::enums::messages::ForumTopics) -> &[tl::enums::ForumTopic] {
    match result {
        tl::enums::messages::ForumTopics::Topics(value) => &value.topics,
    }
}

impl BackupRun {
    async fn list_raw_dialogs(
        &self,
        folder_id: Option<i32>,
        is_archived: bool,
    ) -> Result<Vec<ChatInfo>> {
        let mut out = Vec::new();
        let mut offset_id = 0i32;
        let mut offset_date = 0i32;
        let mut offset_peer = tl::enums::InputPeer::Empty;
        let mut last_offset: Option<(i32, String)> = None;

        loop {
            let request = tl::functions::messages::GetDialogs {
                exclude_pinned: false,
                folder_id,
                offset_date,
                offset_id,
                offset_peer: offset_peer.clone(),
                limit: 100,
                hash: 0,
            };
            let result =
                connection::invoke_with_flood_retry(&self.client, Some(&self.reconnector), request)
                    .await?;
            let (dialogs, chats, users) = match result {
                tl::enums::messages::Dialogs::Dialogs(value) => {
                    (value.dialogs, value.chats, value.users)
                }
                tl::enums::messages::Dialogs::Slice(value) => {
                    (value.dialogs, value.chats, value.users)
                }
                tl::enums::messages::Dialogs::NotModified(_) => break,
            };
            let returned = dialogs.len();

            let mut peers: HashMap<i64, Peer> = HashMap::new();
            for user in users {
                let peer = Peer::User(grammers_client::peer::User::from_raw(&self.client, user));
                if let Some(id) = connection::marked_id(peer.id()) {
                    let _ = connection::cache_peer(&self.session, &peer).await;
                    peers.insert(id, peer);
                }
            }
            for chat in chats {
                let peer = Peer::from_raw(&self.client, chat);
                if let Some(id) = connection::marked_id(peer.id()) {
                    let _ = connection::cache_peer(&self.session, &peer).await;
                    peers.insert(id, peer);
                }
            }

            for dialog in &dialogs {
                if let tl::enums::Dialog::Dialog(raw) = dialog {
                    if let tl::enums::Peer::Channel(channel) = &raw.peer {
                        if let Some(pts) = raw.pts {
                            let _ = self
                                .session
                                .set_update_state(grammers_session::types::UpdateState::Channel {
                                    id: channel.channel_id,
                                    pts,
                                })
                                .await;
                        }
                    }
                }
                let Some(raw_peer) = raw_dialog_peer(dialog) else {
                    continue;
                };
                let peer_id = PeerId::from(&raw_peer);
                let Some(marked) = connection::marked_id(peer_id) else {
                    continue;
                };
                let Some(peer) = peers.get(&marked).cloned() else {
                    continue;
                };
                let chat = capture::chat_data_from_peer(&peer, Some(is_archived));
                out.push(ChatInfo {
                    peer,
                    is_archived: Some(is_archived),
                    chat,
                    last_date: None,
                });
            }

            if returned < 100 {
                break;
            }

            // Advance from the last dialog the server returned.
            let Some(last) = dialogs.last() else { break };
            let Some(last_peer) = raw_dialog_peer(last) else {
                break;
            };
            let last_id = PeerId::from(&last_peer);
            let reference = match self.session.peer_ref(last_id).await {
                Ok(Some(reference)) => reference,
                _ => last_id.to_ambient_ref(),
            };
            let new_peer: tl::enums::InputPeer = reference.into();
            let new_id = raw_dialog_top_message(last).unwrap_or(0);
            let marker = format!("{new_id}:{:?}", connection::marked_id(last_id));
            if last_offset.as_ref() == Some(&(new_id, marker.clone())) {
                break;
            }
            last_offset = Some((new_id, marker));
            offset_id = new_id;
            offset_date = 0;
            offset_peer = new_peer;
        }

        Ok(out)
    }

    async fn list_regular_dialogs(&self) -> Result<Vec<ChatInfo>> {
        self.list_raw_dialogs(Some(0), false).await
    }

    async fn list_archived_dialogs(&self) -> Result<Vec<ChatInfo>> {
        self.list_raw_dialogs(Some(1), true).await
    }

    /// Resolve `*_INCLUDE_FOLDER_IDS` for this run by asking Telegram for the
    /// account's dialog filters.
    ///
    /// Mirrors Python's `_sync_folder_include_filters`: no request at all in
    /// whitelist mode or when no folder is configured; only explicit
    /// `pinned_peers` ∪ `include_peers` count; the result is re-resolved once
    /// per run and never cached across runs. A failed request is logged and
    /// admits nothing extra, so the allow-list stays closed rather than
    /// silently widening to every chat.
    async fn resolve_folder_include_chat_ids(&self) -> FolderIncludeChatIds {
        let requests = FolderIncludeRequests::from_config(&self.cfg);
        if self.cfg.whitelist_mode || requests.is_empty() {
            return FolderIncludeChatIds::default();
        }

        let result = connection::invoke_with_flood_retry(
            &self.client,
            Some(&self.reconnector),
            tl::functions::messages::GetDialogFilters {},
        )
        .await;
        let tl::enums::messages::DialogFilters::Filters(filters) = match result {
            Ok(filters) => filters,
            Err(error) => {
                tracing::warn!(
                    "Could not resolve folder-based include filters this run; \
                     no chats are admitted through them: {error}"
                );
                return FolderIncludeChatIds::default();
            }
        };

        let empty: Vec<tl::enums::InputPeer> = Vec::new();
        let mut folders = Vec::new();
        let mut available = HashSet::new();
        for filter in &filters.filters {
            let (folder_id, pinned, include, exclude) = match filter {
                tl::enums::DialogFilter::Filter(value) => (
                    value.id as i64,
                    &value.pinned_peers,
                    &value.include_peers,
                    &value.exclude_peers,
                ),
                // Shareable folders carry no category flags or exclude peers;
                // their pinned/include lists are still a valid allow-list.
                tl::enums::DialogFilter::Chatlist(value) => (
                    value.id as i64,
                    &value.pinned_peers,
                    &value.include_peers,
                    &empty,
                ),
                tl::enums::DialogFilter::Default => continue,
            };
            available.insert(folder_id);
            let resolve = |peers: &[tl::enums::InputPeer]| -> HashSet<i64> {
                peers
                    .iter()
                    .filter_map(|peer| input_peer_marked(peer, self.owner_id))
                    .collect()
            };
            folders.push(FolderPeers {
                folder_id,
                pinned_ids: resolve(pinned),
                include_ids: resolve(include),
                // Never applied for admission; kept so the resolver can state
                // the rule explicitly and tests can prove it is ignored.
                exclude_ids: resolve(exclude),
            });
        }

        let missing = requests.all_ids().difference(&available).count();
        if missing > 0 {
            // Count only, no ids: the filters stay allow-lists, so a mistyped
            // or deleted folder admits nothing instead of failing the run.
            tracing::warn!(
                "{missing} configured include folder id(s) are not among this account's Telegram \
                 folders; no chats are admitted through them"
            );
        }
        tracing::debug!(
            "Resolved {} Telegram folder(s) for *_INCLUDE_FOLDER_IDS filtering",
            folders.len()
        );
        FolderIncludeChatIds::resolve(&folders, &requests)
    }

    /// Resolve the configured whitelist. A bare positive user id only resolves
    /// after the session has seen the peer, so an unresolved id triggers one
    /// bounded dialog sweep that warms the cache (Python issue #234).
    async fn resolve_whitelist(&self) -> Result<Vec<ChatInfo>> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut unresolved = Vec::new();

        for id in &self.cfg.chat_ids {
            match connection::resolve_marked_peer(&self.client, &self.session, *id).await {
                Ok(peer) => {
                    seen.insert(*id);
                    let chat = capture::chat_data_from_peer(&peer, None);
                    out.push(ChatInfo {
                        peer,
                        is_archived: None,
                        chat,
                        last_date: None,
                    });
                }
                Err(error) => {
                    tracing::warn!("Could not fetch configured chat id {id}: {error}");
                    unresolved.push(*id);
                }
            }
        }

        if !unresolved.is_empty() && self.cfg.whitelist_resolve_dialog_limit > 0 {
            let limit = self.cfg.whitelist_resolve_dialog_limit as usize;
            let mut iterator = self.client.iter_dialogs().limit(limit);
            let mut pending: HashSet<i64> = unresolved.iter().copied().collect();
            loop {
                let next = match connection::next_dialog_with_retry(
                    &mut iterator,
                    Some(&self.reconnector),
                )
                .await
                {
                    Ok(next) => next,
                    Err(error) => {
                        tracing::warn!("Whitelist dialog scan stopped: {error}");
                        break;
                    }
                };
                let Some(dialog) = next else { break };
                let peer = dialog.peer().clone();
                let Some(marked) = connection::marked_id(peer.id()) else {
                    continue;
                };
                if pending.remove(&marked) {
                    let _ = connection::cache_peer(&self.session, &peer).await;
                    seen.insert(marked);
                    let chat = capture::chat_data_from_peer(&peer, None);
                    out.push(ChatInfo {
                        peer,
                        is_archived: None,
                        chat,
                        last_date: None,
                    });
                    if pending.is_empty() {
                        break;
                    }
                }
            }
            if !pending.is_empty() {
                tracing::warn!(
                    "{} configured chat(s) remain unresolved and were skipped",
                    pending.len()
                );
            }
        }

        Ok(out)
    }

    async fn dialogs(&self, folders: &FolderIncludeChatIds) -> Result<Vec<ChatInfo>> {
        if self.cfg.whitelist_mode {
            return self.resolve_whitelist().await;
        }

        let mut regular = self.list_regular_dialogs().await?;
        let archived = self.list_archived_dialogs().await?;
        let seen: HashSet<i64> = regular.iter().map(|info| info.chat.id).collect();

        regular.extend(archived.into_iter().filter_map(|mut info| {
            if seen.contains(&info.chat.id) {
                None
            } else {
                info.chat.is_archived = Some(1);
                info.is_archived = Some(true);
                Some(info)
            }
        }));

        let mut filtered: Vec<ChatInfo> = regular
            .into_iter()
            .filter(|info| store::should_backup_chat_with_folders(&self.cfg, &info.chat, folders))
            .collect();

        filtered.sort_by(|left, right| {
            let left_priority = self.cfg.priority_chat_ids.contains(&left.chat.id);
            let right_priority = self.cfg.priority_chat_ids.contains(&right.chat.id);
            right_priority
                .cmp(&left_priority)
                .then_with(|| right.last_date.cmp(&left.last_date))
        });
        Ok(filtered)
    }

    async fn backup_chat(&self, info: &ChatInfo) -> Result<usize> {
        let chat_id = info.chat.id;
        store::upsert_chat(&self.db, self.account_id, &info.chat).await?;

        media::download_avatar(&self.client, &self.cfg, &info.peer, chat_id).await;

        if matches!(&info.peer, Peer::Channel(channel) if channel.raw.forum) {
            if let Err(error) = self.backup_forum_topics(&info.peer, chat_id).await {
                tracing::warn!("Early forum-topic fetch failed (will retry next run): {error}");
            }
        }

        let peer_ref = connection::peer_ref_for(&self.session, &info.peer).await?;
        let last_id = store::get_last_message_id(&self.db, self.account_id, chat_id).await?;
        let mut running_max = last_id;
        let mut batch: Vec<capture::ProcessedMessage> = Vec::new();
        let mut uncheckpointed = 0usize;
        let mut batches_since_checkpoint = 0usize;
        let mut total = 0usize;
        let mut batch_started = Instant::now();
        let mut batch_media = 0i64;
        let mut last_grouped_id: Option<i64> = None;
        // The before-sweep drain owns the first slot; this just keeps the next
        // automatic drain from firing immediately after it.
        let mut last_pending_drain: Option<Instant> = if self.cfg.pending_media_drain_before_sweep {
            Some(Instant::now())
        } else {
            None
        };

        if last_id <= i32::MAX as i64 {
            let mut messages = self
                .client
                .iter_messages(peer_ref)
                .offset_id(last_id as i32)
                .reverse(true);

            loop {
                let next = match connection::next_message_with_retry(
                    &mut messages,
                    Some(&self.reconnector),
                )
                .await
                {
                    Ok(next) => next,
                    Err(error) => {
                        tracing::warn!("Message sweep stopped for chat: {error}");
                        break;
                    }
                };
                let Some(message) = next else { break };
                let message_id = message.id() as i64;
                if message_id <= last_id {
                    continue;
                }

                let topic = capture_topic_id(&message);
                if store::should_skip_topic(&self.cfg, chat_id, topic) {
                    running_max = running_max.max(message_id);
                    continue;
                }

                // Commit the previous album before starting the next one so an
                // album never spans this visibility boundary. This still runs
                // before any network work for the current message.
                let grouped_id = message.grouped_id();
                if album_boundary(last_grouped_id, grouped_id, batch.len()) {
                    self.flush_and_checkpoint(
                        &mut batch,
                        chat_id,
                        &mut total,
                        &mut uncheckpointed,
                        &mut batches_since_checkpoint,
                        running_max,
                        BatchFlushReason::AlbumBoundary,
                    )
                    .await?;
                    batch_media = 0;
                    batch_started = Instant::now();
                    // Explicit viewer requests first, then the interval-gated
                    // pending drain, both after the batch checkpoint.
                    self.run_requested_media_for_chat(chat_id).await;
                    self.maybe_drain_pending_media(&mut last_pending_drain)
                        .await;
                }

                let download = capture::should_download_media_for_chat(&self.cfg, chat_id);
                match capture::process_message(
                    &self.downloads,
                    &self.cfg,
                    &self.db,
                    self.account_id,
                    &message,
                    chat_id,
                    download,
                )
                .await
                {
                    Ok(processed) => {
                        if batch.is_empty() {
                            batch_started = Instant::now();
                            batch_media = 0;
                        }
                        let media_blocks_cursor = processed.media_blocks_cursor;
                        let media_capacity_paused = processed.media_capacity_paused;
                        // Python freezes the message cursor when the message's
                        // media could not be stored. Only an actionable pending
                        // row holds it; explicit oversize/filter/attempt-cap
                        // decisions still advance.
                        if !media_blocks_cursor {
                            running_max = running_max.max(message_id);
                        }
                        last_grouped_id = grouped_id;
                        batch_media = batch_media.saturating_add(processed_media_bytes(&processed));
                        batch.push(processed);

                        if media_blocks_cursor {
                            let reason = if media_capacity_paused {
                                "capacity guard"
                            } else {
                                "retryable media failure"
                            };
                            tracing::warn!(
                                "Holding the message cursor at {running_max} behind message \
                                 {message_id} in chat {chat_id}: media pending ({reason}); \
                                 the next pass's media-first queue retries it"
                            );
                            self.flush_and_checkpoint(
                                &mut batch,
                                chat_id,
                                &mut total,
                                &mut uncheckpointed,
                                &mut batches_since_checkpoint,
                                running_max,
                                BatchFlushReason::MediaPending,
                            )
                            .await?;
                            break;
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            "Message could not be processed, cursor stays behind it: {error}"
                        );
                        break;
                    }
                }

                if let Some(reason) = batch_flush_reason(
                    batch.len(),
                    self.cfg.batch_size,
                    batch_started.elapsed(),
                    batch_media,
                    self.cfg.checkpoint_max_seconds,
                    self.cfg.checkpoint_max_media_mb,
                ) {
                    self.flush_and_checkpoint(
                        &mut batch,
                        chat_id,
                        &mut total,
                        &mut uncheckpointed,
                        &mut batches_since_checkpoint,
                        running_max,
                        reason,
                    )
                    .await?;
                    batch_media = 0;
                    batch_started = Instant::now();
                    // A viewer request for this chat waits no longer than one
                    // safe batch/checkpoint window. Run it before the normal
                    // pending drain so an explicit request keeps its priority.
                    self.run_requested_media_for_chat(chat_id).await;
                    self.maybe_drain_pending_media(&mut last_pending_drain)
                        .await;
                }
            }
        }

        let flushed = batch.len();
        self.commit_batch(&mut batch, chat_id, &mut total).await?;
        uncheckpointed += flushed;
        self.run_requested_media_for_chat(chat_id).await;

        if uncheckpointed > 0 || running_max > last_id {
            store::update_sync_status(
                &self.db,
                self.account_id,
                chat_id,
                running_max,
                uncheckpointed as i64,
            )
            .await?;
        }

        if self.cfg.sync_deletions_edits {
            if let Err(error) = self.sync_deletions_and_edits(chat_id, peer_ref).await {
                tracing::warn!("Deletion/edit sync failed: {error}");
            }
        }

        if let Err(error) = self.sync_pinned(chat_id, peer_ref).await {
            tracing::debug!("Could not sync pinned messages: {error}");
        }

        Ok(total)
    }

    /// Commit the current batch and, for a partial flush, write the sync
    /// checkpoint immediately so operators see progress.
    #[allow(clippy::too_many_arguments)]
    async fn flush_and_checkpoint(
        &self,
        batch: &mut Vec<capture::ProcessedMessage>,
        chat_id: i64,
        total: &mut usize,
        uncheckpointed: &mut usize,
        batches_since_checkpoint: &mut usize,
        running_max: i64,
        reason: BatchFlushReason,
    ) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let flushed = batch.len();
        let media_bytes = batch_media_bytes(batch);
        self.commit_batch(batch, chat_id, total).await?;
        *uncheckpointed += flushed;
        if reason.is_partial() {
            // A partial flush exists specifically because waiting for the
            // full batch would hide progress for hours. Force the checkpoint
            // regardless of CHECKPOINT_INTERVAL; message rows are upserts and
            // the cursor is monotonic, so a later rescan is safe.
            store::update_sync_status(
                &self.db,
                self.account_id,
                chat_id,
                running_max,
                *uncheckpointed as i64,
            )
            .await?;
            *uncheckpointed = 0;
            *batches_since_checkpoint = 0;
            tracing::info!(
                "Batch checkpoint: {flushed} message(s), {media_bytes} media byte(s) ({reason:?})"
            );
        } else {
            *batches_since_checkpoint += 1;
            // Periodic checkpoint, mirroring Python: sync_status is rewritten
            // every CHECKPOINT_INTERVAL committed batches so an interrupted
            // months-long sweep resumes near its stop point instead of at the
            // old cursor. Same high-water last_id and incrementing
            // message_count as the final update, left unchanged below.
            if *batches_since_checkpoint >= self.cfg.checkpoint_interval {
                store::update_sync_status(
                    &self.db,
                    self.account_id,
                    chat_id,
                    running_max,
                    *uncheckpointed as i64,
                )
                .await?;
                *uncheckpointed = 0;
                *batches_since_checkpoint = 0;
            }
        }
        Ok(())
    }

    /// Run one bounded pending drain when the interval has elapsed.
    async fn maybe_drain_pending_media(&self, last_run: &mut Option<Instant>) {
        if !(self.cfg.download_media && self.cfg.media_path.is_dir()) {
            return;
        }
        let elapsed = last_run.map(|instant| instant.elapsed().as_secs());
        if !media::pending_drain_due(elapsed, self.cfg.pending_media_drain_interval_seconds) {
            return;
        }
        self.run_pending_media_drain(self.cfg.pending_media_drain_batch_limit)
            .await;
        *last_run = Some(Instant::now());
    }

    /// One pending drain; bounded by the configured row and time budgets.
    async fn run_pending_media_drain(&self, limit: usize) {
        match media::retry_pending_media_downloads(
            &self.client,
            &self.downloads,
            &self.cfg,
            &self.db,
            self.account_id,
            &self.session,
            limit,
        )
        .await
        {
            Ok(_) => {}
            Err(error) => tracing::warn!("Pending media retry failed: {error}"),
        }
    }

    /// Insert one chat's explicit viewer requests at a batch boundary.
    ///
    /// The check is one primary-key prefix lookup, so a chat with no requests
    /// costs no Telegram work and no extra client. A request for this chat is
    /// downloaded with the same client the sweep is already using. The call
    /// sites run it immediately after a safe batch checkpoint (and before the
    /// interval-gated pending drain), so it cannot move the message cursor or
    /// leave a media row unknown to pending.
    async fn run_requested_media_for_chat(&self, chat_id: i64) {
        if !self.cfg.download_media {
            return;
        }
        match media_requests::has_queued_for_chat(&self.db, self.account_id, chat_id).await {
            Ok(true) => {
                match process_media_requests_for_account(
                    &self.cfg,
                    &self.db,
                    &self.client,
                    &self.downloads,
                    &self.session,
                    self.account_id,
                    MEDIA_REQUEST_CHAT_LIMIT,
                    Some(chat_id),
                    None,
                )
                .await
                {
                    Ok(summary) if summary.processed > 0 => {
                        tracing::info!(
                            "Requested media inserted at a batch boundary: {} processed",
                            summary.processed
                        );
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!("Requested media insertion failed: {error}");
                    }
                }
            }
            Ok(false) => {}
            Err(error) => tracing::warn!("Could not check requested media: {error}"),
        }
    }

    /// One bounded explicit-request pass for the whole account, run at safe
    /// pass boundaries before the ordinary pending drain.
    async fn run_requested_media_pass(&self, limit: usize) {
        if !(self.cfg.download_media && self.cfg.media_path.is_dir()) {
            return;
        }
        match process_media_requests_for_account(
            &self.cfg,
            &self.db,
            &self.client,
            &self.downloads,
            &self.session,
            self.account_id,
            limit,
            None,
            Some("before pending drain"),
        )
        .await
        {
            Ok(summary) if summary.processed > 0 => {
                tracing::info!(
                    "Requested media pass: {} processed, {} downloaded",
                    summary.processed,
                    summary.downloaded
                );
            }
            Ok(_) => {}
            Err(error) => tracing::warn!("Requested media pass failed: {error}"),
        }
    }

    async fn commit_batch(
        &self,
        batch: &mut Vec<capture::ProcessedMessage>,
        chat_id: i64,
        total: &mut usize,
    ) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let rows: Vec<MessageData> = batch.iter().map(|entry| entry.data.clone()).collect();
        store::insert_messages_batch(&self.db, self.account_id, &rows).await?;
        for entry in batch.iter() {
            if let Some(media) = entry.media.as_ref() {
                store::upsert_media(&self.db, self.account_id, media).await?;
            }
            if let Some(reactions) = entry.reactions.as_ref() {
                store::reconcile_reactions(
                    &self.db,
                    self.account_id,
                    chat_id,
                    entry.data.id,
                    reactions,
                    "backup",
                )
                .await?;
            }
        }
        *total += batch.len();
        batch.clear();
        Ok(())
    }

    async fn sync_deletions_and_edits(
        &self,
        chat_id: i64,
        peer_ref: grammers_session::types::PeerRef,
    ) -> Result<()> {
        let since = if self.cfg.sync_deletions_edits_days > 0.0 {
            let seconds = (self.cfg.sync_deletions_edits_days * 86400.0) as i64;
            Some(util::now_naive() - chrono::TimeDelta::seconds(seconds))
        } else {
            None
        };
        let local =
            store::get_messages_sync_rows(&self.db, self.account_id, chat_id, since).await?;
        if local.is_empty() {
            return Ok(());
        }

        let mut deleted = 0usize;
        let mut updated = 0usize;
        for chunk in local.chunks(100) {
            let ids: Vec<i32> = chunk
                .iter()
                .filter_map(|row| i32::try_from(row.id).ok())
                .collect();
            if ids.is_empty() {
                continue;
            }
            let remote = match connection::get_messages_by_id_with_retry(
                &self.client,
                peer_ref,
                &ids,
                Some(&self.reconnector),
            )
            .await
            {
                Ok(remote) => remote,
                Err(error) => {
                    tracing::warn!("Deletion/edit batch fetch failed: {error}");
                    continue;
                }
            };
            for (row, remote) in chunk.iter().zip(remote.iter()) {
                match remote {
                    None => {
                        if self.cfg.deletion_mode == "hard" {
                            store::delete_message_cascade(
                                &self.db,
                                self.account_id,
                                chat_id,
                                row.id,
                            )
                            .await?;
                        } else {
                            store::mark_message_deleted(&self.db, self.account_id, chat_id, row.id)
                                .await?;
                        }
                        deleted += 1;
                    }
                    Some(message) => {
                        let remote_edit = edit_date(message);
                        if remote_edit.is_none() || remote_edit == row.edit_date {
                            continue;
                        }
                        if let (Some(remote_date), Some(local_date)) = (remote_edit, row.edit_date)
                        {
                            if remote_date < local_date {
                                continue;
                            }
                        }
                        let data = capture::extract_message(message, chat_id);
                        let outcome = store::apply_edit(
                            &self.db,
                            self.account_id,
                            chat_id,
                            row.id,
                            data.text,
                            data.edit_date,
                            data.edit_hide,
                            data.raw_data,
                            "sync",
                        )
                        .await?;
                        if outcome == store::EDIT_APPLIED {
                            updated += 1;
                        }
                    }
                }
            }
        }
        if deleted > 0 || updated > 0 {
            tracing::info!("Sync result: {deleted} deleted, {updated} updated");
        }
        Ok(())
    }

    async fn sync_pinned(
        &self,
        chat_id: i64,
        peer_ref: grammers_session::types::PeerRef,
    ) -> Result<()> {
        let request = tl::functions::messages::Search {
            peer: peer_ref.into(),
            q: String::new(),
            from_id: None,
            saved_peer_id: None,
            saved_reaction: None,
            top_msg_id: None,
            filter: tl::enums::MessagesFilter::InputMessagesFilterPinned,
            min_date: 0,
            max_date: 0,
            offset_id: 0,
            add_offset: 0,
            limit: 100,
            max_id: 0,
            min_id: 0,
            hash: 0,
        };
        let result =
            connection::invoke_with_flood_retry(&self.client, Some(&self.reconnector), request)
                .await?;
        let ids: Vec<i64> = messages_of(&result)
            .iter()
            .map(|message| message.id() as i64)
            .collect();
        store::sync_pinned_messages(&self.db, self.account_id, chat_id, &ids).await?;
        Ok(())
    }

    async fn backup_forum_topics(&self, peer: &Peer, chat_id: i64) -> Result<usize> {
        let peer_ref = connection::peer_ref_for(&self.session, peer).await?;
        let offset_date = 0i32;
        let mut offset_id = 0i32;
        let mut offset_topic = 0i32;
        let mut seen = 0usize;
        let mut keep_ids: Vec<i64> = Vec::new();

        for _ in 0..50 {
            let request = tl::functions::messages::GetForumTopics {
                peer: peer_ref.into(),
                q: None,
                offset_date,
                offset_id,
                offset_topic,
                limit: 100,
            };
            let result =
                connection::invoke_with_flood_retry(&self.client, Some(&self.reconnector), request)
                    .await?;
            let topics = forum_topics_of(&result);
            if topics.is_empty() {
                break;
            }
            let page_len = topics.len();
            for topic in topics {
                let tl::enums::ForumTopic::Topic(topic) = topic else {
                    continue;
                };
                let id = topic.id as i64;
                keep_ids.push(id);
                seen += 1;
                let row = ForumTopicRow {
                    id,
                    chat_id,
                    title: topic.title.clone(),
                    icon_color: Some(topic.icon_color as i64),
                    icon_emoji_id: topic.icon_emoji_id,
                    is_closed: topic.closed,
                    is_pinned: topic.pinned,
                    is_hidden: topic.hidden,
                    date: naive_from_epoch(topic.date as i64),
                };
                store::upsert_forum_topic(&self.db, self.account_id, &row).await?;
                offset_topic = topic.id;
                offset_id = topic.top_message;
            }
            if page_len < 100 {
                break;
            }
        }
        if !keep_ids.is_empty() {
            store::cleanup_forum_topics(&self.db, self.account_id, chat_id, &keep_ids).await?;
        }
        Ok(seen)
    }

    async fn backup_folders(&self) -> Result<usize> {
        let result = connection::invoke_with_flood_retry(
            &self.client,
            Some(&self.reconnector),
            tl::functions::messages::GetDialogFilters {},
        )
        .await?;
        let tl::enums::messages::DialogFilters::Filters(filters) = result;

        let chats = store::get_chats_for_folder(&self.db, self.account_id).await?;
        let chat_ids: HashSet<i64> = chats.iter().map(|chat| chat.id).collect();
        let mut active = Vec::new();
        let mut count = 0usize;

        for (index, filter) in filters.filters.iter().enumerate() {
            let (folder_id, title, emoticon, pinned, include, exclude, flags) = match filter {
                tl::enums::DialogFilter::Filter(value) => (
                    value.id as i64,
                    text_with_entities(&value.title),
                    value.emoticon.clone(),
                    value.pinned_peers.clone(),
                    value.include_peers.clone(),
                    value.exclude_peers.clone(),
                    Some(value),
                ),
                tl::enums::DialogFilter::Chatlist(value) => (
                    value.id as i64,
                    text_with_entities(&value.title),
                    value.emoticon.clone(),
                    value.pinned_peers.clone(),
                    value.include_peers.clone(),
                    Vec::new(),
                    None,
                ),
                tl::enums::DialogFilter::Default => continue,
            };
            let mut members: HashSet<i64> = HashSet::new();

            for peer in pinned.iter().chain(include.iter()) {
                if let Some(id) = input_peer_marked(peer, self.owner_id) {
                    if chat_ids.contains(&id) {
                        members.insert(id);
                    }
                }
            }
            for peer in exclude.iter() {
                if let Some(id) = input_peer_marked(peer, self.owner_id) {
                    members.remove(&id);
                }
            }

            if let Some(flags) = flags {
                for chat in &chats {
                    if flags.exclude_archived && chat.is_archived {
                        continue;
                    }
                    let matches = (flags.contacts && chat.kind == "private")
                        || (flags.non_contacts && chat.kind == "private")
                        || (flags.groups && chat.kind == "group")
                        || (flags.broadcasts && chat.kind == "channel")
                        || (flags.bots && chat.kind == "private" && chat.is_bot);
                    if matches {
                        members.insert(chat.id);
                    }
                }
            }

            store::upsert_chat_folder(
                &self.db,
                self.account_id,
                folder_id,
                &title,
                emoticon.as_deref(),
                index as i64,
            )
            .await?;
            let ordered: Vec<i64> = members.into_iter().collect();
            store::sync_folder_members(&self.db, self.account_id, folder_id, &ordered).await?;
            active.push(folder_id);
            count += 1;
        }

        store::cleanup_stale_folders(&self.db, self.account_id, &active).await?;
        Ok(count)
    }

    #[allow(dead_code)]
    async fn store_reactions_resweep(
        &self,
        _chat_id: i64,
        _peer_ref: grammers_session::types::PeerRef,
    ) {
        // Reserved for the bounded REACTION_RESWEEP_DAYS pass. The live listener
        // and every fresh message read already carry full snapshots, so the
        // sweep is not required for a correct archive.
    }
}

fn capture_topic_id(message: &grammers_client::message::Message) -> Option<i64> {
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

// ---------------------------------------------------------------------------
// Explicit viewer download requests
// ---------------------------------------------------------------------------

const MEDIA_REQUEST_PASS_LIMIT: usize = 10;
/// The start-of-pass batch. Explicit requests run before the ordinary
/// pre-sweep pending drain, and four files are enough to make the user's click
/// visible without letting a large queue delay message sync indefinitely.
const MEDIA_REQUEST_PRE_DRAIN_LIMIT: usize = 4;
const MEDIA_REQUEST_CHAT_LIMIT: usize = 4;
const MEDIA_REQUEST_WORKER_BATCH: usize = 3;
const MEDIA_REQUEST_FETCH_BATCH: usize = 100;

/// The only startup ordering allowed: explicit requests first, then the
/// ordinary pre-sweep pending drain. Factored out so the order is unit-tested
/// rather than inferred from async call sites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupMediaStep {
    Requests,
    PendingDrain,
}

fn startup_media_steps(
    download_media: bool,
    media_dir: bool,
    pending_before_sweep: bool,
) -> Vec<StartupMediaStep> {
    if !(download_media && media_dir) {
        return Vec::new();
    }
    let mut steps = vec![StartupMediaStep::Requests];
    if pending_before_sweep {
        steps.push(StartupMediaStep::PendingDrain);
    }
    steps
}

/// The strict pre-sweep backlog pass runs only when media is enabled, the
/// media root exists, and the operator opted in.
fn media_first_backfill_configured(
    download_media: bool,
    media_dir: bool,
    backfill_first: bool,
) -> bool {
    download_media && media_dir && backfill_first
}

fn media_first_backfill_enabled(cfg: &Config) -> bool {
    media_first_backfill_configured(
        cfg.download_media,
        cfg.media_path.is_dir(),
        cfg.media_backfill_first,
    )
}

/// The message sweep runs only when strict backfill is off, or when the pass
/// proved that no eligible pending media remains. A missing/error outcome is
/// conservative: the sweep stays paused.
fn media_first_allows_sweep(enabled: bool, outcome: Option<&media::MediaBackfillSummary>) -> bool {
    !enabled || outcome.is_some_and(media::MediaBackfillSummary::allows_sweep)
}

/// The per-request configuration: only an explicit oversize confirmation
/// overrides the size cap. Type/chat filters, the 512 MiB reserve and the
/// per-run 64 GiB budget stay exactly as the operator configured them.
fn download_cfg_for_request(cfg: &Config, force: bool) -> Config {
    let mut selected = cfg.clone();
    if force {
        selected.max_media_size_mb = 0;
    }
    selected
}

#[derive(Debug, Default)]
struct MediaRequestSummary {
    processed: usize,
    downloaded: usize,
    failed: usize,
    paused: usize,
}

/// What to do with a `download_for_message_with_peer` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaRequestOutcome {
    Downloaded,
    Paused,
    Failed,
}

/// A capacity-paused download is not a failure: the guard intentionally left
/// the row untouched and the request must go back to queued, not error.
fn media_request_outcome(
    downloaded: bool,
    skip_reason: Option<&str>,
    capacity_paused: bool,
) -> MediaRequestOutcome {
    if downloaded {
        MediaRequestOutcome::Downloaded
    } else if skip_reason.is_none() && capacity_paused {
        MediaRequestOutcome::Paused
    } else {
        MediaRequestOutcome::Failed
    }
}

async fn mark_media_request_failed(db: &Database, key: &str, error: &str) {
    let short = util::truncate_chars(error, 300);
    tracing::warn!("Media request error: {short}");
    if let Err(error) =
        media_requests::set_request_state(db, key, media_requests::STATE_ERROR, Some(&short)).await
    {
        tracing::warn!("Could not write a media request error: {error}");
    }
}

/// Write the metadata the backup resolved from Telegram onto the pending `media`
/// row **before** the first byte is fetched. The viewer needs `file_name` and
/// `file_size` to build and stat `<target>.part`; `file_path` deliberately stays
/// untouched until the download really succeeded.
async fn write_request_media_metadata(
    db: &Database,
    account_id: i64,
    chat_id: i64,
    message_id: i64,
    media_type: &str,
    info: &media::MediaInfo,
    filename: &str,
) -> Result<()> {
    // Archives written by Python use `{account}_{chat}_{message}_{type}` while
    // the Rust downloader writes `{chat}_{message}_{type}`; update whichever
    // row this account already has, and never invent an id here.
    let chat_prefixed = format!("{chat_id}_{message_id}_{media_type}");
    let account_prefixed = format!("{account_id}_{chat_id}_{message_id}_{media_type}");
    db.execute(
        "UPDATE media SET \
           file_name = COALESCE(file_name, ?), \
           file_size = COALESCE(file_size, ?), \
           mime_type = COALESCE(mime_type, ?), \
           width = COALESCE(width, ?), \
           height = COALESCE(height, ?), \
           duration = COALESCE(duration, ?), \
           telegram_file_id = COALESCE(telegram_file_id, ?) \
         WHERE account_id = ? AND id IN (?, ?)",
        &[
            Bind::text(filename),
            Bind::opt_i64(info.file_size),
            Bind::opt_text(info.mime_type.clone()),
            Bind::opt_i64(info.width),
            Bind::opt_i64(info.height),
            Bind::opt_i64(info.duration),
            Bind::opt_text(info.telegram_file_id.clone()),
            Bind::I64(account_id),
            Bind::text(&chat_prefixed),
            Bind::text(&account_prefixed),
        ],
    )
    .await?;
    // An explicit request gets one fresh attempt even after the normal cap;
    // the request's own rate limit and the queue bound prevent a hot loop.
    db.execute(
        "UPDATE media SET download_attempts = 0 WHERE account_id = ? AND id IN (?, ?)",
        &[
            Bind::I64(account_id),
            Bind::text(&chat_prefixed),
            Bind::text(&account_prefixed),
        ],
    )
    .await?;
    Ok(())
}

/// Consume queued viewer requests for one account with the given client.
///
/// The caller owns the `backup_lock` (or is already inside a scheduled pass),
/// so this never opens a second Telegram session. Requests are processed chat
/// by chat, newest first; a failure is stored on the request row and never
/// aborts the pass. `chat_id` restricts the work for a batch-boundary insertion.
async fn process_media_requests_for_account(
    cfg: &Config,
    db: &Database,
    client: &Client,
    downloads: &connection::DownloadPool,
    session: &JsonSession,
    account_id: i64,
    limit: usize,
    chat_id: Option<i64>,
    log_phase: Option<&str>,
) -> Result<MediaRequestSummary> {
    let requests = media_requests::queued_requests(db, account_id, limit, chat_id).await?;
    let mut summary = MediaRequestSummary::default();
    if requests.is_empty() {
        return Ok(summary);
    }
    if let Some(phase) = log_phase {
        tracing::info!("Processing {} media request(s) {}", requests.len(), phase);
    }
    // A latched guard is a run-level condition: do not spend Telegram calls
    // describing four files only to hold each one. They stay queued for the
    // next capacity-checked batch.
    if media::media_capacity_paused(cfg) {
        tracing::info!(
            "Media request pass paused by capacity guard; {} request(s) stay queued",
            requests.len()
        );
        return Ok(MediaRequestSummary {
            paused: requests.len(),
            ..MediaRequestSummary::default()
        });
    }

    let mut grouped: std::collections::BTreeMap<i64, Vec<(String, MediaDownloadRequest)>> =
        std::collections::BTreeMap::new();
    for (key, request) in requests {
        grouped
            .entry(request.chat_id)
            .or_default()
            .push((key, request));
    }

    for (chat_id, entries) in grouped {
        // Explicit requests never override the operator's chat/type filters;
        // they only override the ordinary pending ordering and size/attempt
        // caps after a per-item confirmation.
        if cfg.skip_media_chat_ids.contains(&chat_id) {
            for (key, _) in &entries {
                mark_media_request_failed(db, key, "Downloads are disabled for this chat").await;
            }
            summary.failed += entries.len();
            continue;
        }
        let peer = match connection::resolve_marked_peer(client, session, chat_id).await {
            Ok(peer) => peer,
            Err(error) => {
                tracing::warn!("Media request: cannot access chat: {error}");
                for (key, _) in &entries {
                    mark_media_request_failed(db, key, "Chat is not accessible").await;
                }
                summary.failed += entries.len();
                continue;
            }
        };
        let peer_ref = match connection::peer_ref_for(session, &peer).await {
            Ok(reference) => reference,
            Err(error) => {
                tracing::warn!("Media request: cannot address chat: {error}");
                for (key, _) in &entries {
                    mark_media_request_failed(db, key, "Chat is not addressable").await;
                }
                summary.failed += entries.len();
                continue;
            }
        };

        let mut valid = Vec::new();
        for (key, request) in entries {
            match i32::try_from(request.message_id) {
                Ok(message_id) => valid.push((message_id, key, request)),
                Err(_) => {
                    mark_media_request_failed(db, &key, "Message id is outside Telegram's range")
                        .await;
                    summary.failed += 1;
                }
            }
        }
        if valid.is_empty() {
            continue;
        }

        let ids: Vec<i32> = valid.iter().map(|(id, _, _)| *id).collect();
        let timeout =
            std::time::Duration::from_secs(cfg.media_refresh_timeout_seconds.clamp(1, 3600) as u64);
        let mut by_id: HashMap<i32, grammers_client::message::Message> = HashMap::new();
        let mut fetch_failed: HashSet<i32> = HashSet::new();
        for chunk in ids.chunks(MEDIA_REQUEST_FETCH_BATCH) {
            match connection::get_messages_by_id_with_retry_timeout(
                client, peer_ref, chunk, timeout,
            )
            .await
            {
                Ok(messages) => {
                    for message in messages.into_iter().flatten() {
                        by_id.insert(message.id(), message);
                    }
                }
                Err(error) => {
                    tracing::warn!("Media request: cannot fetch messages: {error}");
                    fetch_failed.extend(chunk.iter().copied());
                }
            }
        }

        for (message_id, key, request) in valid {
            summary.processed += 1;
            if fetch_failed.contains(&message_id) {
                mark_media_request_failed(db, &key, "The message could not be fetched").await;
                summary.failed += 1;
                continue;
            }
            let Some(message) = by_id.get(&message_id).cloned() else {
                mark_media_request_failed(db, &key, "The message no longer exists").await;
                summary.failed += 1;
                continue;
            };
            let Some(media) = message.media() else {
                mark_media_request_failed(db, &key, "The message has no media").await;
                summary.failed += 1;
                continue;
            };
            let Some(info) = media::describe(&media) else {
                mark_media_request_failed(db, &key, "The media could not be described").await;
                summary.failed += 1;
                continue;
            };
            if info.metadata_only || info.kind != request.media_type {
                mark_media_request_failed(db, &key, "The media changed since the request").await;
                summary.failed += 1;
                continue;
            }
            if info.youtube_video && !cfg.download_youtube_videos {
                mark_media_request_failed(db, &key, "YouTube downloads are disabled").await;
                summary.failed += 1;
                continue;
            }

            let filename = media::filename_for(&info, cfg, message_id as i64);
            if let Err(error) = write_request_media_metadata(
                db,
                account_id,
                chat_id,
                message_id as i64,
                &request.media_type,
                &info,
                &filename,
            )
            .await
            {
                tracing::warn!("Media request: cannot store metadata: {error}");
                mark_media_request_failed(db, &key, "Could not prepare the media row").await;
                summary.failed += 1;
                continue;
            }
            if let Err(error) =
                media_requests::set_request_state(db, &key, media_requests::STATE_DOWNLOADING, None)
                    .await
            {
                tracing::warn!("Media request: cannot mark downloading: {error}");
            }

            let download_cfg = download_cfg_for_request(cfg, request.force);
            // Do not even enter the download on a latched capacity pause: a
            // request stays queued (not error) and is retried after the next
            // run/worker batch clears the pause and re-checks the disk.
            if media::media_capacity_paused(&download_cfg) {
                if let Err(error) =
                    media_requests::set_request_state(db, &key, media_requests::STATE_QUEUED, None)
                        .await
                {
                    tracing::warn!("Media request: cannot requeue on capacity pause: {error}");
                }
                summary.paused += 1;
                tracing::info!(
                    "Media request paused for capacity: chat={chat_id} message={message_id}"
                );
                continue;
            }
            // The chat's resolved reference is the one the refresh request needs
            // for a channel; a message may not carry its own access hash.
            let download_peer = Some(peer_ref);
            match media::download_for_message_with_peer(
                downloads,
                &download_cfg,
                db,
                account_id,
                chat_id,
                message_id as i64,
                &media,
                &info,
                download_peer,
            )
            .await
            {
                Some(row) => {
                    let outcome = media_request_outcome(
                        row.downloaded,
                        row.skip_reason.as_deref(),
                        media::media_capacity_paused(&download_cfg),
                    );
                    match outcome {
                        MediaRequestOutcome::Downloaded => {
                            match store::upsert_media(db, account_id, &row).await {
                                Ok(()) => {
                                    if let Err(error) =
                                        media_requests::delete_request(db, &key).await
                                    {
                                        tracing::warn!(
                                            "Media request: could not clear a done request: {error}"
                                        );
                                    }
                                    summary.downloaded += 1;
                                    tracing::info!(
                                        "Media request done: chat={chat_id} message={message_id}"
                                    );
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        "Media request: could not store the downloaded row: {error}"
                                    );
                                    mark_media_request_failed(
                                        db,
                                        &key,
                                        "The download could not be stored",
                                    )
                                    .await;
                                    summary.failed += 1;
                                }
                            }
                        }
                        MediaRequestOutcome::Paused => {
                            // The guard latched while this file was starting; leave
                            // the request queued for the next capacity-checked batch.
                            if let Err(error) = store::upsert_media(db, account_id, &row).await {
                                tracing::warn!(
                                    "Media request: could not store the held row: {error}"
                                );
                            }
                            if let Err(error) = media_requests::set_request_state(
                                db,
                                &key,
                                media_requests::STATE_QUEUED,
                                None,
                            )
                            .await
                            {
                                tracing::warn!(
                                    "Media request: cannot requeue after capacity pause: {error}"
                                );
                            }
                            summary.paused += 1;
                            tracing::info!(
                                "Media request paused for capacity: chat={chat_id} message={message_id}"
                            );
                        }
                        MediaRequestOutcome::Failed => {
                            let reason = row
                                .skip_reason
                                .as_deref()
                                .unwrap_or("the download did not complete");
                            if let Err(error) = store::upsert_media(db, account_id, &row).await {
                                tracing::warn!(
                                    "Media request: could not store the failed row: {error}"
                                );
                            }
                            mark_media_request_failed(db, &key, reason).await;
                            summary.failed += 1;
                        }
                    }
                }
                None => {
                    mark_media_request_failed(db, &key, "Downloads are disabled for this media")
                        .await;
                    summary.failed += 1;
                }
            }
        }
    }

    if summary.processed > 0 {
        tracing::info!(
            "Media requests: {} processed, {} downloaded, {} failed, {} paused for capacity",
            summary.processed,
            summary.downloaded,
            summary.failed,
            summary.paused
        );
    }
    Ok(summary)
}

/// Idle scheduler hook: one Telegram connection, a bounded batch, then close.
///
/// The scheduler holds `backup_lock` around this call, so it can never run
/// beside a scheduled pass or a listener that owns the session.
pub async fn run_media_request_worker(cfg: &Config, db: &Database) -> Result<usize> {
    if !cfg.download_media {
        return Ok(0);
    }
    // A lock-held worker batch is its own capacity evaluation: clear the
    // previous run's pause latch so a recovered disk can start work, while the
    // per-run byte counter (MEDIA_RUN_BUDGET_GB) stays untouched.
    media::reset_media_capacity_pause();
    let accounts = cfg.active_accounts();
    if accounts.is_empty() {
        return Ok(0);
    }
    let mut processed = 0usize;
    for account in accounts {
        let connection = TelegramConnection::open(cfg, account, false).await?;
        if !connection.is_authorized().await? {
            connection.close().await;
            continue;
        }
        let me = match connection.client.get_me().await {
            Ok(me) => me,
            Err(error) => {
                tracing::warn!("Media request worker: cannot read the logged-in user: {error}");
                connection.close().await;
                continue;
            }
        };
        let owner_id = me.id().bare_id_unchecked();
        let account_id = store::ensure_account(db, owner_id, account.index, &account.label).await?;
        if media_requests::count_queued(db, account_id).await? == 0 {
            connection.close().await;
            continue;
        }
        let session = Arc::clone(&connection.session);
        let downloads = connection.download_pool(cfg)?;
        match process_media_requests_for_account(
            cfg,
            db,
            &connection.client,
            &downloads,
            &session,
            account_id,
            MEDIA_REQUEST_WORKER_BATCH,
            None,
            None,
        )
        .await
        {
            Ok(summary) => processed += summary.processed,
            Err(error) => tracing::warn!("Media request worker: {error}"),
        }
        connection.close().await;
    }
    Ok(processed)
}

async fn backup_account(
    cfg: &Config,
    db: &Database,
    account: &crate::config::AccountConfig,
) -> Result<()> {
    let connection = TelegramConnection::open(cfg, account, false).await?;
    if !connection.is_authorized().await? {
        connection.close().await;
        return Err(Error::Telegram(
            "session is not authorized; run `telegram-archive auth` first".into(),
        ));
    }
    let client = connection.client.clone();
    let downloads = connection.download_pool(cfg)?;
    let session = Arc::clone(&connection.session);

    let me = client
        .get_me()
        .await
        .map_err(|error| Error::Telegram(format!("reading the logged-in user: {error}")))?;
    let owner_id = me.id().bare_id_unchecked();
    let account_id = store::ensure_account(db, owner_id, account.index, &account.label).await?;

    let run = BackupRun {
        cfg: cfg.clone(),
        db: db.clone(),
        client,
        downloads,
        session,
        reconnector: connection.reconnector(),
        account_id,
        owner_id,
    };

    let start = std::time::Instant::now();
    media::prepare_media_root(&run.cfg)?;
    store::set_metadata(&run.db, "owner_id", &owner_id.to_string()).await?;
    store::set_metadata(
        &run.db,
        "last_backup_time",
        &format!("{}Z", util::format_naive(&util::now_naive())),
    )
    .await?;
    store::set_metadata(&run.db, "backup_in_progress", "1").await?;

    // Media-first backfill: before any message sweep, drain the whole eligible
    // pending-media backlog oldest first. While it is non-empty the round
    // deliberately ends without touching new messages, which is the external
    // equivalent of Python's "media failure freezes the cursor" without
    // re-scanning the already stored message history.
    let media_first_enabled = media_first_backfill_enabled(&run.cfg);
    let backfill_outcome = if media_first_enabled {
        let outcome = media::run_media_backfill(
            &run.client,
            &run.downloads,
            &run.cfg,
            &run.db,
            run.account_id,
            &run.session,
        )
        .await;
        match &outcome {
            Ok(summary) if summary.allows_sweep() => {}
            Ok(summary) => tracing::warn!(
                "Media-first backfill: {} eligible pending media row(s) remain ({}); \
                 message sweep held this round",
                summary.remaining_pending,
                summary.stop_reason()
            ),
            Err(error) => tracing::warn!(
                "Media-first backfill failed; message sweep held this round: {error}"
            ),
        }
        Some(outcome)
    } else {
        None
    };
    let sweep_allowed = media_first_allows_sweep(
        media_first_enabled,
        backfill_outcome
            .as_ref()
            .and_then(|result| result.as_ref().ok()),
    );

    if sweep_allowed {
        // The startup order is fixed and unit-tested: explicit requests first, then
        // the ordinary pre-sweep pending drain. This is still a start-of-pass
        // boundary; backup::run has reset the capacity guard for this round.
        // In strict mode these steps run only after the backlog is clear, so an
        // explicit viewer request cannot jump ahead of old pending media.
        for step in startup_media_steps(
            run.cfg.download_media,
            run.cfg.media_path.is_dir(),
            run.cfg.pending_media_drain_before_sweep,
        ) {
            match step {
                StartupMediaStep::Requests => {
                    run.run_requested_media_pass(MEDIA_REQUEST_PRE_DRAIN_LIMIT)
                        .await;
                }
                StartupMediaStep::PendingDrain => {
                    // Existing partial files (including rows below the cursor) get
                    // a bounded slot before a long sweep can starve them. The
                    // interval drains below keep this going without waiting for the
                    // whole sweep to finish.
                    tracing::info!(
                        "Running bounded pending media drain before the sweep (limit {})...",
                        run.cfg.pending_media_drain_batch_limit
                    );
                    run.run_pending_media_drain(run.cfg.pending_media_drain_batch_limit)
                        .await;
                }
            }
        }
    } else {
        tracing::info!(
            "Backup round ending without a message sweep: media-first backlog is not clear"
        );
    }

    let result: Result<()> = if !sweep_allowed {
        Ok(())
    } else {
        async {
            // Resolved once, before the dialog sweep: folder membership decides
            // which chats are admitted this run (Python refreshes it per cycle).
            let folder_includes = run.resolve_folder_include_chat_ids().await;
            let dialogs = run.dialogs(&folder_includes).await?;
            tracing::info!("Backing up {} dialogs after filtering", dialogs.len());
            let mut total = 0usize;
            for (index, dialog) in dialogs.iter().enumerate() {
                if run.cfg.log_chat_titles {
                    tracing::info!(
                        "[{}/{}] Backing up {:?}",
                        index + 1,
                        dialogs.len(),
                        dialog.chat.title
                    );
                }
                match run.backup_chat(dialog).await {
                    Ok(count) => {
                        total += count;
                        tracing::info!("  -> Backed up {count} new messages");
                    }
                    Err(error) => {
                        tracing::warn!("  -> Chat skipped: {error}");
                    }
                }
            }

            if let Err(error) = run.backup_folders().await {
                tracing::warn!("Chat folder backup failed: {error}");
            }

            // Explicit viewer requests first: they are the user's priority, and a
            // success clears the row from the ordinary pending drain below.
            run.run_requested_media_pass(MEDIA_REQUEST_PASS_LIMIT).await;

            // Previously failed media: a bounded drain after the chat sweep so
            // transient failures do not stay failed until the cursor passes them.
            // The function itself counts per-chat errors and never aborts the run.
            if run.cfg.download_media && run.cfg.media_path.is_dir() {
                match media::retry_pending_media_downloads(
                    &run.client,
                    &run.downloads,
                    &run.cfg,
                    &run.db,
                    run.account_id,
                    &run.session,
                    media::PENDING_MEDIA_DRAIN_LIMIT,
                )
                .await
                {
                    Ok(_) => {}
                    Err(error) => tracing::warn!("Pending media retry failed: {error}"),
                }
            } else if run.cfg.download_media {
                tracing::warn!("Media root is not visible; skipping pending media retry");
            }

            // VERIFY_MEDIA: check every archived file this run can fit, restore
            // missing ones from copies on disk, and re-download the rest. Bounded
            // by the pass constant so a large archive cannot stall the backup.
            if run.cfg.verify_media {
                match media::verify_media_files(
                    &run.client,
                    &run.downloads,
                    &run.cfg,
                    &run.db,
                    run.account_id,
                    &run.session,
                )
                .await
                {
                    Ok(_) => {}
                    Err(error) => tracing::warn!("Media verification failed: {error}"),
                }
            }

            let stats = store::calculate_statistics(&run.db, &run.cfg.backup_path).await?;
            store::store_statistics(&run.db, &stats).await?;
            tracing::info!(
                "Backup completed in {:.1}s: {total} new messages, stats {}",
                start.elapsed().as_secs_f64(),
                stats
            );
            Ok::<(), Error>(())
        }
        .await
    };

    match &result {
        Ok(()) => {}
        Err(error) => tracing::error!("Backup failed: {error}"),
    }
    let _ = store::set_metadata(&run.db, "backup_in_progress", "0").await;
    connection.close().await;
    result
}

/// The CLI `backup` command: every configured account, sequentially.
pub async fn run(cfg: Config) -> Result<()> {
    let db = Database::connect().await?;
    db.init_schema().await?;
    cfg.validate_credentials()?;
    let accounts = cfg.active_accounts().to_vec();
    if accounts.is_empty() {
        return Err(Error::Config("no Telegram accounts are configured".into()));
    }

    let mut failures = 0usize;
    // The 64 GiB media budget and 512 MiB disk reserve are per backup round, so
    // both reset here rather than once per account.
    media::reset_media_capacity_guard();
    for account in &accounts {
        match backup_account(&cfg, &db, account).await {
            Ok(()) => {}
            Err(error) => {
                failures += 1;
                tracing::error!("account {} backup failed: {error}", account.index);
            }
        }
    }
    if failures == accounts.len() {
        return Err(Error::Telegram(
            "all configured accounts failed to back up".into(),
        ));
    }
    Ok(())
}

async fn open_first_account(cfg: &Config, db: &Database) -> Result<(TelegramConnection, i64, i64)> {
    let account = cfg
        .active_accounts()
        .first()
        .ok_or_else(|| Error::Config("no Telegram accounts are configured".into()))?;
    let connection = TelegramConnection::open(cfg, account, false).await?;
    if !connection.is_authorized().await? {
        connection.close().await;
        return Err(Error::Telegram(
            "session is not authorized; run `telegram-archive auth` first".into(),
        ));
    }
    let me = connection
        .client
        .get_me()
        .await
        .map_err(|error| Error::Telegram(format!("reading the logged-in user: {error}")))?;
    let owner_id = me.id().bare_id_unchecked();
    let account_id = store::ensure_account(db, owner_id, account.index, &account.label).await?;
    Ok((connection, account_id, owner_id))
}

#[derive(Debug, Default)]
struct GapFillSummary {
    scanned: usize,
    chats_with_gaps: usize,
    gaps_found: usize,
    recovered: usize,
    leading_holes: usize,
    errors: usize,
}

/// `fill-gaps`: scan id gaps and fetch the missing ranges, for every active
/// account (Python's `run_fill_gaps` iterates `config.accounts` the same way).
pub async fn run_fill_gaps(
    cfg: Config,
    chat_id: Option<i64>,
    threshold: Option<i64>,
) -> Result<()> {
    let mut cfg = cfg;
    if let Some(threshold) = threshold {
        cfg.gap_threshold = threshold;
    }
    let db = Database::connect().await?;
    db.init_schema().await?;
    cfg.validate_credentials()?;
    let accounts = cfg.active_accounts().to_vec();
    if accounts.is_empty() {
        return Err(Error::Config("no Telegram accounts are configured".into()));
    }

    let mut summary = GapFillSummary::default();
    let mut failures = 0usize;
    let mut last_error = None;
    for account in &accounts {
        // One account's bad session/chat must not stop the others; with a
        // single account the original error is returned unchanged.
        if let Err(error) = fill_gaps_account(&cfg, &db, account, chat_id, &mut summary).await {
            failures += 1;
            summary.errors += 1;
            if accounts.len() > 1 {
                tracing::error!("account {} gap-fill failed: {error}", account.index);
            }
            last_error = Some(error);
        }
    }
    if failures == accounts.len() {
        if accounts.len() == 1 {
            // Single account: propagate the original error unchanged, as
            // Python's `run_fill_gaps` does before its per-account handler.
            if let Some(error) = last_error {
                return Err(error);
            }
        }
        return Err(Error::Telegram(format!(
            "all {failures} configured accounts failed to fill gaps"
        )));
    }

    tracing::info!(
        "Gap-fill complete: {} chats scanned, {} gaps found, {} messages recovered, \
         {} chat(s) with a leading hole, {} error(s)",
        summary.scanned,
        summary.gaps_found,
        summary.recovered,
        summary.leading_holes,
        summary.errors
    );
    println!("\nGap-fill complete:");
    println!("  Chats scanned: {}", summary.scanned);
    println!("  Chats with gaps: {}", summary.chats_with_gaps);
    println!("  Total gaps found: {}", summary.gaps_found);
    println!("  Messages recovered: {}", summary.recovered);
    if summary.leading_holes > 0 {
        println!(
            "  Chats with history missing before their earliest archived message:            \
             {} (reported only - fill it deliberately with a targeted import \
             or backup if wanted)",
            summary.leading_holes
        );
    }
    if summary.errors > 0 {
        tracing::warn!("Gap-fill finished with {} error(s)", summary.errors);
    }
    Ok(())
}

/// Connect for one account, run its gap-fill pass, and always close.
async fn fill_gaps_account(
    cfg: &Config,
    db: &Database,
    account: &crate::config::AccountConfig,
    chat_id: Option<i64>,
    summary: &mut GapFillSummary,
) -> Result<()> {
    let connection = TelegramConnection::open(cfg, account, false).await?;
    let outcome = fill_gaps_connected(cfg, db, &connection, account, chat_id, summary).await;
    connection.close().await;
    outcome
}

async fn fill_gaps_connected(
    cfg: &Config,
    db: &Database,
    connection: &TelegramConnection,
    account: &crate::config::AccountConfig,
    chat_id: Option<i64>,
    summary: &mut GapFillSummary,
) -> Result<()> {
    let me = connection
        .client
        .get_me()
        .await
        .map_err(|error| Error::Telegram(format!("reading the logged-in user: {error}")))?;
    let owner_id = me.id().bare_id_unchecked();
    let account_id = store::ensure_account(db, owner_id, account.index, &account.label).await?;
    let reconnector = connection.reconnector();
    let downloads = connection.download_pool(cfg)?;

    let mut chat_ids = store::get_chat_ids_with_messages(db, account_id).await?;
    if let Some(chat_id) = chat_id {
        chat_ids.retain(|id| *id == chat_id);
    }
    tracing::info!(
        "Gap-fill: account {} scanning {} chat(s) with threshold={}",
        account.index,
        chat_ids.len(),
        cfg.gap_threshold
    );

    for chat_id in chat_ids {
        summary.scanned += 1;
        let peer =
            match connection::resolve_marked_peer(&connection.client, &connection.session, chat_id)
                .await
            {
                Ok(peer) => peer,
                Err(error) => {
                    tracing::warn!("Gap-fill: skipping chat {chat_id}: {error}");
                    summary.errors += 1;
                    continue;
                }
            };
        let peer_ref = match connection::peer_ref_for(&connection.session, &peer).await {
            Ok(reference) => reference,
            Err(error) => {
                tracing::warn!("Gap-fill: no peer reference for chat {chat_id}: {error}");
                summary.errors += 1;
                continue;
            }
        };
        let gaps =
            match store::detect_message_gaps(db, account_id, chat_id, cfg.gap_threshold).await {
                Ok(gaps) => gaps,
                Err(error) => {
                    tracing::warn!("Gap-fill: gap detection failed for chat {chat_id}: {error}");
                    summary.errors += 1;
                    continue;
                }
            };
        let earliest = store::get_earliest_message_id(db, account_id, chat_id)
            .await
            .unwrap_or(0);
        if earliest > 1 && earliest - 1 > cfg.gap_threshold {
            summary.leading_holes += 1;
            tracing::info!(
                "Gap-fill: chat {chat_id} has history missing before its earliest archived id {earliest}"
            );
        }

        if gaps.is_empty() {
            continue;
        }
        summary.gaps_found += gaps.len();
        summary.chats_with_gaps += 1;
        tracing::info!("Gap-fill: chat {chat_id} has {} gap(s)", gaps.len());

        for (gap_start, gap_end, gap_size) in gaps {
            let mut messages = connection
                .client
                .iter_messages(peer_ref)
                .offset_id(gap_start.min(i32::MAX as i64) as i32)
                .reverse(true);
            let mut batch = Vec::new();
            let mut chat_recovered = 0usize;
            loop {
                let next =
                    match connection::next_message_with_retry(&mut messages, Some(&reconnector))
                        .await
                    {
                        Ok(next) => next,
                        Err(error) => {
                            tracing::warn!(
                                "Gap-fill: fetch failed in gap {gap_start}..{gap_end}: {error}"
                            );
                            summary.errors += 1;
                            break;
                        }
                    };
                let Some(message) = next else { break };
                let id = message.id() as i64;
                if id >= gap_end {
                    break;
                }
                if id <= gap_start {
                    continue;
                }
                let topic = capture_topic_id(&message);
                if store::should_skip_topic(cfg, chat_id, topic) {
                    continue;
                }
                let download = capture::should_download_media_for_chat(cfg, chat_id);
                match capture::process_message(
                    &downloads, cfg, db, account_id, &message, chat_id, download,
                )
                .await
                {
                    Ok(processed) => batch.push(processed),
                    Err(error) => {
                        tracing::warn!("Gap-fill: message could not be processed: {error}");
                    }
                }
                if batch.len() >= cfg.batch_size {
                    let count = batch.len();
                    let rows: Vec<MessageData> =
                        batch.iter().map(|entry| entry.data.clone()).collect();
                    store::insert_messages_batch(db, account_id, &rows).await?;
                    for entry in batch.iter() {
                        if let Some(media_row) = entry.media.as_ref() {
                            store::upsert_media(db, account_id, media_row).await?;
                        }
                        if let Some(reactions) = entry.reactions.as_ref() {
                            store::reconcile_reactions(
                                db,
                                account_id,
                                chat_id,
                                entry.data.id,
                                reactions,
                                "backup",
                            )
                            .await?;
                        }
                    }
                    chat_recovered += count;
                    batch.clear();
                }
            }
            if !batch.is_empty() {
                let count = batch.len();
                let rows: Vec<MessageData> = batch.iter().map(|entry| entry.data.clone()).collect();
                store::insert_messages_batch(db, account_id, &rows).await?;
                for entry in batch.iter() {
                    if let Some(media_row) = entry.media.as_ref() {
                        store::upsert_media(db, account_id, media_row).await?;
                    }
                    if let Some(reactions) = entry.reactions.as_ref() {
                        store::reconcile_reactions(
                            db,
                            account_id,
                            chat_id,
                            entry.data.id,
                            reactions,
                            "backup",
                        )
                        .await?;
                    }
                }
                chat_recovered += count;
            }
            summary.recovered += chat_recovered;
            tracing::info!(
                "  -> gap {gap_start}..{gap_end} (size {gap_size}) recovered {chat_recovered}"
            );
        }
    }

    Ok(())
}

/// `backfill-details`: fill metadata-only payloads and unknown edit flags from
/// a fresh read of each message. Dry-run reports only.
pub async fn run_backfill_details(
    cfg: Config,
    apply: bool,
    chat_id: Option<i64>,
    limit: Option<usize>,
) -> Result<()> {
    let db = Database::connect().await?;
    db.init_schema().await?;
    cfg.validate_credentials()?;
    let (connection, account_id, _owner_id) = open_first_account(&cfg, &db).await?;
    let reconnector = connection.reconnector();
    let cap = limit.unwrap_or(1000);
    let rows = store::get_backfill_rows(&db, account_id, chat_id, cap).await?;

    let mut inspected = 0usize;
    let mut payloads = 0usize;
    let mut edit_flags = 0usize;
    let mut not_found = 0usize;

    let mut by_chat: HashMap<i64, Vec<store::BackfillRow>> = HashMap::new();
    for row in rows {
        by_chat.entry(row.chat_id).or_default().push(row);
    }

    for (chat, chat_rows) in by_chat {
        let peer =
            match connection::resolve_marked_peer(&connection.client, &connection.session, chat)
                .await
            {
                Ok(peer) => peer,
                Err(error) => {
                    tracing::warn!("Backfill: cannot resolve chat {chat}: {error}");
                    continue;
                }
            };
        let peer_ref = connection::peer_ref_for(&connection.session, &peer).await?;
        for chunk in chat_rows.chunks(100) {
            let ids: Vec<i32> = chunk
                .iter()
                .filter_map(|row| i32::try_from(row.id).ok())
                .collect();
            if ids.is_empty() {
                continue;
            }
            let remote = connection::get_messages_by_id_with_retry(
                &connection.client,
                peer_ref,
                &ids,
                Some(&reconnector),
            )
            .await?;
            for (row, remote) in chunk.iter().zip(remote.iter()) {
                inspected += 1;
                let Some(message) = remote else {
                    not_found += 1;
                    continue;
                };
                let seen_at = edit_date(message).or_else(|| message_date(message));
                let payload = media::extract_message_media_payload(message, seen_at);
                let new_edit_hide = Some(if message.edit_hide() { 1 } else { 0 });
                if payload.is_some() {
                    payloads += 1;
                }
                if row.edit_hide != new_edit_hide {
                    edit_flags += 1;
                }
                if !apply {
                    continue;
                }
                let mut raw = if row.raw_data.is_object() {
                    row.raw_data.clone()
                } else {
                    Value::Object(Map::new())
                };
                if let Value::Object(object) = &mut raw {
                    if let Some((key, value)) = payload {
                        object.insert(key, value);
                    }
                    object.insert("media_payload_keys_backfilled".into(), json!(true));
                }
                store::update_backfill_payload(&db, account_id, chat, row.id, &raw, new_edit_hide)
                    .await?;
            }
        }
    }

    connection.close().await;
    let summary = json!({
        "inspected": inspected,
        "payloads": payloads,
        "edit_flags": edit_flags,
        "not_found": not_found,
        "apply": apply,
    });
    tracing::info!("Backfill-details: {summary}");
    println!("{summary}");
    Ok(())
}

/// `backfill-topics`: re-sweep one chat so imported forum messages regain their
/// topic rows and the topic list is current.
pub async fn run_backfill_topics(cfg: Config, chat_id: i64) -> Result<()> {
    let db = Database::connect().await?;
    db.init_schema().await?;
    cfg.validate_credentials()?;
    let (connection, account_id, owner_id) = open_first_account(&cfg, &db).await?;
    let peer =
        connection::resolve_marked_peer(&connection.client, &connection.session, chat_id).await?;
    let chat = capture::chat_data_from_peer(&peer, None);
    store::upsert_chat(&db, account_id, &chat).await?;
    let downloads = connection.download_pool(&cfg)?;
    let run = BackupRun {
        cfg: cfg.clone(),
        db: db.clone(),
        client: connection.client.clone(),
        downloads,
        session: Arc::clone(&connection.session),
        reconnector: connection.reconnector(),
        account_id,
        owner_id,
    };
    let topics = run.backup_forum_topics(&peer, chat_id).await?;
    connection.close().await;
    tracing::info!("Backfill-topics: stored {topics} topic(s) for chat {chat_id}");
    println!("{}", json!({"chat_id": chat_id, "topics": topics}));
    Ok(())
}

/// The CLI `reclassify-round-videos` command.
///
/// Roundness is an MTProto document attribute the archive never stored, so it
/// can only be recovered by asking Telegram: `InputMessagesFilterRoundVideo`
/// is a server-side search that costs one request for a chat with none.
pub async fn run_reclassify_round_videos(
    cfg: Config,
    chat_id: Option<i64>,
    dry_run: bool,
) -> Result<()> {
    let db = Database::connect().await?;
    db.init_schema().await?;
    cfg.validate_credentials()?;
    let accounts = cfg.active_accounts().to_vec();
    if accounts.is_empty() {
        return Err(Error::Config("no Telegram accounts are configured".into()));
    }

    let mut chats_scanned = 0i64;
    let mut round_videos_found = 0i64;
    let mut rows_retyped = 0i64;
    let mut errors = 0i64;
    let mut failed_accounts = 0usize;

    for account in &accounts {
        let result = reclassify_account(
            &cfg,
            &db,
            account,
            chat_id,
            dry_run,
            &mut chats_scanned,
            &mut round_videos_found,
            &mut rows_retyped,
            &mut errors,
        )
        .await;
        if let Err(error) = result {
            if accounts.len() == 1 {
                return Err(error);
            }
            failed_accounts += 1;
            errors += 1;
            tracing::error!("account {} failed: {error}", account.index);
        }
    }
    if failed_accounts == accounts.len() {
        return Err(Error::Telegram(format!(
            "all {failed_accounts} configured accounts failed to reclassify"
        )));
    }

    let prefix = if dry_run { "[DRY RUN] " } else { "" };
    println!("\n{prefix}Round-video reclassification complete:");
    println!("  Chats scanned:      {chats_scanned}");
    println!("  Round videos found: {round_videos_found}");
    println!("  Rows re-typed:      {rows_retyped}");
    if errors > 0 {
        println!("  Chats with errors:  {errors}");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn reclassify_account(
    cfg: &Config,
    db: &Database,
    account: &crate::config::AccountConfig,
    chat_id: Option<i64>,
    dry_run: bool,
    chats_scanned: &mut i64,
    round_videos_found: &mut i64,
    rows_retyped: &mut i64,
    errors: &mut i64,
) -> Result<()> {
    let connection = TelegramConnection::open(cfg, account, false).await?;
    let reconnector = connection.reconnector();
    let outcome = async {
        if !connection.is_authorized().await? {
            return Err(Error::Telegram(
                "session is not authorized; run `telegram-archive auth` first".into(),
            ));
        }
        let me = connection
            .client
            .get_me()
            .await
            .map_err(|error| Error::Telegram(format!("reading the logged-in user: {error}")))?;
        let owner_id = me.id().bare_id_unchecked();
        let account_id = store::ensure_account(db, owner_id, account.index, &account.label).await?;

        let mut chats: Vec<i64> = if let Some(chat_id) = chat_id {
            vec![chat_id]
        } else {
            let rows = db
                .fetch_all(
                    "SELECT DISTINCT chat_id FROM media WHERE account_id = ? AND type = 'video' \
                     ORDER BY chat_id",
                    &[crate::db::Bind::I64(account_id)],
                )
                .await?;
            rows.iter()
                .filter_map(|row| row.get("chat_id").and_then(Value::as_i64))
                .collect()
        };
        chats.retain(|id| *id != 0);

        tracing::info!(
            "Reclassifying round videos across {} chat(s)...",
            chats.len()
        );
        for chat in chats {
            *chats_scanned += 1;
            let attempt = async {
                let peer =
                    connection::resolve_marked_peer(&connection.client, &connection.session, chat)
                        .await?;
                let peer_ref = connection::peer_ref_for(&connection.session, &peer).await?;
                let mut search = connection
                    .client
                    .search_messages(peer_ref)
                    .filter(tl::enums::MessagesFilter::InputMessagesFilterRoundVideo);
                let mut ids: Vec<i64> = Vec::new();
                loop {
                    let Some(message) =
                        connection::next_search_with_retry(&mut search, Some(&reconnector)).await?
                    else {
                        break;
                    };
                    ids.push(message.id() as i64);
                }
                *round_videos_found += ids.len() as i64;
                if ids.is_empty() {
                    return Ok(());
                }
                if dry_run {
                    tracing::info!("[DRY RUN] would re-type {} row(s) in one chat", ids.len());
                    return Ok(());
                }
                let mut changed = 0i64;
                for chunk in ids.chunks(500) {
                    let placeholders = vec!["?"; chunk.len()].join(",");
                    let mut binds: Vec<crate::db::Bind> =
                        vec![crate::db::Bind::I64(account_id), crate::db::Bind::I64(chat)];
                    binds.extend(chunk.iter().copied().map(crate::db::Bind::I64));
                    let sql = format!(
                        "UPDATE media SET type = 'video_note' WHERE account_id = ? AND chat_id = ? \
                         AND type = 'video' AND message_id IN ({placeholders})"
                    );
                    changed += db.execute(&sql, &binds).await? as i64;
                }
                *rows_retyped += changed;
                tracing::info!("Re-typed {changed} round video(s) in one chat");
                Ok::<(), Error>(())
            }
            .await;
            if let Err(error) = attempt {
                *errors += 1;
                tracing::warn!("Could not reclassify a chat: {error}");
            }
        }
        Ok(())
    }
    .await;
    connection.close().await;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::SqlitePoolOptions;

    async fn memory_db() -> Database {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("in-memory sqlite");
        sqlx::query(
            "CREATE TABLE media ( \
               account_id INTEGER NOT NULL, id TEXT NOT NULL, message_id INTEGER NOT NULL, \
               chat_id INTEGER NOT NULL, type TEXT NOT NULL, file_name TEXT, file_path TEXT, \
               file_size INTEGER, mime_type TEXT, width INTEGER, height INTEGER, duration INTEGER, \
               content_hash TEXT, downloaded INTEGER NOT NULL, download_attempts INTEGER, \
               skip_reason TEXT, download_date DATETIME, telegram_file_id TEXT, \
               PRIMARY KEY (account_id, id) \
             )",
        )
        .execute(&pool)
        .await
        .expect("media schema");
        sqlx::query(
            "CREATE TABLE app_settings (\"key\" TEXT PRIMARY KEY, value TEXT NOT NULL, \
             updated_at DATETIME NOT NULL)",
        )
        .execute(&pool)
        .await
        .expect("app_settings schema");
        Database {
            sqlite: Some(pool),
            postgres: None,
            backend: crate::db::Backend::Sqlite,
        }
    }

    fn info() -> media::MediaInfo {
        media::MediaInfo {
            kind: "video".into(),
            telegram_file_id: Some("424242".into()),
            original_name: Some("clip.mp4".into()),
            mime_type: Some("video/mp4".into()),
            file_size: Some(223_592_510),
            width: Some(1280),
            height: Some(720),
            duration: Some(216),
            metadata_only: false,
            youtube_video: false,
        }
    }

    #[test]
    fn full_batch_flushes_before_partial_threshold_checks() {
        assert_eq!(
            batch_flush_reason(100, 100, Duration::ZERO, 0, 300, 512),
            Some(BatchFlushReason::Full)
        );
        assert_eq!(batch_flush_reason(0, 100, Duration::ZERO, 0, 1, 1), None);
    }

    #[test]
    fn a_partial_batch_flushes_on_time_or_media_bytes() {
        assert_eq!(
            batch_flush_reason(1, 100, Duration::from_secs(59), 0, 60, 0),
            None
        );
        assert_eq!(
            batch_flush_reason(1, 100, Duration::from_secs(60), 0, 60, 0),
            Some(BatchFlushReason::Elapsed)
        );

        const MB: i64 = 1024 * 1024;
        assert_eq!(
            batch_flush_reason(1, 100, Duration::ZERO, MB - 1, 0, 1),
            None
        );
        assert_eq!(
            batch_flush_reason(1, 100, Duration::ZERO, MB, 0, 1),
            Some(BatchFlushReason::MediaBytes)
        );
        // Zero disables each bound; only the full-batch rule remains.
        assert_eq!(
            batch_flush_reason(1, 100, Duration::from_secs(3600), MB, 0, 0),
            None
        );
    }

    #[test]
    fn album_boundary_closes_only_when_a_previous_group_changes() {
        assert!(!album_boundary(Some(1), Some(1), 2));
        assert!(album_boundary(Some(1), Some(2), 2));
        assert!(album_boundary(Some(1), None, 2));
        // The first album and standalone messages just accumulate.
        assert!(!album_boundary(None, Some(2), 2));
        assert!(!album_boundary(None, None, 2));
        // An empty batch has no album to close.
        assert!(!album_boundary(Some(1), Some(2), 0));
    }

    #[test]
    fn startup_media_steps_always_process_requests_before_the_pending_drain() {
        assert_eq!(
            startup_media_steps(true, true, true),
            vec![StartupMediaStep::Requests, StartupMediaStep::PendingDrain]
        );
        // A disabled pre-sweep drain still leaves explicit requests first.
        assert_eq!(
            startup_media_steps(true, true, false),
            vec![StartupMediaStep::Requests]
        );
        // No media work at all: neither step runs.
        assert!(startup_media_steps(false, true, true).is_empty());
        assert!(startup_media_steps(true, false, true).is_empty());
    }

    #[test]
    fn media_first_toggle_off_keeps_the_old_sweep_flow() {
        // Off (the default) never runs the strict backlog pass, even when
        // media is otherwise configured.
        assert!(!media_first_backfill_configured(true, true, false));
        assert!(!media_first_backfill_configured(false, true, true));
        assert!(!media_first_backfill_configured(true, false, true));
        assert!(media_first_backfill_configured(true, true, true));

        // With the switch off the sweep is always allowed, exactly as before.
        assert!(media_first_allows_sweep(false, None));

        let mut pending = media::MediaBackfillSummary {
            initial_pending: 2,
            remaining_pending: 2,
            ..media::MediaBackfillSummary::default()
        };
        // Enabled + pending, or enabled + an error/no outcome: no sweep.
        assert!(!media_first_allows_sweep(true, Some(&pending)));
        assert!(!media_first_allows_sweep(true, None));

        // Only a proven-clear queue restores the message sweep.
        pending.remaining_pending = 0;
        assert!(media_first_allows_sweep(true, Some(&pending)));
    }

    #[test]
    fn capacity_pause_requeues_a_held_request_but_real_failure_does_not() {
        // download_for_message_with_peer returns a non-downloaded row with no
        // skip_reason when the capacity guard latched: that is not an error.
        assert_eq!(
            media_request_outcome(false, None, true),
            MediaRequestOutcome::Paused
        );
        // Same shape without the latch is a real failure.
        assert_eq!(
            media_request_outcome(false, None, false),
            MediaRequestOutcome::Failed
        );
        // An operator/filter skip stays a failure even if a guard was latched.
        assert_eq!(
            media_request_outcome(false, Some("filtered"), true),
            MediaRequestOutcome::Failed
        );
        assert_eq!(
            media_request_outcome(false, Some("oversize"), true),
            MediaRequestOutcome::Failed
        );
        assert_eq!(
            media_request_outcome(true, None, true),
            MediaRequestOutcome::Downloaded
        );
    }

    #[tokio::test]
    async fn queued_request_is_selected_for_the_step_before_the_pending_drain() {
        let db = memory_db().await;
        let request = MediaDownloadRequest {
            v: 1,
            state: media_requests::STATE_QUEUED.into(),
            account_id: 1,
            chat_id: -1001332262318,
            message_id: 118914,
            media_type: "photo".into(),
            file_size: Some(66_000),
            file_name: Some("clip.jpg".into()),
            requested_at: Some("2026-12-10T00:00:00".into()),
            requested_by: Some("admin".into()),
            error: None,
            force: false,
        };
        media_requests::upsert_request(&db, &request)
            .await
            .expect("queue request");
        let selected = media_requests::queued_requests(&db, 1, MEDIA_REQUEST_PRE_DRAIN_LIMIT, None)
            .await
            .expect("queued selection");
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].1.message_id, 118914);
        assert_eq!(selected[0].1.state, media_requests::STATE_QUEUED);
        // The plan that runs in backup_account starts with Requests, so this
        // row is consumed before the ordinary pre-sweep pending drain.
        assert_eq!(
            startup_media_steps(true, true, true),
            vec![StartupMediaStep::Requests, StartupMediaStep::PendingDrain]
        );
    }

    #[tokio::test]
    async fn request_metadata_is_written_without_a_file_path_and_resets_attempts() {
        let db = memory_db().await;
        db.execute(
            "INSERT INTO media (account_id, id, message_id, chat_id, type, file_name, file_path, \
             file_size, mime_type, width, height, duration, downloaded, download_attempts) \
             VALUES (1, '1_-100_7_video', 7, -100, 'video', NULL, NULL, NULL, NULL, NULL, NULL, NULL, 0, 5)",
            &[],
        )
        .await
        .expect("pending row");

        write_request_media_metadata(&db, 1, -100, 7, "video", &info(), "424242_clip.mp4")
            .await
            .expect("metadata write");

        let row = db
            .fetch_one(
                "SELECT file_name, file_size, mime_type, width, height, duration, \
                        telegram_file_id, file_path, downloaded, download_attempts \
                 FROM media WHERE account_id = 1 AND id = '1_-100_7_video'",
                &[],
            )
            .await
            .expect("read row")
            .expect("row");
        assert_eq!(
            row.get("file_name").and_then(Value::as_str),
            Some("424242_clip.mp4")
        );
        assert_eq!(
            row.get("file_size").and_then(Value::as_i64),
            Some(223_592_510)
        );
        assert_eq!(
            row.get("mime_type").and_then(Value::as_str),
            Some("video/mp4")
        );
        assert_eq!(row.get("width").and_then(Value::as_i64), Some(1280));
        assert_eq!(row.get("height").and_then(Value::as_i64), Some(720));
        assert_eq!(row.get("duration").and_then(Value::as_i64), Some(216));
        assert_eq!(
            row.get("telegram_file_id").and_then(Value::as_str),
            Some("424242")
        );
        // The viewer must never see a URL until the bytes really exist.
        assert!(row.get("file_path").map(Value::is_null).unwrap_or(true));
        assert_eq!(row.get("downloaded").and_then(Value::as_i64), Some(0));
        assert_eq!(
            row.get("download_attempts").and_then(Value::as_i64),
            Some(0)
        );

        // A second pass keeps the first resolved name; COALESCE is the same
        // contract upsert_media uses for an existing pending row.
        write_request_media_metadata(&db, 1, -100, 7, "video", &info(), "other_name.mp4")
            .await
            .expect("second metadata write");
        let row = db
            .fetch_one(
                "SELECT file_name FROM media WHERE account_id = 1 AND id = '1_-100_7_video'",
                &[],
            )
            .await
            .expect("read row")
            .expect("row");
        assert_eq!(
            row.get("file_name").and_then(Value::as_str),
            Some("424242_clip.mp4")
        );
    }
}
