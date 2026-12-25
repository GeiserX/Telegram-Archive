// Parts of this file come from `updates_receiver.rs` of grammers-mtsender 0.12.0:
//
// Copyright 2020 - developers of the `grammers` project.
//
// Licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// https://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or https://opensource.org/licenses/MIT>, at your
// option. This file may not be copied, modified, or distributed
// except according to those terms.
//
// Changed here: the rules below, and the log.
//! The update loop over the library's message boxes, with the rules of 9.x:
//!
//! - A channel's difference starts at the position we stored. The position in
//!   updateChannelTooLong is the newest one, so a start there skips every
//!   message in between.
//! - An idle channel is asked again after 15 minutes without an update. The
//!   `timeout` of an answer is meant for a channel that a person has open.
//! - Other live updates pass between two channel differences.
//! - An error answer ends only the difference that it belongs to. Its position
//!   stays, and the next gap or deadline asks again.
use crate::{
    Wire,
    messages::origin,
    tl::{
        self, Deserializable, RemoteCall,
        enums::{
            Chat, Update, Updates, User,
            updates::{ChannelDifference, Difference},
        },
        functions::updates::{GetChannelDifference, GetDifference, GetState},
        types,
    },
    updates::Source,
};
use grammers_client::{
    InvocationError,
    sender::{RpcError, UpdatesConfiguration},
};
use grammers_session::{
    storages::ErasedSession,
    types::{ChannelState, PeerId, PeerInfo, UpdateState, UpdatesState},
    updates::{MessageBoxes, PrematureEndReason, UpdateAndPeers, UpdatesLike},
};
use std::{collections::VecDeque, mem, sync::Arc, time::Duration};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep_until, timeout_at},
};

type Failure = Box<dyn std::error::Error + Send + Sync>;

// See https://core.telegram.org/method/updates.getChannelDifference.
const BOT_CHANNEL_DIFF_LIMIT: i32 = 100000;
const USER_CHANNEL_DIFF_LIMIT: i32 = 100;

/// Live envelopes handed out in a row before the next channel difference, so
/// that a busy account cannot hold the differences back for good.
const LIVE_RUN: u32 = 100;
/// The count of waiting updates can be one too high. No update for this long
/// also means that none waits.
const SETTLE: Duration = Duration::from_millis(200);
/// Envelopes put aside for channels that wait for their difference. At this
/// limit the queue is left alone, where the capture counts its bytes.
const HELD: usize = 1024;
/// How often a server error repeats the account's difference, as in 9.x.
const TRIES: u32 = 5;
/// The pause after a server error, as in 9.x.
const PACE: Duration = Duration::from_secs(2);
const CLOSED: InvocationError = InvocationError::Dropped("updates channel was closed");
/// The library's time without updates before it asks again.
const IDLE: Duration = Duration::from_secs(15 * 60);
/// Channel requests that fail on the server share one warning in this time.
const WARN_EVERY: Duration = Duration::from_secs(60);

/// The end of the last flood wait of one kind of request. As in 9.x, no such
/// request goes out before it, except in the last 3 seconds.
#[derive(Default)]
struct Flood(Option<Instant>);

impl Flood {
    fn note(&mut self, error: &RpcError) {
        if let ("FLOOD_WAIT" | "FLOOD_PREMIUM_WAIT", Some(seconds)) =
            (error.name.as_str(), error.value)
        {
            self.0 = Instant::now().checked_add(Duration::from_secs(seconds.into()));
        }
    }

    fn waits(&self) -> bool {
        self.0
            .is_some_and(|end| end > Instant::now() + Duration::from_secs(3))
    }
}

/// An error about the login ends the listener. Its class in 9.x comes from the
/// code 401 or 406.
fn login(error: &RpcError) -> bool {
    matches!(error.code, 401 | 406) || error.name.starts_with("AUTH_KEY_")
}

fn server(error: &RpcError) -> bool {
    matches!(error.code.abs(), 500..=599)
}

/// Whether the caller has anything to do. New chats alone count, because it
/// keeps the access hash that a later request for such a channel needs.
fn holds(batch: &UpdateAndPeers) -> bool {
    !(batch.0.is_empty() && batch.1.is_empty() && batch.2.is_empty())
}

fn log_failed(whose: &str, error: RpcError) {
    let reason = crate::Error::from(InvocationError::Rpc(error)).describe();
    ta_say::say!(
        Warn,
        "listener",
        "Could not get the missed updates of {whose}: {reason}; asking again after its next update, or in 15 minutes"
    );
}

pub(crate) struct UpdatesReceiver {
    wire: Box<dyn Wire + Send>,
    session: Arc<ErasedSession>,
    boxes: MessageBoxes,
    updates: mpsc::Receiver<UpdatesLike>,
    /// Live updates of channels that wait for their difference. They run
    /// through the normal check of positions after it.
    held: VecDeque<(i64, UpdatesLike)>,
    /// Updates of channels without a position, from the account's answer. Such
    /// a channel starts at its first update, and that one can still wait in the
    /// queue. So these go once `read` has the number that waited before them.
    fresh: VecDeque<(usize, i64, UpdatesLike)>,
    read: usize,
    /// What waits on its way to `updates`.
    pub(crate) source: Option<Source>,
    /// The channel whose difference ended last.
    ended: Option<i64>,
    live: u32,
    account_flood: Flood,
    channel_flood: Flood,
    /// Server errors in a row for the account's difference, and when it may
    /// go out again. Both outlive a dropped `next`, also one that was dropped
    /// with a request on its way: each request after an error renews the pause.
    failures: u32,
    account_pause: Option<Instant>,
    /// The same for the next channel difference.
    channel_pause: Option<Instant>,
    warned: Option<Instant>,
    should_get_state: bool,
}

/// The channel whose position this update moves.
pub(crate) fn channel(update: &Update) -> Option<i64> {
    let message = match update {
        Update::NewChannelMessage(u) => &u.message,
        Update::EditChannelMessage(u) => &u.message,
        Update::ReadChannelInbox(u) => return Some(u.channel_id),
        Update::DeleteChannelMessages(u) => return Some(u.channel_id),
        Update::PinnedChannelMessages(u) => return Some(u.channel_id),
        Update::ChannelWebPage(u) => return Some(u.channel_id),
        _ => return None,
    };
    match origin(message) {
        Some(tl::enums::Peer::Channel(c)) => Some(c.channel_id),
        _ => None,
    }
}

/// Take the updates of these channels out, each channel in its own envelope.
fn take(
    ids: &[i64],
    updates: &mut Vec<Update>,
    users: &[User],
    chats: &[Chat],
) -> impl Iterator<Item = (i64, UpdatesLike)> {
    ids.iter().filter_map(move |&id| {
        let held: Vec<_> = updates.extract_if(.., |u| channel(u) == Some(id)).collect();
        (!held.is_empty()).then(|| (id, envelope(held, users.to_vec(), chats.to_vec())))
    })
}

/// An update older than every position.
fn probe(channel_id: i64) -> Update {
    Update::ReadChannelInbox(types::UpdateReadChannelInbox {
        folder_id: None,
        channel_id,
        max_id: 0,
        still_unread_count: 0,
        pts: i32::MIN,
    })
}

/// An envelope without a sequence number or a date of its own.
fn envelope(updates: Vec<Update>, users: Vec<User>, chats: Vec<Chat>) -> UpdatesLike {
    UpdatesLike::Updates(Updates::Updates(types::Updates {
        updates,
        users,
        chats,
        date: 0,
        seq: 0,
    }))
}

impl UpdatesReceiver {
    pub(crate) async fn create(
        wire: impl Wire + Send + 'static,
        session: Arc<ErasedSession>,
        updates: mpsc::Receiver<UpdatesLike>,
        configuration: UpdatesConfiguration,
    ) -> Result<Self, Failure> {
        let boxes = if configuration.catch_up {
            MessageBoxes::load(session.updates_state().await?)
        } else {
            MessageBoxes::new()
        };
        // Don't ask for a state when we are not logged in.
        let should_get_state =
            boxes.is_empty() && session.peer(PeerId::self_user()).await?.is_some();
        Ok(Self {
            wire: Box::new(wire),
            session,
            boxes,
            updates,
            held: VecDeque::new(),
            fresh: VecDeque::new(),
            read: 0,
            source: None,
            ended: None,
            live: 0,
            account_flood: Flood::default(),
            channel_flood: Flood::default(),
            failures: 0,
            account_pause: None,
            channel_pause: None,
            warned: None,
            should_get_state,
        })
    }

    /// The next batch. The boxes never move past the batch it returns, so a
    /// position saved after that batch covers no update still to come.
    pub(crate) async fn next(&mut self) -> Result<UpdateAndPeers, InvocationError> {
        if mem::take(&mut self.should_get_state)
            // On an error the boxes correct their state as updates arrive.
            && let Ok(tl::enums::updates::State::State(state)) = self.invoke(&GetState {}).await
        {
            self.session
                .set_update_state(UpdateState::All(UpdatesState {
                    pts: state.pts,
                    qts: state.qts,
                    date: state.date,
                    seq: state.seq,
                    channels: Vec::new(),
                }))
                .await
                .map_err(InvocationError::Session)?;
            self.boxes.set_state(state);
        }
        loop {
            if let Some(id) = self.ended {
                let Some(i) = self.held.iter().position(|(held, _)| *held == id) else {
                    self.ended = None;
                    continue;
                };
                let (_, updates) = self.held.remove(i).expect("a position in the queue");
                // The difference covered most of these. An empty batch would
                // only make the caller write its state once more.
                if let Ok(batch) = self.boxes.process_updates(updates)
                    && holds(&batch)
                {
                    return Ok(batch);
                }
                continue;
            }
            if let Some((_, id, updates)) = self.fresh.pop_front_if(|f| f.0 <= self.read) {
                self.held.push_back((id, updates));
                // If it waits for its difference by now, the end of that is next.
                if self.waiting(&[id]).is_empty() {
                    self.ended = Some(id);
                }
                continue;
            }
            // First, as it might trigger differences.
            let now = std::time::Instant::now();
            let mut deadline = self.boxes.check_deadlines();
            if deadline >= now + IDLE {
                self.renew_gaps();
                deadline = self.boxes.check_deadlines();
            }
            if let Some(request) = self.boxes.get_difference() {
                if let Some(batch) = self.difference(request).await? {
                    return Ok(batch);
                }
                continue;
            }
            if let Some(request) = self.boxes.get_channel_difference() {
                // Take live updates only here, with no request on its way. The
                // answer to a later request then covers all that came before.
                // They also fill the pause after a server error.
                let pause = self.channel_pause.filter(|end| *end > Instant::now());
                let room = self.held.len() < HELD;
                let updates = match pause {
                    Some(end) if room => match timeout_at(end, self.updates.recv()).await {
                        Ok(None) => return Err(CLOSED),
                        Ok(updates) => updates,
                        Err(_) => None,
                    },
                    Some(end) => {
                        sleep_until(end).await;
                        None
                    }
                    None if room && self.live < LIVE_RUN => self.updates.try_recv().ok(),
                    None => None,
                };
                if let Some(updates) = updates {
                    self.live += 1;
                    if let Some(batch) = self.process(updates)
                        && holds(&batch)
                    {
                        return Ok(batch);
                    }
                    continue;
                }
                self.live = 0;
                if let Some(batch) = self.channel_difference(request).await? {
                    return Ok(batch);
                }
                continue;
            }
            // Nothing waits any more, so whatever is still held may go.
            if let Some((id, _)) = self.held.front() {
                self.ended = Some(*id);
                continue;
            }
            let end = match self.fresh.front() {
                Some(_) => Instant::now() + SETTLE,
                None => deadline.into(),
            };
            match timeout_at(end, self.updates.recv()).await {
                Ok(Some(updates)) => {
                    if let Some(batch) = self.process(updates) {
                        return Ok(batch);
                    }
                }
                Ok(None) if self.fresh.is_empty() => return Err(CLOSED),
                _ => self.read = self.fresh.back().map_or(self.read, |f| f.0),
            }
        }
    }

    /// Save the state in the session. This does not happen on drop.
    pub(crate) async fn sync_update_state(&self) -> Result<(), Failure> {
        // Only the old account position brings back what a new channel holds.
        if self.boxes.is_empty() || !self.fresh.is_empty() {
            return Ok(());
        }
        self.session
            .set_update_state(UpdateState::All(self.boxes.session_state()))
            .await
    }

    async fn invoke<R: RemoteCall>(&self, request: &R) -> Result<R::Return, InvocationError> {
        let dc = self
            .session
            .home_dc_id()
            .map_err(InvocationError::Session)?;
        let body = self.wire.send(dc, request.to_bytes()).await?;
        Ok(R::Return::from_bytes(&body)?)
    }

    /// When a deadline passes and no gap is due, the library sets the next one
    /// 15 minutes later and forgets the half second of every open gap. An old
    /// update of the same chat changes nothing else and sets it again. The
    /// updates with a qts are for bots and secret chats, which are not archived.
    fn renew_gaps(&mut self) {
        let state = self.boxes.session_state();
        let mut probes: Vec<_> = state.channels.iter().map(|c| probe(c.id)).collect();
        if state.pts != 0 {
            let old = types::UpdateDeleteMessages {
                messages: Vec::new(),
                pts: i32::MIN,
                pts_count: 0,
            };
            probes.push(old.into());
        }
        let probes = envelope(probes, Vec::new(), Vec::new());
        let _ = self.boxes.process_updates(probes);
    }

    fn known(&self) -> Vec<ChannelState> {
        self.boxes.session_state().channels
    }

    /// Which of these channels wait for their difference. The boxes tell it
    /// only by what they do with an update: they hand out any update of such a
    /// channel, and they ignore one below the position of another channel. An
    /// update of an unknown channel would set its position, so leave it out.
    fn waiting(&mut self, ids: &[i64]) -> Vec<i64> {
        let probes = self
            .known()
            .into_iter()
            .filter(|c| ids.contains(&c.id))
            .map(|c| probe(c.id))
            .collect();
        let probes = envelope(probes, Vec::new(), Vec::new());
        self.boxes.process_updates(probes).map_or_else(
            |_| Vec::new(),
            |(answers, ..)| answers.iter().filter_map(|(u, _)| channel(u)).collect(),
        )
    }

    /// Drop the position from each updateChannelTooLong of a channel with a
    /// stored one, and name these channels.
    fn keep_positions(&self, updates: &mut [Update]) -> Vec<i64> {
        let mut named: Vec<_> = updates
            .iter_mut()
            .filter_map(|update| match update {
                Update::ChannelTooLong(u) => Some(u),
                _ => None,
            })
            .collect();
        if named.is_empty() {
            return Vec::new();
        }
        let known = self.known();
        named.retain(|u| known.iter().any(|c| c.id == u.channel_id));
        named
            .into_iter()
            .map(|u| {
                u.pts = None;
                u.channel_id
            })
            .collect()
    }

    /// Process an envelope of the connection.
    fn process(&mut self, updates: UpdatesLike) -> Option<UpdateAndPeers> {
        self.read += 1;
        let updates = match updates {
            UpdatesLike::Updates(Updates::Updates(mut u)) => {
                self.set_aside(&mut u.updates, &u.users, &u.chats);
                UpdatesLike::Updates(u.into())
            }
            UpdatesLike::Updates(Updates::Combined(mut u)) => {
                self.set_aside(&mut u.updates, &u.users, &u.chats);
                UpdatesLike::Updates(u.into())
            }
            // The library reads a short update as this envelope too.
            UpdatesLike::Updates(Updates::UpdateShort(u)) => {
                let mut updates = vec![u.update];
                self.set_aside(&mut updates, &[], &[]);
                UpdatesLike::Updates(Updates::Updates(types::Updates {
                    updates,
                    users: Vec::new(),
                    chats: Vec::new(),
                    date: u.date,
                    seq: 0,
                }))
            }
            other => other,
        };
        self.boxes.process_updates(updates).ok()
    }

    /// Hold back the updates of channels that wait for their difference. The
    /// library would hand them out now and again with the difference.
    fn set_aside(&mut self, updates: &mut Vec<Update>, users: &[User], chats: &[Chat]) {
        let mut channels = self.keep_positions(updates);
        if self.boxes.get_channel_difference().is_some() {
            let ids: Vec<_> = updates.iter().filter_map(channel).collect();
            if !ids.is_empty() {
                channels.extend(self.waiting(&ids));
            }
        }
        let held = take(&channels, updates, users, chats);
        self.held.extend(held);
    }

    async fn difference(
        &mut self,
        request: GetDifference,
    ) -> Result<Option<UpdateAndPeers>, InvocationError> {
        if let Some(end) = self.account_pause {
            sleep_until(end).await;
            self.account_pause = Some(Instant::now() + PACE);
        }
        if !self.account_flood.waits() {
            let answer = self.invoke(&request).await;
            self.account_pause = None;
            match answer {
                Ok(answer) => {
                    self.failures = 0;
                    return Ok(Some(self.apply_difference(answer)));
                }
                Err(InvocationError::Rpc(e)) if !login(&e) => {
                    // Not the caller's retries: a lost connection uses them
                    // too, and the listener stops after the last one.
                    if server(&e) && self.failures < TRIES {
                        self.failures += 1;
                        self.account_pause = Some(Instant::now() + PACE);
                        return Ok(None);
                    }
                    self.account_flood.note(&e);
                    log_failed("the account", e);
                }
                Err(e) => return Err(e),
            }
        }
        // The library has no early end for the account. An empty answer with
        // the state that we have changes no position.
        self.failures = 0;
        let UpdatesState { date, seq, .. } = self.boxes.session_state();
        let empty = types::updates::DifferenceEmpty { date, seq };
        self.boxes.apply_difference(empty.into());
        Ok(None)
    }

    fn apply_difference(&mut self, mut answer: Difference) -> UpdateAndPeers {
        let updates = match &mut answer {
            Difference::Difference(d) => Some((&mut d.other_updates, &d.users, &d.chats)),
            Difference::Slice(d) => Some((&mut d.other_updates, &d.users, &d.chats)),
            Difference::Empty(_) | Difference::TooLong(_) => None,
        };
        if let Some((updates, users, chats)) = updates {
            // The channel's own difference holds these updates. The library
            // already drops them for a channel that waited before.
            let channels = self.keep_positions(updates);
            updates.retain(|u| channel(u).is_none_or(|id| !channels.contains(&id)));
            // A new channel starts at its first update. That one can still wait
            // behind this answer, and the newest position would skip it.
            for update in updates.iter_mut() {
                if let Update::ChannelTooLong(u) = update {
                    u.pts = None;
                }
            }
            let known = self.known();
            let mut new: Vec<_> = updates.iter().filter_map(channel).collect();
            new.retain(|id| known.iter().all(|c| c.id != *id));
            let source = self.source.as_ref();
            let waiting = source.map_or(0, |s| s.lock().unwrap().waiting());
            let end = self.read + waiting + self.updates.len();
            let held = take(&new, updates, users, chats);
            self.fresh.extend(held.map(|(id, held)| (end, id, held)));
        }
        self.boxes.apply_difference(answer)
    }

    async fn channel_difference(
        &mut self,
        mut request: GetChannelDifference,
    ) -> Result<Option<UpdateAndPeers>, InvocationError> {
        let tl::enums::InputChannel::Channel(input) = &mut request.channel else {
            unreachable!("the library names a channel")
        };
        let id = input.channel_id;
        let peer = self.session.peer(PeerId::channel_unchecked(id)).await;
        let Some(PeerInfo::Channel {
            auth: Some(auth), ..
        }) = peer.map_err(InvocationError::Session)?
        else {
            // Without its hash the channel cannot be asked.
            return Ok(self.end(id, PrematureEndReason::Banned));
        };
        if self.channel_flood.waits() {
            return Ok(self.end(id, PrematureEndReason::TemporaryServerIssues));
        }
        input.access_hash = auth.hash();
        let me = self.session.peer(PeerId::self_user()).await;
        let bot = matches!(
            me.map_err(InvocationError::Session)?,
            Some(PeerInfo::User {
                bot: Some(true),
                ..
            })
        );
        request.limit = if bot {
            BOT_CHANNEL_DIFF_LIMIT
        } else {
            USER_CHANNEL_DIFF_LIMIT
        };
        if let Some(end) = &mut self.channel_pause {
            *end = Instant::now() + PACE;
        }
        let answer = self.invoke(&request).await;
        self.channel_pause = None;
        let mut answer = match answer {
            Ok(answer) => answer,
            // First by name, because Telegram sends it with 400 and with 406.
            // Its held updates still go out: no later answer can bring these
            // messages, and the old position has no use any more.
            Err(e) if e.is("CHANNEL_PRIVATE") || e.is("CHANNEL_INVALID") => {
                return Ok(self.end(id, PrematureEndReason::Banned));
            }
            Err(InvocationError::Rpc(e)) if !login(&e) => {
                let now = Instant::now();
                if !server(&e) {
                    self.channel_flood.note(&e);
                    log_failed("a channel", e);
                } else {
                    self.channel_pause = Some(now + PACE);
                    if self.warned.is_none_or(|last| now - last >= WARN_EVERY) {
                        self.warned = Some(now);
                        log_failed("at least one channel", e);
                    }
                }
                return Ok(self.end(id, PrematureEndReason::TemporaryServerIssues));
            }
            Err(e) => return Err(e),
        };
        match &mut answer {
            ChannelDifference::Empty(d) => d.timeout = None,
            ChannelDifference::Difference(d) => {
                d.timeout = None;
                self.keep_positions(&mut d.other_updates);
            }
            // 9.x keeps the value here, but asks the same channel again at once,
            // and that answer brings the 15 minutes back.
            ChannelDifference::TooLong(d) => d.timeout = None,
        }
        let batch = self.boxes.apply_channel_difference(answer);
        if self.waiting(&[id]).is_empty() {
            self.ended = Some(id);
        }
        Ok(Some(batch))
    }

    fn end(&mut self, id: i64, reason: PrematureEndReason) -> Option<UpdateAndPeers> {
        self.boxes.end_channel_difference(reason);
        self.ended = Some(id);
        None
    }
}

#[cfg(test)]
mod tests;
