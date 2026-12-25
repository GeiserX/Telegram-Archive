use crate::{
    Backup, ChannelState, Error, PeerId, Result, receiver::UpdatesReceiver, retry::Call,
    store::Store, tl,
};
use grammers_session::{
    Session,
    types::{UpdateState, UpdatesState},
    updates::{MessageBoxes, State, UpdateAndPeers, UpdatesLike},
};
use serde_json::json;
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    future::poll_fn,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::Poll,
};
use tl::{
    Deserializable, Serializable,
    enums::{Message, Update, Updates},
    types,
};
use tokio::{
    sync::{Mutex, Notify, mpsc},
    task::JoinHandle,
};

/// Ordinary deletions have no peer. Never apply them to channel IDs.
#[derive(Debug)]
pub enum Event<'a> {
    New(&'a Message),
    Service(&'a types::MessageService),
    Edit(&'a Message),
    Delete {
        channel: Option<i64>,
        ids: &'a [i32],
    },
    Pins {
        peer: PeerId,
        pinned: bool,
        ids: &'a [i32],
    },
    Reactions(&'a types::UpdateMessageReactions),
    Poll(&'a types::UpdateMessagePoll),
    Participants(&'a Update),
    Other(&'a Update),
}

pub fn classify(update: &Update) -> Event<'_> {
    fn new_message(m: &Message) -> Event<'_> {
        match m {
            Message::Service(s) => Event::Service(s),
            _ => Event::New(m),
        }
    }
    match update {
        Update::NewMessage(u) => new_message(&u.message),
        Update::NewChannelMessage(u) => new_message(&u.message),
        Update::EditMessage(u) => Event::Edit(&u.message),
        Update::EditChannelMessage(u) => Event::Edit(&u.message),
        Update::DeleteMessages(u) => Event::Delete {
            channel: None,
            ids: &u.messages,
        },
        Update::DeleteChannelMessages(u) => Event::Delete {
            channel: Some(u.channel_id),
            ids: &u.messages,
        },
        Update::PinnedMessages(u) => Event::Pins {
            peer: (&u.peer).into(),
            pinned: u.pinned,
            ids: &u.messages,
        },
        Update::PinnedChannelMessages(u) => Event::Pins {
            peer: PeerId::channel_unchecked(u.channel_id),
            pinned: u.pinned,
            ids: &u.messages,
        },
        Update::MessageReactions(u) => Event::Reactions(u),
        Update::MessagePoll(u) => Event::Poll(u),
        Update::ChatParticipantAdd(_)
        | Update::ChatParticipantDelete(_)
        | Update::ChatParticipant(_)
        | Update::ChannelParticipant(_)
        | Update::ChatParticipants(_) => Event::Participants(update),
        _ => Event::Other(update),
    }
}

// Only heads established by this startup can cover previously unseen events.
// Never bypass normal difference recovery for an existing checkpoint.
#[derive(Default)]
struct Baseline {
    account: i32,
    channels: HashMap<i64, i32>,
}

impl Baseline {
    fn covers(&self, update: &Update) -> bool {
        let channel = |m| match crate::messages::origin(m) {
            Some(tl::enums::Peer::Channel(c)) => Some(c.channel_id),
            _ => None,
        };
        let (id, pts) = match update {
            Update::EditMessage(u) => return u.pts > 0 && u.pts <= self.account,
            Update::DeleteMessages(u) => return u.pts > 0 && u.pts <= self.account,
            Update::PinnedMessages(u) => return u.pts > 0 && u.pts <= self.account,
            Update::DeleteChannelMessages(u) => (Some(u.channel_id), u.pts),
            Update::PinnedChannelMessages(u) => (Some(u.channel_id), u.pts),
            Update::NewChannelMessage(u) => (channel(&u.message), u.pts),
            Update::EditChannelMessage(u) => (channel(&u.message), u.pts),
            Update::ChannelWebPage(u) => (Some(u.channel_id), u.pts),
            _ => return false,
        };
        pts > 0
            && id
                .and_then(|id| self.channels.get(&id))
                .is_some_and(|head| pts <= *head)
    }

    // Leave the original envelope on the normal path for unrelated events,
    // sequence bookkeeping, gap detection and checkpoints past these heads.
    fn covered(&self, incoming: &UpdatesLike) -> Option<Vec<u8>> {
        let UpdatesLike::Updates(raw) = incoming else {
            return None;
        };
        let events = match raw {
            Updates::Updates(u) => &u.updates,
            Updates::Combined(u) => &u.updates,
            Updates::UpdateShort(u) if self.covers(&u.update) => return Some(raw.to_bytes()),
            _ => return None,
        };
        if !events.iter().any(|u| self.covers(u)) {
            return None;
        }
        let mut selected = raw.clone();
        match &mut selected {
            Updates::Updates(u) => u.updates.retain(|u| self.covers(u)),
            Updates::Combined(u) => u.updates.retain(|u| self.covers(u)),
            _ => unreachable!(),
        }
        Some(selected.to_bytes())
    }
}

fn decode(bytes: &[u8]) -> Result<UpdateAndPeers> {
    let raw = Updates::from_bytes(bytes).map_err(|_| Error::Store)?;
    // Journal rows are already selected. A filtered envelope can legitimately
    // omit intermediate pts. Live gap detection would silently hold its tail.
    let (mut events, users, chats, date, seq) = match raw {
        Updates::Updates(u) => (u.updates, u.users, u.chats, u.date, u.seq),
        Updates::Combined(u) => (u.updates, u.users, u.chats, u.date, u.seq),
        Updates::UpdateShort(u) => (vec![u.update], vec![], vec![], u.date, 0),
        short => return decode_short(short),
    };
    // Sort by the counter before the update, as in grammers. A stable
    // sort keeps ties in wire order. Journal ack owns no live checkpoint.
    events.sort_by_key(replay_order);
    let state = State {
        date,
        seq,
        message_box: None,
    };
    Ok((
        events
            .into_iter()
            .map(|event| (event, state.clone()))
            .collect(),
        users,
        chats,
    ))
}

fn replay_order(update: &Update) -> i32 {
    let (pts, count) = match update {
        Update::NewMessage(u) => (u.pts, u.pts_count),
        Update::EditMessage(u) => (u.pts, u.pts_count),
        Update::DeleteMessages(u) => (u.pts, u.pts_count),
        Update::PinnedMessages(u) => (u.pts, u.pts_count),
        Update::ReadHistoryInbox(u) => (u.pts, u.pts_count),
        Update::ReadHistoryOutbox(u) => (u.pts, u.pts_count),
        Update::ReadMessagesContents(u) => (u.pts, u.pts_count),
        Update::WebPage(u) => (u.pts, u.pts_count),
        Update::NewChannelMessage(u) => (u.pts, u.pts_count),
        Update::EditChannelMessage(u) => (u.pts, u.pts_count),
        Update::DeleteChannelMessages(u) => (u.pts, u.pts_count),
        Update::PinnedChannelMessages(u) => (u.pts, u.pts_count),
        Update::ChannelWebPage(u) => (u.pts, u.pts_count),
        Update::ReadChannelInbox(u) => (u.pts, 0),
        _ => return 0,
    };
    pts.saturating_sub(count)
}

fn decode_short(raw: Updates) -> Result<UpdateAndPeers> {
    // Grammers expands the single short message into a full message.
    let mut boxes = MessageBoxes::load(UpdatesState::default());
    boxes
        .process_updates(UpdatesLike::Updates(raw))
        .map_err(|_| Error::Store)
}

// Keep the original update in the caller until its durable copy succeeds.
// Wakes only request a journal scan, so one outstanding signal is enough.
async fn persist(
    store: &std::sync::Weak<Store>,
    notify: &mpsc::Sender<Result<Wake>>,
    bytes: &[u8],
    progress: &Source,
) -> bool {
    while !notify.is_closed() {
        let saved = {
            let Some(store) = store.upgrade() else {
                return false;
            };
            store.enqueue_late(bytes).await.is_ok()
        };
        if saved {
            // Publish recovery before waking the reader, even if a previous
            // failure already occupies the only notification slot.
            progress.lock().unwrap().blocked = false;
            let _ = notify.try_send(Ok(Wake::Journal));
            return true;
        }
        {
            let mut capture = progress.lock().unwrap();
            capture.blocked = true;
            capture.progress.notify_one();
        }
        let _ = notify.try_send(Err(Error::Store));
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    false
}

// Grammers uses try_send with no overflow notification. Only this pump
// touches its bounded receiver. Never wait for storage or the listener here.
// Charge TL wire bytes plus a slot allowance through forwarding, including
// spill references, failed spills and the writer's in-flight retry. This also
// bounds the covered prefix materialized by a seed. RPC markers without a TL
// envelope still consume a slot. The sender's own queue is separately bounded.
const CAPTURE_BYTES: usize = 64 * 1024 * 1024;
const SLOT_BYTES: usize = 4096;
const CAPTURE_SLOTS: usize = CAPTURE_BYTES / SLOT_BYTES;

pub(crate) type Source = Arc<std::sync::Mutex<Capture>>;
type Wakes = Arc<Mutex<mpsc::Receiver<Result<Wake>>>>;

pub(crate) struct Capture {
    input: mpsc::Receiver<UpdatesLike>,
    output: Option<mpsc::Sender<UpdatesLike>>,
    charges: VecDeque<usize>,
    remaining: usize,
    sent: usize,
    written: usize,
    lossy_sender: bool,
    possible_loss: bool,
    loss: Arc<Notify>,
    failed: bool,
    blocked: bool,
    closed: bool,
    progress: Arc<Notify>,
    notify: mpsc::Sender<Result<Wake>>,
}

impl Capture {
    fn start(
        input: mpsc::Receiver<UpdatesLike>,
        notify: mpsc::Sender<Result<Wake>>,
        lossy_sender: bool,
    ) -> (Source, mpsc::Receiver<UpdatesLike>, JoinHandle<()>) {
        let (output, live) = mpsc::channel(CAPTURE_SLOTS);
        let capture = Arc::new(std::sync::Mutex::new(Self {
            input,
            output: Some(output),
            charges: VecDeque::new(),
            remaining: CAPTURE_BYTES,
            sent: 0,
            written: 0,
            lossy_sender,
            possible_loss: false,
            loss: Arc::default(),
            failed: false,
            blocked: false,
            closed: false,
            progress: Arc::default(),
            notify: notify.clone(),
        }));
        let pump = capture.clone();
        let task = tokio::spawn(async move {
            let mut closed = pin!(notify.closed());
            poll_fn(|cx| {
                loop {
                    if closed.as_mut().poll(cx).is_ready() {
                        return Poll::Ready(());
                    }
                    let mut source = pump.lock().unwrap();
                    if source.failed {
                        return Poll::Ready(());
                    }
                    match source.input.poll_recv(cx) {
                        Poll::Ready(Some(update)) => source.push(update),
                        Poll::Ready(None) => {
                            source.output = None;
                            return Poll::Ready(());
                        }
                        Poll::Pending => return Poll::Pending,
                    }
                }
            })
            .await;
        });
        (capture, live, task)
    }

    fn stop(&mut self) {
        self.failed = true;
        self.input.close();
        self.output = None;
        self.progress.notify_one();
        self.loss.notify_one();
        // The sticky flag also covers a full notification channel.
        let _ = self.notify.try_send(Err(Error::Stopped));
    }

    fn check(&self) -> Result<()> {
        if self.failed || self.possible_loss || (self.lossy_sender && self.input.capacity() == 0) {
            return Err(Error::Stopped);
        }
        Ok(())
    }

    fn release(&mut self) {
        self.remaining += self.charges.pop_front().expect("charged original");
    }

    fn push(&mut self, update: UpdatesLike) {
        // A dequeue returns one permit. A full queue immediately before
        // the dequeue may have dropped a send, even if we now see a slot.
        if self.lossy_sender && self.input.capacity() <= 1 {
            self.possible_loss = true;
            self.loss.notify_one();
            self.progress.notify_one();
        }
        // A vector of small TL constructors can occupy much more space
        // decoded. Charge the backing arrays as well as the wire payload.
        let arrays = |events: &[Update], users: &[tl::enums::User], chats: &[tl::enums::Chat]| {
            std::mem::size_of_val(events)
                .saturating_add(std::mem::size_of_val(users))
                .saturating_add(std::mem::size_of_val(chats))
        };
        let charge = SLOT_BYTES
            .max(std::mem::size_of::<UpdatesLike>())
            .saturating_add(match &update {
                UpdatesLike::Updates(raw) => {
                    let decoded = match raw {
                        Updates::Updates(u) => arrays(&u.updates, &u.users, &u.chats),
                        Updates::Combined(u) => arrays(&u.updates, &u.users, &u.chats),
                        _ => 0,
                    };
                    decoded.saturating_add(raw.to_bytes().len())
                }
                _ => 0,
            });
        if charge > self.remaining
            || !self
                .output
                .as_ref()
                .is_some_and(|tx| tx.try_send(update).is_ok())
        {
            self.stop();
            return;
        }
        self.remaining -= charge;
        self.charges.push_back(charge);
        self.sent = self.sent.saturating_add(1);
    }

    // Include sends already accepted when the head was sampled, even if
    // the pump has not been scheduled yet. No await under the source lock.
    fn snapshot(&mut self) -> Result<usize> {
        self.check()?;
        for _ in 0..self.input.len() {
            let Ok(update) = self.input.try_recv() else {
                return Err(Error::Stopped);
            };
            self.push(update);
            self.check()?;
        }
        self.check()?;
        Ok(self.sent)
    }

    // The updates that the listener's receiver has still to get.
    pub(crate) fn waiting(&mut self) -> usize {
        // A failure here stops the listener on its own.
        let _ = self.snapshot();
        self.charges.len()
    }

    // The number of captured updates, once the writer has handled them all.
    fn caught_up(&mut self) -> Result<Option<usize>> {
        let captured = self.snapshot()?;
        Ok((!self.blocked && self.written >= captured).then_some(captured))
    }
}

// There is one consumer, first attach and then batch. A dedicated wake
// interrupts even a pending receiver creation, cache write or retry timer.
// The sticky check also covers a cancelled waiter and simultaneous readiness.
async fn while_healthy<T>(source: &Source, work: impl Future<Output = Result<T>>) -> Result<T> {
    let loss = source.lock().unwrap().loss.clone();
    let mut stopped = pin!(loss.notified());
    let mut work = pin!(work);
    poll_fn(|cx| {
        if stopped.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(Error::Stopped));
        }
        source.lock().unwrap().check()?;
        let result = work.as_mut().poll(cx);
        source.lock().unwrap().check()?;
        result
    })
    .await
}

// Never await the live receiver while holding the intake lock. During the
// dialog walk there may be no receiver for minutes. Spill passive envelopes
// beyond the memory limit and keep their order relative to RPC responses.
enum Original {
    Memory(Box<UpdatesLike>),
    Spilled(i64),
}

impl Original {
    async fn read(store: &Store, id: i64) -> Result<UpdatesLike> {
        let bytes = store.original(id).await.map_err(|_| Error::Store)?;
        Updates::from_bytes(&bytes)
            .map(UpdatesLike::Updates)
            .map_err(|_| Error::Store)
    }
}

#[derive(Default)]
struct Intake {
    heads: Baseline,
    queue: VecDeque<Original>,
}

impl Intake {
    /// The first queued update of each channel gives the start of its next
    /// replay, for a channel without a position.
    async fn starts(&self, store: &Store) -> Result<BTreeSet<(i64, i32)>> {
        // In order, so the lowest position of a channel comes first.
        // UpdateChannelTooLong gives none: from 1, the replay of a busy channel is
        // too long and skips even more. The backup stores what its head hides.
        let mut starts = BTreeSet::new();
        for original in &self.queue {
            let update = match original {
                Original::Memory(update) => &**update,
                Original::Spilled(id) => &Original::read(store, *id).await?,
            };
            let events = match update {
                UpdatesLike::Updates(Updates::Updates(u)) => &u.updates[..],
                UpdatesLike::Updates(Updates::Combined(u)) => &u.updates[..],
                UpdatesLike::Updates(Updates::UpdateShort(u)) => std::slice::from_ref(&u.update),
                _ => continue,
            };
            let start = |u| Some((crate::receiver::channel(u)?, replay_order(u).max(1)));
            starts.extend(events.iter().filter_map(start));
        }
        Ok(starts)
    }
}

#[derive(Clone)]
struct Relay {
    #[cfg(test)]
    after_commit: Option<(Arc<Notify>, Arc<Notify>)>,
    #[cfg(test)]
    reading_spill: Option<(Arc<Notify>, Arc<Notify>)>,
    capture: Source,
    intake: Arc<Mutex<Intake>>,
    changed: Arc<Notify>,
}

// A cancelled or panicking writer must wake the seed/drain waiter and
// the forwarder too. Construct this before spawning so even an unpolled
// writer reports its exit.
struct WriterExit(Relay);

impl Drop for WriterExit {
    fn drop(&mut self) {
        let mut capture = self.0.capture.lock().unwrap();
        capture.closed = true;
        capture.progress.notify_one();
        self.0.changed.notify_one();
    }
}

impl Relay {
    fn start(
        capture: Source,
        mut input: mpsc::Receiver<UpdatesLike>,
        memory_limit: usize,
        store: &Arc<Store>,
        notify: mpsc::Sender<Result<Wake>>,
        heads: Baseline,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let relay = Self {
            #[cfg(test)]
            after_commit: None,
            #[cfg(test)]
            reading_spill: None,
            capture,
            changed: Arc::default(),
            intake: Arc::new(Mutex::new(Intake {
                heads,
                ..Default::default()
            })),
        };
        let exit = WriterExit(relay.clone());
        let journal = Arc::downgrade(store);
        let writer = tokio::spawn(async move {
            let worker = &exit.0;
            let mut closed = pin!(notify.closed());
            while let Some(update) = poll_fn(|cx| {
                if closed.as_mut().poll(cx).is_ready() {
                    Poll::Ready(None)
                } else {
                    input.poll_recv(cx)
                }
            })
            .await
            {
                let mut state = worker.intake.lock().await;
                if notify.is_closed() {
                    break;
                }
                if let Some(bytes) = state.heads.covered(&update)
                    && !persist(&journal, &notify, &bytes, &worker.capture).await
                {
                    break;
                }
                let original = if state.queue.len() >= memory_limit
                    && let UpdatesLike::Updates(raw) = &update
                    && let Some(db) = journal.upgrade()
                    && let Ok(id) = db.spill(&raw.to_bytes()).await
                {
                    Original::Spilled(id)
                } else {
                    // A failed spill must not lose an envelope or stop intake.
                    Original::Memory(Box::new(update))
                };
                state.queue.push_back(original);
                drop(state);
                let mut capture = worker.capture.lock().unwrap();
                capture.blocked = false;
                capture.written = capture.written.saturating_add(1);
                capture.progress.notify_one();
                worker.changed.notify_one();
            }
        });
        (relay, writer)
    }

    // A seed or shutdown has one waiter. Avoid the intake mutex here
    // because the writer can be retrying under that lock when loss occurs.
    async fn wait_for(&self, captured: usize) -> Result<()> {
        loop {
            let progress = {
                let capture = self.capture.lock().unwrap();
                capture.check()?;
                if capture.blocked {
                    return Err(Error::Store);
                }
                if capture.written >= captured {
                    return Ok(());
                }
                if capture.closed {
                    return Err(Error::Stopped);
                }
                capture.progress.clone()
            };
            progress.notified().await;
        }
    }

    // A later send can enter persist() between wait_for and taking the
    // intake lock. The writer signals progress on release or write failure.
    async fn seed_intake(&self, captured: usize) -> Result<tokio::sync::MutexGuard<'_, Intake>> {
        let progress = self.capture.lock().unwrap().progress.clone();
        loop {
            self.wait_for(captured).await?;
            if let Ok(intake) = self.intake.try_lock() {
                return Ok(intake);
            }
            progress.notified().await;
        }
    }

    async fn forward(
        self,
        tx: mpsc::Sender<UpdatesLike>,
        journal: std::sync::Weak<Store>,
        notify: mpsc::Sender<Result<Wake>>,
    ) {
        loop {
            let original = {
                let mut state = self.intake.lock().await;
                match state.queue.pop_front() {
                    Some(original) => original,
                    None if self.capture.lock().unwrap().closed => return,
                    None => {
                        drop(state);
                        self.changed.notified().await;
                        continue;
                    }
                }
            };
            let update = match original {
                Original::Memory(value) => *value,
                Original::Spilled(id) => loop {
                    if tx.is_closed() {
                        return;
                    }
                    let Some(store) = journal.upgrade() else {
                        return;
                    };
                    #[cfg(test)]
                    if let Some((reached, resume)) = &self.reading_spill {
                        reached.notify_one();
                        resume.notified().await;
                    }
                    if let Ok(update) = Original::read(&store, id).await {
                        if store.discard_original(id).await.is_err() {
                            // Never refund a spill that may still occupy storage.
                            self.capture.lock().unwrap().stop();
                            return;
                        }
                        break update;
                    }
                    drop(store);
                    let _ = notify.try_send(Err(Error::Store));
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                },
            };
            if tx.send(update).await.is_err() {
                return;
            }
            self.capture.lock().unwrap().release();
        }
    }
}

type Commit = JoinHandle<Result<Option<usize>>>;

fn valid_channel(c: &ChannelState) -> bool {
    PeerId::channel(c.id).is_some() && c.pts > 0
}

fn add_channels(state: &mut UpdatesState, channels: &[ChannelState]) -> Result<HashMap<i64, i32>> {
    let mut known: HashSet<_> = state.channels.iter().map(|c| c.id).collect();
    let mut added = HashMap::new();
    for c in channels {
        if known.insert(c.id) {
            if !valid_channel(c) {
                return Err(Error::Invalid("channel state"));
            }
            state.channels.push(c.clone());
            added.insert(c.id, c.pts);
        }
    }
    Ok(added)
}

// Keep the task across listen cancellation. Only a second snapshot taken
// AFTER SQLite commits can include every send accepted during that commit,
// even if the pump has not run yet.
fn start_commit(store: &Arc<Store>, channels: &[ChannelState], relay: Relay) -> Commit {
    let store = Arc::clone(store);
    let channels = channels.to_vec();
    tokio::spawn(async move {
        let mut state = store.updates_state().await.map_err(|_| Error::Store)?;
        let added = Baseline {
            account: 0,
            channels: add_channels(&mut state, &channels)?,
        };
        if added.channels.is_empty() {
            return relay.capture.lock().unwrap().check().map(|()| None);
        }
        let captured = relay.capture.lock().unwrap().snapshot()?;
        {
            let mut intake = relay.seed_intake(captured).await?;
            let mut buffered = Vec::new();
            for original in &intake.queue {
                let bytes = match original {
                    Original::Memory(update) => added.covered(update),
                    Original::Spilled(id) => added.covered(&Original::read(&store, *id).await?),
                };
                buffered.extend(bytes);
            }
            relay.capture.lock().unwrap().check()?;
            store
                .initialize(&state, &buffered)
                .await
                .map_err(|_| Error::Store)?;
            intake.heads.channels.extend(added.channels);
            #[cfg(test)]
            if let Some((reached, resume)) = &relay.after_commit {
                reached.notify_one();
                resume.notified().await;
            }
        }
        // The checkpoint is committed. Retain its input boundary across
        // cancellation and transient journal failures until the writer catches up.
        let mut capture = relay.capture.lock().unwrap();
        let boundary = capture.snapshot();
        if boundary.is_err() {
            capture.stop();
        }
        boundary.map(Some)
    })
}

pub(crate) struct Inbox {
    #[cfg(test)]
    before_checkpoint: Option<(Arc<Notify>, Arc<Notify>)>,
    live: mpsc::Receiver<UpdatesLike>,
    capture: Source,
    pump: JoinHandle<()>,
    writer: Option<JoinHandle<()>>,
    forwarder: Option<JoinHandle<()>>,
    store: Option<Arc<Store>>,
    baseline: Baseline,
    early: Vec<Vec<u8>>,
    held: Vec<UpdatesLike>,
    saved: usize,
    commit: Option<Commit>,
    through_commit: Option<usize>,
    relay: Option<Relay>,
    notify: mpsc::Sender<Result<Wake>>,
    late: Wakes,
}

impl Inbox {
    #[cfg(test)]
    pub(crate) fn new(input: mpsc::Receiver<UpdatesLike>) -> Self {
        Self::from_input(input, None)
    }

    pub(crate) fn durable(input: mpsc::Receiver<UpdatesLike>, store: Arc<Store>) -> Self {
        Self::from_input(input, Some(store))
    }

    fn from_input(input: mpsc::Receiver<UpdatesLike>, store: Option<Arc<Store>>) -> Self {
        let (notify, late) = mpsc::channel(1);
        // Only synthetic memory sessions have a backpressured sender.
        let (capture, live, pump) = Capture::start(input, notify.clone(), store.is_some());
        Self {
            #[cfg(test)]
            before_checkpoint: None,
            capture,
            live,
            commit: None,
            through_commit: None,
            pump,
            writer: None,
            forwarder: None,
            relay: None,
            notify,
            late: Arc::new(Mutex::new(late)),
            store,
            baseline: Baseline::default(),
            early: Vec::new(),
            held: Vec::new(),
            saved: 0,
        }
    }

    pub(crate) fn check(&self) -> Result<()> {
        self.capture.lock().unwrap().check()
    }

    pub(crate) fn start_relay(&mut self) {
        let mut source = self.capture.lock().unwrap();
        // QR and the first account drain may have consumed a prefix.
        // From here until attach, sent counts only originals for this relay.
        source.sent = self.live.len();
        while source.charges.len() > source.sent {
            source.release();
        }
        let (relay, writer) = Relay::start(
            self.capture.clone(),
            std::mem::replace(&mut self.live, mpsc::channel(1).1),
            source.input.max_capacity().min(1024),
            self.store.as_ref().unwrap(),
            self.notify.clone(),
            std::mem::take(&mut self.baseline),
        );
        self.relay = Some(relay);
        self.writer = Some(writer);
    }

    // Called only for accounts with no checkpoint before the pool started.
    pub(crate) async fn initialize(&mut self, backup: Backup<'_>) -> Result<()> {
        if let Some(store) = &self.store {
            store.begin_capture().await.map_err(|_| Error::Store)?;
        }
        let mut state = backup
            .session
            .updates_state()
            .await
            .map_err(|_| Error::Store)?;
        let tl::enums::updates::State::State(initial) =
            backup.read(&tl::functions::updates::GetState {}).await?;
        if initial.pts <= 0 {
            return Err(Error::Reply("missing initial update state"));
        }
        state.pts = initial.pts;
        state.qts = initial.qts;
        state.date = initial.date;
        state.seq = initial.seq;
        self.capture.lock().unwrap().snapshot()?;
        self.baseline.account = initial.pts;
        for _ in 0..self.live.len() {
            let Ok(update) = self.live.try_recv() else {
                break;
            };
            self.retain_early(update);
        }
        if let Some(store) = &self.store {
            #[cfg(test)]
            if let Some((reached, resume)) = &self.before_checkpoint {
                reached.notify_one();
                resume.notified().await;
            }
            store
                .initialize(&state, &self.early)
                .await
                .map_err(|_| Error::Store)?;
            self.early.clear();
            self.start_relay();
            let prefix = self.capture.lock().unwrap().snapshot()?;
            self.relay.as_ref().unwrap().wait_for(prefix).await?;
            self.check()?;
        } else {
            // The synthetic in-memory session has no backing database.
            backup
                .session
                .set_update_state(UpdateState::All(state))
                .await
                .map_err(|_| Error::Store)?;
        }
        Ok(())
    }

    pub(crate) async fn receive(&mut self) -> Option<UpdatesLike> {
        self.live.recv().await
    }

    pub(crate) fn retain_early(&mut self, update: UpdatesLike) {
        if let UpdatesLike::Updates(raw) = update
            && !matches!(raw, Updates::TooLong)
        {
            self.early.push(raw.to_bytes());
        }
    }

    // Keep the in-flight transaction in the inbox. If listen is cancelled
    // after SQLite commits, the worker still activates the new heads before
    // it releases the intake lock. Retries wait for that handoff.
    async fn finish_seed(&mut self) -> Result<()> {
        if let Some(task) = &mut self.commit {
            let result = task.await;
            self.commit = None;
            self.through_commit = result.map_err(|_| Error::Store)??;
        }
        if let Some(boundary) = self.through_commit {
            let relay = self.relay.as_ref().ok_or(Error::Stopped)?;
            match relay.wait_for(boundary).await {
                Ok(()) => self.through_commit = None,
                Err(Error::Store) => return Err(Error::Store),
                Err(error) => {
                    self.capture.lock().unwrap().stop();
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    // The runner has stopped. Seal the input, including accepted sends the
    // pump has not polled. Keep the wake receiver open even after Listener
    // drops, so the writer can finish independently of live forwarding.
    pub(crate) async fn shutdown_after(&mut self, runner: Result<()>) -> Result<()> {
        let seed = self.finish_seed().await;
        let prefix = {
            let mut capture = self.capture.lock().unwrap();
            capture.input.close();
            let prefix = capture.snapshot();
            capture.output = None;
            prefix
        };
        let drain = match (&self.relay, prefix) {
            (Some(relay), Ok(count)) => relay.wait_for(count).await,
            (_, result) => result.map(|_| ()),
        };

        // Join every task even on seed, runner or persistence failure.
        self.late.lock().await.close();
        let mut joined = (&mut self.pump).await;
        for task in [&mut self.writer, &mut self.forwarder]
            .into_iter()
            .flatten()
        {
            joined = joined.and(task.await);
        }
        let joined = joined.map_err(|_| Error::Stopped);
        let stopped = runner.and(seed).and(drain).and(joined).and(self.check());
        if let (Some(store), Some(relay)) = (&self.store, &self.relay) {
            // Also after a loss: what was captured still names its channels.
            // A listener took updates out of the queue and can have lost them.
            // What is left then starts no channel, as after a crash.
            let intake = relay.intake.lock().await;
            let account = stopped.is_ok() && intake.heads.account > 0;
            let starts = match self.forwarder {
                None => intake.starts(store).await,
                Some(_) => Ok(BTreeSet::new()),
            };
            let saved = match starts {
                Ok(starts) => store.finish_startup(account, starts).await,
                Err(_) => Err(crate::store::StoreError),
            };
            return stopped.and(saved.map_err(|_| Error::Store));
        }
        stopped
    }

    pub(crate) async fn seed(
        &mut self,
        backup: Backup<'_>,
        channels: &[ChannelState],
    ) -> Result<()> {
        if self.forwarder.is_some() {
            return Err(Error::Invalid("second listener"));
        }
        self.finish_seed().await?;
        if self.store.is_some() && self.relay.is_none() {
            self.start_relay();
        }
        if let (Some(store), Some(relay)) = (&self.store, &self.relay) {
            if channels.is_empty() {
                return self.check();
            }
            self.commit = Some(start_commit(store, channels, relay.clone()));
            return self.finish_seed().await;
        }

        let mut state = backup
            .session
            .updates_state()
            .await
            .map_err(|_| Error::Store)?;
        let added = add_channels(&mut state, channels)?;
        if added.is_empty() && self.baseline.account == 0 && self.baseline.channels.is_empty() {
            return self.capture.lock().unwrap().check();
        }
        self.capture.lock().unwrap().snapshot()?;
        for _ in 0..self.live.len() {
            let Ok(update) = self.live.try_recv() else {
                break;
            };
            self.held.push(update);
        }
        // A retry may supply additional channels. Only these channels need
        // another pass over the portion already journaled by an earlier call.
        let changed = !added.is_empty();
        let mut heads = Baseline {
            account: 0,
            channels: added,
        };
        let mut buffered: Vec<_> = self.held[..self.saved]
            .iter()
            .filter_map(|u| heads.covered(u))
            .collect();
        heads.account = self.baseline.account;
        heads.channels.extend(&self.baseline.channels);
        buffered.extend(
            self.held[self.saved..]
                .iter()
                .filter_map(|u| heads.covered(u)),
        );
        if !changed && buffered.is_empty() {
            return Ok(());
        }
        backup
            .session
            .set_update_state(UpdateState::All(state))
            .await
            .map_err(|_| Error::Store)?;
        self.early.extend(buffered);
        self.baseline = heads;
        self.saved = self.held.len();
        Ok(())
    }

    pub(crate) async fn attach<'a, E, F>(
        slot: &mut Option<Self>,
        backup: Backup<'a>,
        create: impl FnOnce(mpsc::Receiver<UpdatesLike>) -> F,
    ) -> Result<Listener<'a>>
    where
        F: Future<Output = std::result::Result<UpdatesReceiver, E>>,
    {
        // grammers takes its input by value before it awaits another
        // checkpoint read. Give it a disposable channel until that succeeds.
        let (tx, rx) = mpsc::channel(1);
        let inbox = slot.as_mut().ok_or(Error::Invalid("second listener"))?;
        if inbox.forwarder.is_some() {
            return Err(Error::Invalid("second listener"));
        }
        inbox.finish_seed().await?;
        let capture = inbox.capture.clone();
        let mut receiver = while_healthy(&capture, async {
            create(rx).await.map_err(|_| Error::Store)
        })
        .await?;
        receiver.source = Some(capture.clone());
        if inbox.store.is_some() && inbox.relay.is_none() {
            inbox.start_relay();
        }
        let queued = std::mem::take(&mut inbox.early)
            .into_iter()
            .map(|bytes| (0, bytes))
            .collect();
        let held = std::mem::take(&mut inbox.held);
        let baseline = std::mem::take(&mut inbox.baseline);
        let mut live = std::mem::replace(&mut inbox.live, mpsc::channel(1).1);
        let relay = inbox.relay.clone();
        let startup = relay.clone();
        let notify = inbox.notify.clone();
        let late = inbox.late.clone();
        let store = inbox.store.clone();
        let journal = store.as_ref().map(Arc::downgrade);
        let source = capture.clone();
        inbox.forwarder = Some(tokio::spawn(async move {
            for update in held {
                if tx.send(update).await.is_err() {
                    return;
                }
            }
            if let (Some(relay), Some(weak)) = (relay, journal) {
                relay.forward(tx, weak, notify).await;
                return;
            }
            while let Some(update) = live.recv().await {
                if let Some(bytes) = baseline.covered(&update)
                    && notify.send(Ok(Wake::Memory(bytes))).await.is_err()
                {
                    return;
                }
                if tx.send(update).await.is_err() {
                    break;
                }
                source.lock().unwrap().release();
            }
        }));
        // Keep all durable tasks in the account, including after Listener
        // drops. Memory-only sessions have no store or shutdown owner.
        if store.is_none() {
            slot.take();
        }
        Ok(Listener {
            delivered: false,
            capture,
            receiver,
            backup,
            replay: store.is_some(),
            startup,
            check_writer: false,
            store,
            early: queued,
            late,
            pending: None,
            held: None,
            titles: false,
            dropped: None,
        })
    }
}

enum Wake {
    Journal,
    Memory(Vec<u8>),
}

static ENVELOPES: AtomicU64 = AtomicU64::new(1);

/// A new envelope identity. No other envelope in this process shares it.
pub fn envelope_id() -> u64 {
    ENVELOPES.fetch_add(1, Ordering::Relaxed)
}

/// Keep whole update envelopes together. A checkpoint for one message from
/// a buffered envelope could skip the rest after a crash.
pub struct Listener<'a> {
    capture: Source,
    receiver: UpdatesReceiver,
    backup: Backup<'a>,
    store: Option<Arc<Store>>,
    replay: bool,
    // Until the updates captured at startup are handled.
    startup: Option<Relay>,
    check_writer: bool,
    early: VecDeque<(i64, Vec<u8>)>,
    late: Wakes,
    pending: Option<UpdateAndPeers>,
    // The identity of `pending`, kept until ack, also across cancellation.
    held: Option<u64>,
    delivered: bool,
    /// LOG_CHAT_TITLES: name the channel of a dropped replay.
    pub titles: bool,
    /// The replay that the library dropped for `pending`.
    dropped: Option<ta_say::Dropped>,
}

impl Listener<'_> {
    /// The warning of update_state.py:131-152.
    async fn log_dropped(&self, dropped: ta_say::Dropped, chats: &[tl::enums::Chat]) {
        // The last ack stored the state from before the gap.
        let state = self.backup.session.updates_state().await;
        let state = state.unwrap_or_default();
        let (whose, before, after) = match dropped {
            ta_say::Dropped::Account(pts) => {
                let whose = "the account replay as too long".into();
                (whose, Some(state.pts), pts.to_string())
            }
            ta_say::Dropped::Channel(id) => {
                let title = chats.iter().find_map(|chat| match chat {
                    tl::enums::Chat::Channel(c) if c.id == id => Some(&c.title),
                    tl::enums::Chat::ChannelForbidden(c) if c.id == id => Some(&c.title),
                    _ => None,
                });
                let config = json!({ "log_chat_titles": self.titles });
                let title = ta_messages::chat_title_for_log(&json!({ "title": title }), &config);
                let marked = ta_messages::chat_id_for_log(&json!(-1_000_000_000_000 - id), &config);
                let saved = state.channels.iter().find(|c| c.id == id);
                let whose = format!("a channel's replay as too long{title}{marked}");
                // The record has the end only among texts, so it stays unknown.
                (whose, saved.map(|c| c.pts), "?".into())
            }
        };
        let before = before.filter(|&pts| pts != 0);
        let before = before.map_or("?".into(), |pts| pts.to_string());
        ta_say::say!(
            Warn,
            "update_state",
            "Telegram dropped {whose} (pts {before}→{after}); new messages arrive with the next backup; edits and deletions in the gap only with SYNC_DELETIONS_EDITS=true within SYNC_DELETIONS_EDITS_DAYS; a message posted and deleted in the gap is lost"
        );
    }

    /// Repeats the current batch until ack succeeds, including after cancellation.
    pub async fn batch(&mut self) -> Result<&UpdateAndPeers> {
        if !self.delivered {
            let capture = self.capture.clone();
            while_healthy(&capture, self.prepare()).await?;
            self.delivered = true;
        }
        Ok(self.pending.as_ref().unwrap())
    }

    async fn prepare(&mut self) -> Result<()> {
        let mut attempts = self.backup.retry.attempts(Call::Named("get_difference"));
        while self.pending.is_none() {
            // Read one row at a time. Keep a failed read retryable and avoid
            // an extra SQLite query on ordinary live batches once drained.
            if (self.replay || self.startup.is_some()) && self.early.is_empty() {
                let store = self.store.as_ref().ok_or(Error::Store)?;
                // Look at the writer first: its last row is then in the journal.
                let captured = match &self.startup {
                    Some(relay) => relay.capture.lock().unwrap().caught_up()?,
                    None => None,
                };
                match store.pending().await.map_err(|_| Error::Store)? {
                    Some(row) => self.early.push_back(row),
                    None => {
                        // A wake describes a past write attempt. Check the
                        // writer only after replaying every committed row.
                        self.replay = false;
                        // The caller has stored every captured update. A crash
                        // from here on resumes at the saved positions.
                        if let (Some(relay), Some(captured)) = (self.startup.clone(), captured)
                            && let Ok(intake) = relay.intake.try_lock()
                            // An update can arrive during the read above. The
                            // writer cannot take another one under this lock.
                            && relay.capture.lock().unwrap().caught_up()? == Some(captured)
                        {
                            let account = intake.heads.account > 0;
                            let done = store.finish_startup(account, []).await;
                            done.map_err(|_| Error::Store)?;
                            self.startup = None;
                        }
                        if std::mem::take(&mut self.check_writer)
                            && self.capture.lock().unwrap().blocked
                        {
                            return Err(Error::Store);
                        }
                    }
                }
            }
            if let Some((_, bytes)) = self.early.front() {
                self.pending = Some(decode(bytes)?);
                break;
            }
            // A covered deletion must wake a listener waiting in next(), even
            // when grammers suppresses the only event on the live connection.
            let mut next = pin!(self.receiver.next());
            let mut late = self.late.lock().await;
            // The account's mark can wait for the writer. On a quiet account
            // nothing else wakes this loop once it is done.
            let mut check = tokio::time::interval(std::time::Duration::from_secs(1));
            check.reset();
            let result = poll_fn(|cx| {
                while let Some(relay) = &self.startup
                    && check.poll_tick(cx).is_ready()
                {
                    if matches!(relay.capture.lock().unwrap().caught_up(), Ok(Some(_)))
                        && relay.intake.try_lock().is_ok()
                    {
                        return Poll::Ready(Ok(Some(Ok(Wake::Journal))));
                    }
                }
                if let Poll::Ready(Some(item)) = late.poll_recv(cx) {
                    return Poll::Ready(Ok(Some(item)));
                }
                next.as_mut().poll(cx).map(|result| {
                    result.map(|batch| {
                        self.pending = Some(batch);
                        self.dropped = ta_say::dropped_replay();
                        None
                    })
                })
            })
            .await;
            drop(late);
            match result {
                Ok(Some(item)) => {
                    // A successful retry can be coalesced with the error
                    // signal. Always rescan before the next live read.
                    self.replay = self.store.is_some();
                    match item {
                        Ok(Wake::Memory(bytes)) => self.early.push_back((0, bytes)),
                        Ok(Wake::Journal) | Err(Error::Store) => self.check_writer = true,
                        Err(error) => return Err(error),
                    }
                }
                Ok(None) => attempts.answered(),
                Err(error) => {
                    attempts.because(self.backup.cause(&error));
                    let error = self.backup.read_error(error);
                    let lost = matches!(error, Error::Disconnected);
                    attempts.wait(error, lost).await?;
                }
            }
        }
        self.held.get_or_insert_with(envelope_id);
        let batch = self.pending.as_ref().unwrap();
        if let Some(dropped) = self.dropped {
            self.log_dropped(dropped, &batch.2).await;
            self.dropped = None;
        }
        self.backup.cache(&batch.1, &batch.2).await
    }

    /// The identity of the batch last returned, the same on every repeat of
    /// it until ack. Zero before the first batch.
    pub fn pending_id(&self) -> u64 {
        self.held.unwrap_or(0)
    }

    /// Call only after all effects of the current batch have been committed.
    pub async fn ack(&mut self) -> Result<()> {
        if !self.delivered {
            return Err(Error::Invalid("no pending batch"));
        }
        if let Some((id, _)) = self.early.front() {
            if let Some(store) = &self.store {
                store.acknowledge(*id).await.map_err(|_| Error::Store)?;
            }
            self.early.pop_front();
        } else {
            self.receiver
                .sync_update_state()
                .await
                .map_err(|_| Error::Store)?;
        }
        self.pending = None;
        self.held = None;
        self.delivered = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Retry, Wire, store};
    use grammers_client::sender::{SenderPool, UpdatesConfiguration};
    use grammers_session::{
        BoxFuture,
        storages::erase,
        types::{PeerAuth, PeerInfo},
    };
    use std::time::Duration;

    struct Head;
    impl Wire for Head {
        fn send(&self, _: i32, _: Vec<u8>) -> BoxFuture<'_, grammers_client::Result<Vec<u8>>> {
            let reply = tl::enums::updates::State::State(types::updates::State {
                pts: 42,
                qts: 0,
                date: 123,
                seq: 19,
                unread_count: 0,
            });
            Box::pin(std::future::ready(Ok(reply.to_bytes())))
        }
    }

    fn deletion(id: i32, pts: i32) -> Update {
        types::UpdateDeleteMessages {
            messages: vec![id],
            pts,
            pts_count: 1,
        }
        .into()
    }

    #[test]
    fn account_pins_at_the_checkpoint_are_journaled_but_later_pins_stay_live() {
        let heads = Baseline {
            account: 42,
            ..Default::default()
        };
        for pts in [0, 42, 43] {
            let pin = types::UpdatePinnedMessages {
                pinned: true,
                peer: PeerId::user(3).unwrap().into(),
                messages: vec![7],
                pts,
                pts_count: 1,
            };
            let short = UpdatesLike::Updates(Updates::UpdateShort(types::UpdateShort {
                update: pin.into(),
                date: 123,
            }));
            assert_eq!(heads.covered(&short).is_some(), pts == 42);
        }
    }

    fn channel_deletion(channel_id: i64, pts: i32) -> Update {
        types::UpdateDeleteChannelMessages {
            channel_id,
            messages: vec![7],
            pts,
            pts_count: 1,
        }
        .into()
    }

    fn envelope(updates: Vec<Update>) -> UpdatesLike {
        UpdatesLike::Updates(Updates::Updates(types::Updates {
            updates,
            users: vec![types::UserEmpty { id: 3 }.into()],
            chats: vec![types::ChatEmpty { id: 4 }.into()],
            date: 123,
            seq: 19,
        }))
    }

    #[test]
    fn initial_replay_orders_the_channel_read_after_creation_at_the_same_pts() {
        let new = types::UpdateNewChannelMessage {
            message: types::MessageEmpty {
                id: 7,
                peer_id: Some(PeerId::channel(2).unwrap().into()),
            }
            .into(),
            pts: 42,
            pts_count: 1,
        };
        let read = types::UpdateReadChannelInbox {
            folder_id: None,
            channel_id: 2,
            max_id: 7,
            still_unread_count: 0,
            pts: 42,
        };
        let UpdatesLike::Updates(raw) = envelope(vec![read.into(), new.into()]) else {
            unreachable!()
        };
        let (events, _, _) = decode(&raw.to_bytes()).unwrap();
        assert!(matches!(&events[0].0, Update::NewChannelMessage(_)));
        assert!(matches!(&events[1].0, Update::ReadChannelInbox(_)));
    }

    fn local_backup(session: &crate::ErasedSession) -> Backup<'_> {
        Backup {
            wire: &Head,
            session,
            retry: Retry::ONCE,
            account: None,
        }
    }

    // No yield between the successful sends and the dropped deletion.
    fn overflow(tx: &mpsc::Sender<UpdatesLike>) {
        for _ in 0..tx.max_capacity() {
            tx.try_send(envelope(vec![deletion(1, 43)])).unwrap();
        }
        assert!(matches!(
            tx.try_send(envelope(vec![deletion(2, 42), channel_deletion(2, 4)])),
            Err(mpsc::error::TrySendError::Full(_))
        ));
    }

    async fn resume_discovery(
        dir: &std::path::Path,
        fresh: bool,
    ) -> (Arc<Store>, mpsc::Sender<UpdatesLike>, Inbox) {
        let db = Arc::new(store::open(dir, fresh).await.unwrap());
        if fresh {
            db.set_update_state(UpdateState::All(UpdatesState {
                pts: 42,
                ..Default::default()
            }))
            .await
            .unwrap();
        }
        let (tx, rx) = mpsc::channel(4);
        let mut inbox = Inbox::durable(rx, db.clone());
        inbox.start_relay();
        (db, tx, inbox)
    }

    async fn reopen_and_seed(dir: &std::path::Path) -> Vec<ChannelState> {
        let (db, _tx, mut inbox) = resume_discovery(dir, false).await;
        let session = erase(db.clone());
        inbox
            .seed(
                local_backup(&*session),
                &[
                    ChannelState { id: 2, pts: 4 },
                    ChannelState { id: 3, pts: 9 },
                ],
            )
            .await
            .unwrap();
        inbox.shutdown_after(Ok(())).await.unwrap();
        db.updates_state().await.unwrap().channels
    }

    #[tokio::test]
    async fn rejected_channel_list_preserves_discovery_for_the_corrected_list() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("rejected");
        {
            let (db, tx, mut inbox) = resume_discovery(&dir, true).await;
            let session = erase(db);
            tx.try_send(envelope(vec![channel_deletion(3, 7)])).unwrap();
            let channels = [
                ChannelState { id: 2, pts: 4 },
                ChannelState { id: 3, pts: 0 },
            ];
            assert!(matches!(
                inbox.seed(local_backup(&*session), &channels).await,
                Err(Error::Invalid("channel state"))
            ));
            inbox.shutdown_after(Ok(())).await.unwrap();
        }
        assert_eq!(
            reopen_and_seed(&dir).await,
            [
                ChannelState { id: 2, pts: 4 },
                ChannelState { id: 3, pts: 6 },
            ]
        );
    }

    /// The login check of an import ends before any channel list is read.
    /// What it received must not send every channel back to its beginning.
    #[tokio::test]
    async fn a_login_check_that_received_updates_leaves_only_their_channels_behind() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("check");
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            db.begin_capture().await.unwrap();
            let session = erase(db.clone());
            let (tx, rx) = mpsc::channel(4);
            let mut inbox = Inbox::durable(rx, db);
            inbox.initialize(local_backup(&*session)).await.unwrap();
            // More than fit in memory, and the first position comes last.
            for update in [
                deletion(1, 43),
                channel_deletion(3, 8),
                channel_deletion(3, 9),
                deletion(2, 44),
                deletion(3, 45),
                channel_deletion(3, 7),
            ] {
                while tx.capacity() <= 1 {
                    tokio::task::yield_now().await;
                }
                tx.try_send(envelope(vec![update])).unwrap();
            }
            inbox.shutdown_after(Ok(())).await.unwrap();
        }
        assert_eq!(
            reopen_and_seed(&dir).await,
            [
                ChannelState { id: 2, pts: 4 },
                ChannelState { id: 3, pts: 6 },
            ]
        );
        // Private chats and basic groups still replay from the login.
        let db = store::open(&dir, false).await.unwrap();
        assert_eq!(db.updates_state().await.unwrap().pts, 42);
    }

    #[tokio::test]
    async fn a_crash_before_the_channel_list_starts_unseen_channels_at_its_heads() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("crash");
        {
            let (db, tx, inbox) = resume_discovery(&dir, true).await;
            db.set_update_state(UpdateState::Channel { id: 2, pts: 3 })
                .await
                .unwrap();
            tx.try_send(envelope(vec![deletion(1, 43)])).unwrap();
            drop(inbox);
        }
        assert_eq!(
            reopen_and_seed(&dir).await,
            [
                ChannelState { id: 2, pts: 3 },
                ChannelState { id: 3, pts: 9 },
            ]
        );
    }

    /// A full or read-only disk. The next start is the one after a crash.
    #[tokio::test]
    async fn a_stop_that_cannot_save_the_starts_leaves_a_store_like_after_a_crash() {
        use sqlx::Connection;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("disk");
        let file = sqlx::sqlite::SqliteConnectOptions::new().filename(dir.join("session.sqlite"));
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            db.set_update_state(UpdateState::Channel { id: 2, pts: 3 })
                .await
                .unwrap();
            let session = erase(db.clone());
            let (tx, rx) = mpsc::channel(4);
            let mut inbox = Inbox::durable(rx, db);
            inbox.initialize(local_backup(&*session)).await.unwrap();
            tx.try_send(envelope(vec![channel_deletion(3, 7)])).unwrap();
            let mut sql = sqlx::SqliteConnection::connect_with(&file).await.unwrap();
            sqlx::query("CREATE TRIGGER full BEFORE INSERT ON channel BEGIN SELECT RAISE(ABORT,'test'); END")
                .execute(&mut sql).await.unwrap();
            let stopped = inbox.shutdown_after(Ok(())).await;
            assert!(matches!(stopped, Err(Error::Store)));
            sqlx::query("DROP TRIGGER full")
                .execute(&mut sql)
                .await
                .unwrap();
        }
        assert_eq!(
            reopen_and_seed(&dir).await,
            [
                ChannelState { id: 2, pts: 3 },
                ChannelState { id: 3, pts: 9 },
            ]
        );
        let db = store::open(&dir, false).await.unwrap();
        assert_eq!(db.updates_state().await.unwrap().pts, 1);
    }

    /// The marks of 10.0.0 sent these channels back to their beginning.
    #[tokio::test]
    async fn a_store_with_the_marks_of_an_older_version_starts_at_the_heads() {
        let root = tempfile::tempdir().unwrap();
        for (i, pts) in [0, 42].into_iter().enumerate() {
            let dir = root.path().join(i.to_string());
            {
                let db = store::open(&dir, true).await.unwrap();
                let state = UpdatesState {
                    pts,
                    channels: vec![ChannelState { id: 2, pts: 3 }],
                    ..Default::default()
                };
                db.set_update_state(UpdateState::All(state)).await.unwrap();
                let marks = "CREATE TABLE IF NOT EXISTS seed_guard (id INTEGER PRIMARY KEY);
                    INSERT INTO seed_guard VALUES (2), (3);
                    INSERT INTO startup_guard VALUES ('discovering'), ('interrupted'), ('account')";
                sqlx::raw_sql(marks)
                    .execute(&mut *db.db.lock().await)
                    .await
                    .unwrap();
            }
            assert_eq!(
                reopen_and_seed(&dir).await,
                [
                    ChannelState { id: 2, pts: 3 },
                    ChannelState { id: 3, pts: 9 },
                ]
            );
            // The mark of the account still counts, once.
            let db = store::open(&dir, false).await.unwrap();
            assert_eq!(db.updates_state().await.unwrap().pts, 1);
            db.set_update_state(UpdateState::Primary {
                pts: 50,
                date: 1,
                seq: 0,
            })
            .await
            .unwrap();
            drop(db);
            let db = store::open(&dir, false).await.unwrap();
            assert_eq!(db.updates_state().await.unwrap().pts, 50);
        }
    }

    /// A login that ends between its first position and the channel list.
    #[tokio::test]
    async fn a_crash_after_the_first_account_position_starts_unseen_channels_at_the_heads() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("login");
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            let session = erase(db.clone());
            let (tx, rx) = mpsc::channel(4);
            let mut inbox = Inbox::durable(rx, db);
            inbox.initialize(local_backup(&*session)).await.unwrap();
            tx.try_send(envelope(vec![channel_deletion(3, 7)])).unwrap();
            drop(inbox);
        }
        // A second crash before the list changes nothing.
        drop(resume_discovery(&dir, false).await);
        assert_eq!(
            reopen_and_seed(&dir).await,
            [
                ChannelState { id: 2, pts: 4 },
                ChannelState { id: 3, pts: 9 },
            ]
        );
    }

    #[tokio::test]
    async fn unusable_heads_for_known_and_duplicate_channels_are_still_ignored() {
        let root = tempfile::tempdir().unwrap();
        let (db, _tx, mut inbox) = resume_discovery(&root.path().join("known"), true).await;
        db.set_update_state(UpdateState::Channel { id: 2, pts: 8 })
            .await
            .unwrap();
        let session = erase(db.clone());
        let channels = [
            ChannelState { id: 2, pts: 0 },
            ChannelState { id: 3, pts: 9 },
            ChannelState { id: 3, pts: 0 },
        ];
        inbox
            .seed(local_backup(&*session), &channels)
            .await
            .unwrap();
        inbox.shutdown_after(Ok(())).await.unwrap();
        assert_eq!(
            db.updates_state().await.unwrap().channels,
            [
                ChannelState { id: 2, pts: 8 },
                ChannelState { id: 3, pts: 9 },
            ]
        );
    }

    #[tokio::test]
    async fn clean_empty_shutdown_without_listening_allows_new_dialog_heads() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("empty");
        {
            let (_db, _tx, mut inbox) = resume_discovery(&dir, true).await;
            inbox.shutdown_after(Ok(())).await.unwrap();
        }
        assert_eq!(
            reopen_and_seed(&dir).await,
            [
                ChannelState { id: 2, pts: 4 },
                ChannelState { id: 3, pts: 9 },
            ]
        );
    }

    #[tokio::test]
    async fn a_loss_before_the_channel_list_keeps_the_captured_starts() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("failed");
        {
            let (_db, tx, mut inbox) = resume_discovery(&dir, true).await;
            tx.try_send(envelope(vec![channel_deletion(3, 7)])).unwrap();
            let relay = inbox.relay.clone().unwrap();
            let received = inbox.capture.lock().unwrap().snapshot().unwrap();
            relay.wait_for(received).await.unwrap();
            inbox.capture.lock().unwrap().stop();
            assert!(matches!(
                inbox.shutdown_after(Ok(())).await,
                Err(Error::Stopped)
            ));
        }
        {
            let (_db, _tx, mut inbox) = resume_discovery(&dir, false).await;
            inbox.shutdown_after(Ok(())).await.unwrap();
        }
        assert_eq!(
            reopen_and_seed(&dir).await,
            [
                ChannelState { id: 2, pts: 4 },
                ChannelState { id: 3, pts: 6 },
            ]
        );
    }

    #[tokio::test]
    async fn a_crash_before_the_account_position_starts_unseen_channels_at_the_heads() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("discovery");
        {
            let db = store::open(&dir, true).await.unwrap();
            db.set_update_state(UpdateState::Channel { id: 1, pts: 8 })
                .await
                .unwrap();
            db.begin_capture().await.unwrap();
            // Stop before GetState or the first list of channel IDs.
        }
        {
            let db = Arc::new(store::open(&dir, false).await.unwrap());
            let session = erase(db.clone());
            let (_tx, rx) = mpsc::channel(4);
            let mut inbox = Inbox::durable(rx, db);
            inbox
                .seed(
                    local_backup(&*session),
                    &[
                        ChannelState { id: 1, pts: 9 },
                        ChannelState { id: 2, pts: 4 },
                    ],
                )
                .await
                .unwrap();
            inbox.shutdown_after(Ok(())).await.unwrap();
        }
        let db = store::open(&dir, false).await.unwrap();
        let state = db.updates_state().await.unwrap();
        assert_eq!((state.pts, state.date, state.seq), (1, 1, 0));
        assert_eq!(
            state.channels,
            [
                ChannelState { id: 1, pts: 8 },
                ChannelState { id: 2, pts: 4 },
            ]
        );
    }

    #[tokio::test]
    async fn first_checkpoint_protects_both_sides_of_the_commit() {
        let root = tempfile::tempdir().unwrap();
        for lose in [false, true] {
            let dir = root.path().join(if lose { "loss" } else { "saved" });
            {
                let db = Arc::new(store::open(&dir, true).await.unwrap());
                let session = erase(db.clone());
                let (tx, rx) = mpsc::channel(4);
                let mut inbox = Inbox::durable(rx, db.clone());
                let reached = Arc::new(Notify::new());
                let resume = Arc::new(Notify::new());
                inbox.before_checkpoint = Some((reached.clone(), resume.clone()));
                let capture = inbox.capture.clone();
                let (result, ()) = tokio::join!(inbox.initialize(local_backup(&*session)), async {
                    reached.notified().await;
                    if lose {
                        capture.lock().unwrap().remaining = 0;
                    }
                    tx.try_send(envelope(vec![deletion(1, 42)])).unwrap();
                    resume.notify_one();
                });
                assert_eq!(db.updates_state().await.unwrap().pts, 42);
                if lose {
                    assert!(matches!(result, Err(Error::Stopped)));
                    assert!(matches!(
                        inbox.shutdown_after(Ok(())).await,
                        Err(Error::Stopped)
                    ));
                } else {
                    result.unwrap();
                    assert!(db.pending().await.unwrap().is_some());
                    inbox.shutdown_after(Ok(())).await.unwrap();
                }
            }
            let db = store::open(&dir, false).await.unwrap();
            assert_eq!(
                db.updates_state().await.unwrap().pts,
                if lose { 1 } else { 42 }
            );
            assert_eq!(db.pending().await.unwrap().is_none(), lose);
        }
    }

    #[tokio::test]
    async fn loss_wakes_pending_attach_and_rewinds_only_the_account() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("attach");
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            let session = erase(db.clone());
            let backup = local_backup(&*session);
            let (tx, rx) = mpsc::channel(2);
            let mut inbox = Inbox::durable(rx, db);
            inbox.initialize(backup).await.unwrap();
            inbox
                .seed(backup, &[ChannelState { id: 2, pts: 4 }])
                .await
                .unwrap();
            let mut slot = Some(inbox);
            let started = Notify::new();
            let (result, ()) = tokio::join!(
                tokio::time::timeout(
                    Duration::from_secs(5),
                    Inbox::attach(&mut slot, backup, |_| {
                        started.notify_one();
                        std::future::pending::<std::result::Result<UpdatesReceiver, ()>>()
                    })
                ),
                async {
                    started.notified().await;
                    overflow(&tx);
                }
            );
            assert!(matches!(result.unwrap(), Err(Error::Stopped)));
            assert!(matches!(
                slot.as_mut().unwrap().shutdown_after(Ok(())).await,
                Err(Error::Stopped)
            ));
        }
        let db = store::open(&dir, false).await.unwrap();
        let state = db.updates_state().await.unwrap();
        assert_eq!(state.pts, 1);
        assert_eq!(state.channels, [ChannelState { id: 2, pts: 4 }]);
    }

    #[tokio::test]
    async fn waiting_batch_wakes_on_loss_without_a_journal_row() {
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(store::open(&root.path().join("wait"), true).await.unwrap());
        let pool = SenderPool::new(db.clone(), 1);
        let session = pool.handle.session;
        let (tx, rx) = mpsc::channel(2);
        let mut inbox = Inbox::durable(rx, db);
        inbox.start_relay();
        let mut slot = Some(inbox);
        let mut listener = Inbox::attach(&mut slot, local_backup(&*session), |rx| {
            UpdatesReceiver::create(
                pool.handle.thin,
                session.clone(),
                rx,
                UpdatesConfiguration { catch_up: true },
            )
        })
        .await
        .unwrap();
        // Prevent both forwarding and journal writes. Only the loss
        // notification can wake next() while the runner is held idle.
        let relay = slot.as_ref().unwrap().relay.as_ref().unwrap();
        let _blocked = relay.intake.lock().await;
        listener.replay = false;
        let (result, ()) = tokio::join!(
            biased;
            tokio::time::timeout(Duration::from_secs(5), listener.batch()),
            async { overflow(&tx) }
        );
        assert!(matches!(result.unwrap(), Err(Error::Stopped)));
        drop(pool.runner);
    }

    #[tokio::test]
    async fn shutdown_joins_spill_and_drains_after_listener_drop() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("attached");
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            let pool = SenderPool::new(db.clone(), 1);
            let session = pool.handle.session;
            let backup = local_backup(&*session);
            let (tx, rx) = mpsc::channel(4);
            let mut inbox = Inbox::durable(rx, db.clone());
            inbox.initialize(backup).await.unwrap();
            let reached = Arc::new(Notify::new());
            let resume = Arc::new(Notify::new());
            let relay = inbox.relay.as_mut().unwrap();
            relay.reading_spill = Some((reached.clone(), resume.clone()));
            // Replace one charged original with its actual SQLite spill.
            tx.try_send(envelope(vec![deletion(1, 43)])).unwrap();
            relay.wait_for(1).await.unwrap();
            {
                let mut intake = relay.intake.lock().await;
                let Original::Memory(original) = intake.queue.pop_front().unwrap() else {
                    unreachable!()
                };
                let UpdatesLike::Updates(raw) = *original else {
                    unreachable!()
                };
                intake
                    .queue
                    .push_back(Original::Spilled(db.spill(&raw.to_bytes()).await.unwrap()));
            }
            let mut slot = Some(inbox);
            let listener = Inbox::attach(&mut slot, backup, |rx| {
                UpdatesReceiver::create(
                    pool.handle.thin,
                    session.clone(),
                    rx,
                    UpdatesConfiguration { catch_up: true },
                )
            })
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(5), reached.notified())
                .await
                .unwrap();
            drop(listener);
            tx.try_send(envelope(vec![deletion(2, 42)])).unwrap();
            {
                let notify = slot.as_ref().unwrap().notify.clone();
                let mut shutdown = pin!(slot.as_mut().unwrap().shutdown_after(Ok(())));
                tokio::select! {
                    biased;
                    _ = &mut shutdown => panic!("spill still holds the store"),
                    result = tokio::time::timeout(Duration::from_secs(5), notify.closed()) => result.unwrap(),
                }
                resume.notify_one();
                tokio::time::timeout(Duration::from_secs(5), shutdown)
                    .await
                    .unwrap()
                    .unwrap();
            }
            assert!(
                slot.as_ref()
                    .unwrap()
                    .forwarder
                    .as_ref()
                    .unwrap()
                    .is_finished()
            );
            drop(pool.runner);
        }
        let db = store::open(&dir, false).await.unwrap();
        assert_eq!(db.updates_state().await.unwrap().pts, 42);
        assert!(db.pending().await.unwrap().is_some());
    }

    /// Nobody stored what the listener took. A later update of the same new
    /// channel gives no start, because that would skip it for good.
    #[tokio::test]
    async fn a_listener_that_stops_before_ack_leaves_no_start_behind() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("unacknowledged");
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            let session = erase(db.clone());
            let backup = local_backup(&*session);
            let (tx, rx) = mpsc::channel(8);
            let mut inbox = Inbox::durable(rx, db);
            inbox.initialize(backup).await.unwrap();
            let relay = inbox.relay.clone().unwrap();
            // The listener takes the first one. At most two more leave the queue.
            for pts in 7..=10 {
                let update = channel_deletion(3, pts);
                let short = types::UpdateShort { update, date: 123 };
                tx.try_send(UpdatesLike::Updates(short.into())).unwrap();
            }
            relay.wait_for(4).await.unwrap();
            let mut slot = Some(inbox);
            let mut listener = Inbox::attach(&mut slot, backup, |rx| {
                let wire = NothingMissed(Arc::default());
                let config = UpdatesConfiguration { catch_up: true };
                UpdatesReceiver::create(wire, session.clone(), rx, config)
            })
            .await
            .unwrap();
            loop {
                let batch = tokio::time::timeout(Duration::from_secs(60), listener.batch());
                if let Some((update, _)) = batch.await.unwrap().unwrap().0.first() {
                    assert!(matches!(update, Update::DeleteChannelMessages(d) if d.pts == 7));
                    break;
                }
                listener.ack().await.unwrap();
            }
            drop(listener);
            let stopped = slot.as_mut().unwrap().shutdown_after(Ok(()));
            stopped.await.unwrap();
            assert!(!relay.intake.lock().await.queue.is_empty());
        }
        let db = store::open(&dir, false).await.unwrap();
        assert_eq!(db.updates_state().await.unwrap().channels, []);
    }

    #[tokio::test]
    async fn cancelled_drain_rewinds_only_the_account() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cancel-drain");
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            let session = erase(db.clone());
            let backup = local_backup(&*session);
            let (tx, rx) = mpsc::channel(4);
            let mut inbox = Inbox::durable(rx, db);
            inbox.initialize(backup).await.unwrap();
            inbox
                .seed(backup, &[ChannelState { id: 2, pts: 4 }])
                .await
                .unwrap();
            let relay = inbox.relay.as_ref().unwrap().clone();
            let _blocked = relay.intake.lock().await;
            tx.try_send(envelope(vec![deletion(1, 42), channel_deletion(2, 4)]))
                .unwrap();
            tokio::select! {
                biased;
                _ = inbox.shutdown_after(Ok(())) => panic!("writer still blocked"),
                _ = std::future::ready(()) => {}
            }
            assert_eq!(relay.capture.lock().unwrap().written, 0);
            // Dropping the consuming shutdown future drops the inbox.
            drop(inbox);
        }
        let db = store::open(&dir, false).await.unwrap();
        let state = db.updates_state().await.unwrap();
        assert_eq!(state.pts, 1);
        assert_eq!(state.channels, [ChannelState { id: 2, pts: 4 }]);
    }

    #[tokio::test]
    async fn blocked_shutdown_reports_failure_and_keeps_recovery_point() {
        use sqlx::Connection;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("write-error");
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            let session = erase(db.clone());
            let (tx, rx) = mpsc::channel(4);
            let mut inbox = Inbox::durable(rx, db);
            inbox.initialize(local_backup(&*session)).await.unwrap();
            let mut sql = sqlx::SqliteConnection::connect_with(
                &sqlx::sqlite::SqliteConnectOptions::new().filename(dir.join("session.sqlite")),
            )
            .await
            .unwrap();
            sqlx::query("CREATE TRIGGER blocked BEFORE INSERT ON startup BEGIN SELECT RAISE(ABORT,'test'); END")
                .execute(&mut sql).await.unwrap();
            tx.try_send(envelope(vec![deletion(1, 42)])).unwrap();
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(5), inbox.shutdown_after(Ok(())))
                    .await
                    .unwrap(),
                Err(Error::Store)
            ));
        }
        let db = store::open(&dir, false).await.unwrap();
        assert_eq!(db.updates_state().await.unwrap().pts, 1);
    }

    #[tokio::test]
    async fn byte_exhaustion_during_a_write_retry_stops_even_with_a_coalesced_wake() {
        use sqlx::Connection;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("overload");
        let db = Arc::new(store::open(&dir, true).await.unwrap());
        let session = erase(db.clone());
        let backup = Backup {
            wire: &Head,
            session: &*session,
            retry: Retry::ONCE,
            account: None,
        };
        let (tx, rx) = mpsc::channel(16);
        let mut inbox = Inbox::durable(rx, db.clone());
        inbox.initialize(backup).await.unwrap();
        let mut sql = sqlx::SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new().filename(dir.join("session.sqlite")),
        )
        .await
        .unwrap();
        sqlx::query(
            "CREATE TRIGGER blocked BEFORE INSERT ON startup BEGIN SELECT RAISE(ABORT,'test'); END",
        )
        .execute(&mut sql)
        .await
        .unwrap();
        tx.try_send(envelope(vec![deletion(1, 42)])).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !inbox.capture.lock().unwrap().blocked {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // Leave room for a slot but no payload. The previous error occupies
        // the sole wake slot. No amount of free sender capacity can help.
        inbox.capture.lock().unwrap().remaining = SLOT_BYTES;
        tx.try_send(envelope(vec![channel_deletion(2, 4)])).unwrap();
        tokio::time::timeout(Duration::from_secs(5), tx.closed())
            .await
            .unwrap();
        assert_eq!(inbox.capture.lock().unwrap().charges.len(), 1);
        assert!(matches!(
            inbox.seed(backup, &[ChannelState { id: 2, pts: 4 }]).await,
            Err(Error::Stopped)
        ));
        assert!(matches!(inbox.seed(backup, &[]).await, Err(Error::Stopped)));
        assert!(db.updates_state().await.unwrap().channels.is_empty());
        assert!(matches!(
            inbox.shutdown_after(Ok(())).await,
            Err(Error::Stopped)
        ));
    }

    // Pause the real commit worker while it still owns the intake mutex.
    // The pump remains independent and can accept sends at this boundary.
    async fn paused_seed(db: &Arc<Store>, inbox: &mut Inbox) -> Arc<Notify> {
        db.set_update_state(UpdateState::All(UpdatesState {
            pts: 42,
            channels: vec![ChannelState { id: 1, pts: 8 }],
            ..Default::default()
        }))
        .await
        .unwrap();
        let reached = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        inbox.start_relay();
        let mut relay = inbox.relay.as_ref().unwrap().clone();
        relay.after_commit = Some((reached.clone(), resume.clone()));
        inbox.commit = Some(start_commit(db, &[ChannelState { id: 2, pts: 4 }], relay));
        tokio::time::timeout(Duration::from_secs(5), reached.notified())
            .await
            .unwrap();
        resume
    }

    #[tokio::test]
    async fn restart_after_checkpoint_before_journal_wake_keeps_the_new_heads() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("interrupted");
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            db.set_update_state(UpdateState::Channel { id: 1, pts: 8 })
                .await
                .unwrap();
            let (tx, rx) = mpsc::channel(8);
            let mut inbox = Inbox::durable(rx, db.clone());
            tx.try_send(envelope(vec![channel_deletion(2, 3)])).unwrap();
            let _resume = paused_seed(&db, &mut inbox).await;
            tx.try_send(envelope(vec![channel_deletion(2, 4)])).unwrap();
            assert_eq!(inbox.capture.lock().unwrap().snapshot().unwrap(), 2);
            assert!(inbox.late.lock().await.try_recv().is_err());
            // Model a process stop. Neither the relay nor the seed can
            // finish the handoff after this point.
            let writer = inbox.writer.take().unwrap();
            writer.abort();
            let _ = writer.await;
            let seed = inbox.commit.take().unwrap();
            seed.abort();
            let _ = seed.await;
        }
        let db = store::open(&dir, false).await.unwrap();
        let state = db.updates_state().await.unwrap();
        assert_eq!(state.pts, 42);
        assert_eq!(
            state.channels,
            [
                ChannelState { id: 1, pts: 8 },
                ChannelState { id: 2, pts: 4 }
            ]
        );
        let (_, bytes) = db.pending().await.unwrap().unwrap();
        assert!(
            matches!(&decode(&bytes).unwrap().0[0].0, Update::DeleteChannelMessages(u) if u.pts == 3)
        );
    }

    #[tokio::test]
    async fn failed_journal_after_commit_keeps_the_handoff_retryable() {
        use sqlx::Connection;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("handoff");
        let db = Arc::new(store::open(&dir, true).await.unwrap());
        let pool = SenderPool::new(db.clone(), 1);
        let session = pool.handle.session;
        let backup = local_backup(&*session);
        let (tx, rx) = mpsc::channel(8);
        let mut inbox = Inbox::durable(rx, db.clone());
        let resume = paused_seed(&db, &mut inbox).await;
        let mut sql = sqlx::SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new().filename(dir.join("session.sqlite")),
        )
        .await
        .unwrap();
        sqlx::query(
            "CREATE TRIGGER blocked BEFORE INSERT ON startup BEGIN SELECT RAISE(ABORT,'test'); END",
        )
        .execute(&mut sql)
        .await
        .unwrap();
        tx.try_send(envelope(vec![channel_deletion(2, 4)])).unwrap();
        resume.notify_one();
        let deadline = Duration::from_secs(5);
        assert!(matches!(
            tokio::time::timeout(deadline, inbox.finish_seed())
                .await
                .unwrap(),
            Err(Error::Store)
        ));
        assert_eq!(inbox.through_commit, Some(1));
        assert!(matches!(inbox.seed(backup, &[]).await, Err(Error::Store)));
        inbox.check().unwrap();
        sqlx::query("DROP TRIGGER blocked")
            .execute(&mut sql)
            .await
            .unwrap();
        tokio::time::timeout(deadline, async {
            loop {
                match inbox.seed(backup, &[]).await {
                    Ok(()) => break,
                    Err(Error::Store) => tokio::time::sleep(Duration::from_millis(10)).await,
                    Err(error) => panic!("{error:?}"),
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(inbox.through_commit, None);
        assert_eq!(db.updates_state().await.unwrap().channels[1].pts, 4);
        // The one-slot queue still holds the failure from before the retry.
        // Consume the durable row, then use a second covered event to prove
        // the stale error neither escapes nor hides a later notification.
        assert_eq!(inbox.late.lock().await.len(), 1);
        let mut slot = Some(inbox);
        let mut listener = Inbox::attach(&mut slot, backup, |rx| {
            UpdatesReceiver::create(
                pool.handle.thin,
                session.clone(),
                rx,
                UpdatesConfiguration { catch_up: true },
            )
        })
        .await
        .unwrap();
        let first = tokio::time::timeout(deadline, listener.batch())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(&first.0[0].0,Update::DeleteChannelMessages(d) if d.pts==4));
        listener.ack().await.unwrap();
        let next = listener.batch();
        tokio::pin!(next);
        tokio::select! {
            biased;
            result = &mut next => panic!("stale wake returned before the next update: {:?}", result.err()),
            _ = std::future::ready(()) => {}
        }
        tx.try_send(envelope(vec![channel_deletion(2, 3)])).unwrap();
        let second = tokio::time::timeout(deadline, next).await.unwrap().unwrap();
        assert!(matches!(&second.0[0].0,Update::DeleteChannelMessages(d) if d.pts==3));
    }

    #[tokio::test]
    async fn post_snapshot_sender_loss_keeps_the_new_heads() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("lost");
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            let (tx, rx) = mpsc::channel(2);
            let mut inbox = Inbox::durable(rx, db.clone());
            let resume = paused_seed(&db, &mut inbox).await;
            for pts in [5, 6] {
                tx.try_send(envelope(vec![channel_deletion(2, pts)]))
                    .unwrap();
            }
            assert!(matches!(
                tx.try_send(envelope(vec![channel_deletion(2, 4)])),
                Err(mpsc::error::TrySendError::Full(_))
            ));
            // Drain the sender first. The loss must remain visible.
            tokio::time::timeout(Duration::from_secs(5), async {
                while tx.capacity() != tx.max_capacity() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            resume.notify_one();
            assert!(matches!(inbox.finish_seed().await, Err(Error::Stopped)));
            assert_eq!(db.updates_state().await.unwrap().channels[1].pts, 4);
            assert!(matches!(
                inbox.shutdown_after(Ok(())).await,
                Err(Error::Stopped)
            ));
        }
        let db = store::open(&dir, false).await.unwrap();
        assert_eq!(db.updates_state().await.unwrap().channels[1].pts, 4);
    }

    #[tokio::test]
    async fn shutdown_joins_cancelled_seed_and_reopens_with_the_durable_tail() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("shutdown");
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            let (tx, rx) = mpsc::channel(8);
            let mut inbox = Inbox::durable(rx, db.clone());
            let resume = paused_seed(&db, &mut inbox).await;
            tx.try_send(envelope(vec![channel_deletion(2, 4)])).unwrap();
            drop(db);
            let shutdown = inbox.shutdown_after(Ok(()));
            tokio::pin!(shutdown);
            tokio::select! {
                biased;
                _ = &mut shutdown => panic!("seed still holds the lease"),
                _ = std::future::ready(()) => {}
            }
            resume.notify_one();
            tokio::time::timeout(Duration::from_secs(5), shutdown)
                .await
                .unwrap()
                .unwrap();
        }
        let db = store::open(&dir, false).await.unwrap();
        assert_eq!(db.updates_state().await.unwrap().channels[1].pts, 4);
        let (_, bytes) = db.pending().await.unwrap().unwrap();
        assert!(
            matches!(&decode(&bytes).unwrap().0[0].0, Update::DeleteChannelMessages(u) if u.pts == 4)
        );
    }

    #[test]
    fn selected_deletions_with_a_gap_keep_both_events_and_peers() {
        let heads = Baseline {
            account: 42,
            ..Default::default()
        };
        let full = envelope(vec![
            deletion(3, 42),
            channel_deletion(2, 41),
            deletion(1, 40),
        ]);
        let (events, users, chats) = decode(&heads.covered(&full).unwrap()).unwrap();
        assert_eq!((events.len(), users.len(), chats.len()), (2, 1, 1));
        for (index, id) in [1, 3].into_iter().enumerate() {
            assert!(matches!(classify(&events[index].0), Event::Delete {ids,..} if ids==[id]));
        }
    }

    #[test]
    fn replay_orders_channel_creation_before_deletion_without_touching_the_original() {
        let heads = Baseline {
            account: 0,
            channels: HashMap::from([(2, 42)]),
        };
        let new = types::UpdateNewChannelMessage {
            message: types::MessageEmpty {
                id: 7,
                peer_id: Some(PeerId::channel(2).unwrap().into()),
            }
            .into(),
            pts: 41,
            pts_count: 1,
        };
        let original = envelope(vec![channel_deletion(2, 42), new.into()]);
        let (events, users, chats) = decode(&heads.covered(&original).unwrap()).unwrap();
        assert_eq!((events.len(), users.len(), chats.len()), (2, 1, 1));
        assert!(matches!(classify(&events[0].0), Event::New(m) if m.id() == 7));
        assert!(matches!(
            classify(&events[1].0),
            Event::Delete { ids: [7], .. }
        ));
        assert!(matches!(original, UpdatesLike::Updates(Updates::Updates(u))
            if matches!(u.updates[0], Update::DeleteChannelMessages(_))));
    }

    #[tokio::test]
    async fn late_short_edit_at_the_head_is_durable_but_a_newer_edit_is_live_only() {
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(store::open(&root.path().join("edits"), true).await.unwrap());
        let session = erase(db.clone());
        let backup = Backup {
            wire: &Head,
            session: &*session,
            retry: Retry::ONCE,
            account: None,
        };
        let (tx, rx) = mpsc::channel(4);
        let mut inbox = Inbox::durable(rx, db.clone());
        inbox.initialize(backup).await.unwrap();
        for pts in [42, 43] {
            let edit = types::UpdateEditMessage {
                message: types::MessageEmpty {
                    id: 7,
                    peer_id: None,
                }
                .into(),
                pts,
                pts_count: 1,
            };
            tx.try_send(UpdatesLike::Updates(
                types::UpdateShort {
                    update: edit.into(),
                    date: 123,
                }
                .into(),
            ))
            .unwrap();
        }
        let relay = inbox.relay.as_ref().unwrap();
        tokio::time::timeout(Duration::from_secs(5), relay.wait_for(2))
            .await
            .unwrap()
            .unwrap();
        let (id, bytes) = db.pending().await.unwrap().unwrap();
        let batch = decode(&bytes).unwrap();
        assert!(matches!(&batch.0[0].0, Update::EditMessage(e) if e.pts == 42));
        db.acknowledge(id).await.unwrap();
        assert!(db.pending().await.unwrap().is_none());
    }

    // Model a sender which cannot block on a full updates queue. Keep one
    // slot free so the test can distinguish progress from possible loss.
    async fn burst(tx: &mpsc::Sender<UpdatesLike>, event: impl Fn(i32) -> Update) {
        for id in 1..=1025 {
            while tx.capacity() <= 1 {
                tokio::task::yield_now().await;
            }
            tx.try_send(envelope(vec![event(id)])).unwrap();
        }
    }

    struct BusyHead(mpsc::Sender<UpdatesLike>);
    impl Wire for BusyHead {
        fn send(&self, dc: i32, body: Vec<u8>) -> BoxFuture<'_, grammers_client::Result<Vec<u8>>> {
            Box::pin(async move {
                burst(&self.0, |id| deletion(id, 42)).await;
                Head.send(dc, body).await
            })
        }
    }

    #[tokio::test]
    async fn capture_runs_during_get_state_and_before_resumed_channel_seed() {
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(store::open(&root.path().join("heads"), true).await.unwrap());
        let session = erase(db.clone());
        let (tx, rx) = mpsc::channel(16);
        let head = BusyHead(tx);
        let backup = Backup {
            wire: &head,
            session: &*session,
            retry: Retry::ONCE,
            account: None,
        };
        let mut inbox = Inbox::durable(rx, db.clone());
        let deadline = Duration::from_secs(10);
        tokio::time::timeout(deadline, inbox.initialize(backup))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(db.updates_state().await.unwrap().pts, 42);
        let (_, bytes) = db.pending().await.unwrap().unwrap();
        assert!(matches!(
            classify(&decode(&bytes).unwrap().0[0].0),
            Event::Delete { ids: [1], .. }
        ));
        // All account rows must already be in the same commit as the head.
        let mut sql = <sqlx::SqliteConnection as sqlx::Connection>::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new()
                .filename(root.path().join("heads/session.sqlite")),
        )
        .await
        .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM startup")
            .fetch_one(&mut sql)
            .await
            .unwrap();
        assert_eq!(count, 1025);
        drop(inbox);

        let (tx, rx) = mpsc::channel(16);
        let mut resumed = Inbox::durable(rx, db.clone());
        resumed.start_relay();
        tokio::time::timeout(deadline, async {
            burst(&tx, |id| channel_deletion(2, id)).await;
            resumed
                .seed(backup, &[ChannelState { id: 2, pts: 1025 }])
                .await
                .unwrap();
        })
        .await
        .unwrap();
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM startup")
            .fetch_one(&mut sql)
            .await
            .unwrap();
        assert_eq!(total - count, 1025);
        let last: Vec<u8> =
            sqlx::query_scalar("SELECT envelope FROM startup ORDER BY id DESC LIMIT 1")
                .fetch_one(&mut sql)
                .await
                .unwrap();
        assert!(
            matches!(&decode(&last).unwrap().0[0].0, Update::DeleteChannelMessages(d) if d.pts == 1025)
        );
    }

    #[tokio::test]
    async fn a_full_sender_queue_invalidates_both_sampled_heads_even_after_drain() {
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(store::open(&root.path().join("full"), true).await.unwrap());
        let session = erase(db.clone());
        let backup = Backup {
            wire: &Head,
            session: &*session,
            retry: Retry::ONCE,
            account: None,
        };
        let (tx, rx) = mpsc::channel(2);
        let mut inbox = Inbox::durable(rx, db.clone());
        for id in 1..=2 {
            tx.try_send(envelope(vec![deletion(id, 42)])).unwrap();
        }
        assert!(matches!(
            tx.try_send(envelope(vec![deletion(3, 42)])),
            Err(mpsc::error::TrySendError::Full(_))
        ));
        tokio::time::timeout(Duration::from_secs(5), async {
            while tx.capacity() != tx.max_capacity() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(
            inbox.initialize(backup).await,
            Err(Error::Stopped)
        ));
        assert!(matches!(
            inbox.seed(backup, &[ChannelState { id: 2, pts: 42 }]).await,
            Err(Error::Stopped)
        ));
        let state = db.updates_state().await.unwrap();
        assert_eq!(state.pts, 0);
        assert!(state.channels.is_empty());
        assert!(matches!(
            inbox.shutdown_after(Ok(())).await,
            Err(Error::Stopped)
        ));
        drop(inbox);
        drop(session);
        drop(db);
        let reopened = store::open(&root.path().join("full"), false).await.unwrap();
        let state = reopened.updates_state().await.unwrap();
        assert_eq!(state.pts, 1);
        assert!(state.channels.is_empty());
    }

    #[tokio::test]
    async fn retry_drains_a_burst_without_releasing_any_original_ahead_of_the_write() {
        use sqlx::Connection;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("retry");
        let db = Arc::new(store::open(&dir, true).await.unwrap());
        let session = erase(db.clone());
        let backup = Backup {
            wire: &Head,
            session: &*session,
            retry: Retry::ONCE,
            account: None,
        };
        let (tx, rx) = mpsc::channel(1024);
        let mut inbox = Inbox::durable(rx, db.clone());
        inbox.initialize(backup).await.unwrap();
        let mut sql = sqlx::SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new().filename(dir.join("session.sqlite")),
        )
        .await
        .unwrap();
        sqlx::query(
            "CREATE TRIGGER blocked BEFORE INSERT ON startup BEGIN SELECT RAISE(ABORT,'test'); END",
        )
        .execute(&mut sql)
        .await
        .unwrap();
        let (send, mut receive) = mpsc::channel(1);
        let relay = inbox.relay.take().unwrap();
        let forward = tokio::spawn(relay.forward(send, Arc::downgrade(&db), inbox.notify.clone()));
        let deadline = Duration::from_secs(10);
        tx.try_send(envelope(vec![deletion(0, 42)])).unwrap();
        assert!(matches!(
            tokio::time::timeout(deadline, inbox.late.lock().await.recv())
                .await
                .unwrap(),
            Some(Err(Error::Store))
        ));
        tokio::time::timeout(
            deadline,
            burst(&tx, |id| deletion(id, if id == 1025 { 42 } else { 43 })),
        )
        .await
        .unwrap();
        drop(tx);
        assert!(matches!(
            receive.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(db.pending().await.unwrap().is_none());
        sqlx::query("DROP TRIGGER blocked")
            .execute(&mut sql)
            .await
            .unwrap();
        tokio::time::timeout(deadline, async {
            for id in 0..=1025 {
                let Some(UpdatesLike::Updates(Updates::Updates(u))) = receive.recv().await else {
                    panic!("expected original")
                };
                assert!(
                    matches!(classify(&u.updates[0]), Event::Delete { ids, .. } if ids == [id])
                );
            }
            forward.await.unwrap();
        })
        .await
        .unwrap();
        for expected in [0, 1025] {
            let (id, bytes) = db.pending().await.unwrap().unwrap();
            assert!(
                matches!(classify(&decode(&bytes).unwrap().0[0].0), Event::Delete { ids, .. } if ids == [expected])
            );
            db.acknowledge(id).await.unwrap();
        }
        assert!(db.pending().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn startup_replays_until_ack_including_deletions_after_the_drain() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("journal");
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            let session = erase(db.clone());
            let backup = Backup {
                wire: &Head,
                session: &*session,
                retry: Retry::ONCE,
                account: None,
            };
            let (tx, rx) = mpsc::channel(2);
            let mut inbox = Inbox::durable(rx, db.clone());
            tx.try_send(envelope(vec![deletion(7, 42)])).unwrap();
            inbox.initialize(backup).await.unwrap();
            assert_eq!(db.updates_state().await.unwrap().pts, 42);
            tx.try_send(envelope(vec![deletion(8, 42)])).unwrap();
            // No seed, attach or yield to the pump before shutdown.
            inbox.shutdown_after(Ok(())).await.unwrap();
        }
        // Stop once before the first ack, then once between the two acks.
        for (id, ack) in [(7, false), (7, true), (8, true)] {
            let db = Arc::new(store::open(&dir, false).await.unwrap());
            let pool = SenderPool::new(db.clone(), 1);
            drop(pool.runner);
            let session = pool.handle.session;
            let backup = Backup {
                wire: &Head,
                session: &*session,
                retry: Retry::ONCE,
                account: None,
            };
            let mut slot = Some(Inbox::durable(pool.updates, db));
            let mut listener = Inbox::attach(&mut slot, backup, |rx| {
                UpdatesReceiver::create(
                    pool.handle.thin,
                    session.clone(),
                    rx,
                    UpdatesConfiguration { catch_up: true },
                )
            })
            .await
            .unwrap();
            for _ in 0..2 {
                let (events, users, chats) = listener.batch().await.unwrap();
                assert_eq!((events.len(), users.len(), chats.len()), (1, 1, 1));
                assert!(
                    matches!(classify(&events[0].0), Event::Delete { channel: None, ids } if ids == [id])
                );
            }
            if ack {
                listener.ack().await.unwrap();
            }
        }
        let db = store::open(&dir, false).await.unwrap();
        assert!(db.pending().await.unwrap().is_none());
        assert_eq!(db.updates_state().await.unwrap().seq, 19);
    }

    /// update_state.py:131-152. The account record comes from the real library.
    #[tokio::test]
    async fn a_dropped_replay_gives_its_range_and_names_a_channel_only_on_request() {
        use sqlx::Connection as _;
        ta_say::log_archive("INFO");
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("long");
        let db = Arc::new(store::open(&dir, true).await.unwrap());
        let state = UpdatesState {
            pts: 42,
            channels: vec![ChannelState { id: 7, pts: 40 }],
            ..Default::default()
        };
        db.set_update_state(UpdateState::All(state.clone()))
            .await
            .unwrap();
        let pool = SenderPool::new(db.clone(), 1);
        drop(pool.runner);
        let session = pool.handle.session;
        let backup = Backup {
            wire: &Head,
            session: &*session,
            retry: Retry::ONCE,
            account: None,
        };
        let (tx, rx) = mpsc::channel(4);
        let mut slot = Some(Inbox::new(rx));
        let mut listener = Inbox::attach(&mut slot, backup, |rx| {
            let config = UpdatesConfiguration { catch_up: false };
            UpdatesReceiver::create(pool.handle.thin, session.clone(), rx, config)
        })
        .await
        .unwrap();
        let line = |text: &str| {
            format!(
                "WARNING - telegram_archive.update_state - Telegram dropped {text}; new messages arrive with the next backup; edits and deletions in the gap only with SYNC_DELETIONS_EDITS=true within SYNC_DELETIONS_EDITS_DAYS; a message posted and deleted in the gap is lost"
            )
        };
        let update = |updates, chats| {
            // No sequence number: the library must not look for a gap.
            UpdatesLike::Updates(Updates::Updates(types::Updates {
                updates,
                users: vec![],
                chats,
                date: 123,
                seq: 0,
            }))
        };
        let limit = Duration::from_secs(20);
        let log = ta_say::capture();
        let long = types::updates::DifferenceTooLong { pts: 900 };
        let _ = MessageBoxes::load(state.clone()).apply_difference(long.into());
        tx.try_send(update(vec![], vec![])).unwrap();
        for _ in 0..2 {
            let batch = tokio::time::timeout(limit, listener.batch());
            batch.await.unwrap().unwrap();
        }
        let account = line("the account replay as too long (pts 42→900)");
        assert_eq!(log.take(), [account]);
        listener.ack().await.unwrap();
        tx.try_send(update(vec![], vec![])).unwrap();
        let batch = tokio::time::timeout(limit, listener.batch());
        batch.await.unwrap().unwrap();
        assert_eq!(log.take(), Vec::<String>::new());

        let chats = [types::ChannelForbidden {
            broadcast: true,
            megagroup: false,
            monoforum: false,
            id: 7,
            access_hash: 1,
            title: "Demo \n\"News\"".into(),
            until_date: None,
        }
        .into()];
        let replay = ta_say::Dropped::Channel;
        listener.log_dropped(replay(7), &chats).await;
        listener.titles = true;
        listener.log_dropped(replay(7), &chats).await;
        listener.log_dropped(replay(8), &chats).await;
        let expected = [
            line("a channel's replay as too long (pts 40→?)"),
            line("a channel's replay as too long: \"Demo 'News'\" (id -1000000000007) (pts 40→?)"),
            line("a channel's replay as too long: untitled chat (id -1000000000008) (pts ?→?)"),
        ];
        assert_eq!(log.take(), expected);

        // The store fails: the line comes on receipt, once, without its start.
        listener.ack().await.unwrap();
        let options = sqlx::sqlite::SqliteConnectOptions::new();
        let options = options.filename(dir.join("session.sqlite"));
        let mut sql = sqlx::SqliteConnection::connect_with(&options)
            .await
            .unwrap();
        let mut run = async |text: &'static str| {
            sqlx::raw_sql(text).execute(&mut sql).await.unwrap();
        };
        run("ALTER TABLE ta_session RENAME TO a; ALTER TABLE peer RENAME TO b").await;
        let long = types::updates::DifferenceTooLong { pts: 901 };
        let _ = MessageBoxes::load(state).apply_difference(long.into());
        tx.try_send(update(vec![channel_deletion(7, 41)], chats.to_vec()))
            .unwrap();
        let mut batch = async || {
            let batch = tokio::time::timeout(limit, listener.batch());
            batch.await.unwrap().map(drop)
        };
        assert!(matches!(batch().await, Err(Error::Store)));
        let account = line("the account replay as too long (pts ?→901)");
        assert_eq!(log.take(), [account]);
        assert!(matches!(batch().await, Err(Error::Store)));
        run("ALTER TABLE b RENAME TO peer").await;
        batch().await.unwrap();
        assert!(matches!(listener.ack().await, Err(Error::Store)));
        listener.batch().await.unwrap();
        assert_eq!(log.take(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn dialog_seed_journals_only_newly_covered_channel_events() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("dialogs");
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            db.set_update_state(UpdateState::All(UpdatesState {
                pts: 42,
                channels: vec![ChannelState { id: 1, pts: 2 }],
                ..Default::default()
            }))
            .await
            .unwrap();
            let session = erase(db.clone());
            let backup = Backup {
                wire: &Head,
                session: &*session,
                retry: Retry::ONCE,
                account: None,
            };
            let (tx, rx) = mpsc::channel(2);
            let mut inbox = Inbox::durable(rx, db);
            tx.try_send(envelope(vec![
                deletion(1, 42),
                channel_deletion(1, 4),
                channel_deletion(2, 4),
                channel_deletion(2, 5),
            ]))
            .unwrap();
            let channels = [
                ChannelState { id: 1, pts: 9 },
                ChannelState { id: 2, pts: 4 },
            ];
            inbox.seed(backup, &channels).await.unwrap();
            inbox.seed(backup, &channels).await.unwrap();
            let relay = inbox.relay.as_ref().unwrap();
            assert!(!relay.intake.lock().await.queue.is_empty());
            inbox.shutdown_after(Ok(())).await.unwrap();
        }
        let db = store::open(&dir, false).await.unwrap();
        assert_eq!(
            db.updates_state().await.unwrap().channels,
            [
                ChannelState { id: 1, pts: 2 },
                ChannelState { id: 2, pts: 4 },
            ]
        );
        let (id, bytes) = db.pending().await.unwrap().unwrap();
        let (events, users, chats) = decode(&bytes).unwrap();
        db.acknowledge(id).await.unwrap();
        assert!(db.pending().await.unwrap().is_none());
        assert_eq!((events.len(), users.len(), chats.len()), (1, 1, 1));
        assert!(
            matches!(&events[0].0, Update::DeleteChannelMessages(u) if u.channel_id == 2 && u.pts == 4)
        );
    }

    #[tokio::test]
    async fn late_covered_deletion_wakes_listener_and_stays_durable_until_ack() {
        let root = tempfile::tempdir().unwrap();
        let db = Arc::new(store::open(&root.path().join("live"), true).await.unwrap());
        let pool = SenderPool::new(db.clone(), 1);
        let session = pool.handle.session;
        let backup = Backup {
            wire: &Head,
            session: &*session,
            retry: Retry::ONCE,
            account: None,
        };
        let (tx, rx) = mpsc::channel(4);
        let mut inbox = Inbox::durable(rx, db.clone());
        inbox.initialize(backup).await.unwrap();
        let mut slot = Some(inbox);
        let mut listener = Inbox::attach(&mut slot, backup, |rx| {
            UpdatesReceiver::create(
                pool.handle.thin,
                session.clone(),
                rx,
                UpdatesConfiguration { catch_up: true },
            )
        })
        .await
        .unwrap();
        // Hold the runner without starting it. The only possible source is the local inbox.
        tx.try_send(envelope(vec![deletion(9, 42), deletion(10, 43)]))
            .unwrap();
        let batch = tokio::time::timeout(Duration::from_secs(5), listener.batch())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(batch.0.len(), 1);
        assert!(matches!(
            classify(&batch.0[0].0),
            Event::Delete {
                channel: None,
                ids: [9]
            }
        ));
        assert!(db.pending().await.unwrap().is_some());
        overflow(&tx);
        assert!(matches!(
            classify(&listener.batch().await.unwrap().0[0].0),
            Event::Delete { ids: [9], .. }
        ));
        listener.ack().await.unwrap();
        assert!(db.pending().await.unwrap().is_none());
        assert!(matches!(listener.batch().await, Err(Error::Stopped)));
        drop(pool.runner);
    }

    #[tokio::test]
    async fn committed_seed_is_adopted_on_retry_and_a_write_error_keeps_the_feed() {
        use sqlx::Connection;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cancelled");
        let db = Arc::new(store::open(&dir, true).await.unwrap());
        let pool = SenderPool::new(db.clone(), 1);
        let session = pool.handle.session;
        let backup = Backup {
            wire: &Head,
            session: &*session,
            retry: Retry::ONCE,
            account: None,
        };
        let (tx, rx) = mpsc::channel(2);
        let mut inbox = Inbox::durable(rx, db.clone());
        let channels = [ChannelState { id: 2, pts: 4 }];
        // Stop at the handoff used by seed, let SQLite commit and retry
        // without ever collecting the first caller's commit result.
        db.set_update_state(UpdateState::All(UpdatesState {
            pts: 42,
            ..Default::default()
        }))
        .await
        .unwrap();
        inbox.start_relay();
        let relay = inbox.relay.as_ref().unwrap().clone();
        inbox.commit = Some(start_commit(&db, &channels, relay));
        tokio::time::timeout(Duration::from_secs(5), async {
            while !inbox.commit.as_ref().unwrap().is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        inbox.seed(backup, &channels).await.unwrap();
        assert_eq!(
            inbox
                .relay
                .as_ref()
                .unwrap()
                .intake
                .lock()
                .await
                .heads
                .channels
                .get(&2),
            Some(&4)
        );
        let mut slot = Some(inbox);
        let mut listener = Inbox::attach(&mut slot, backup, |rx| {
            UpdatesReceiver::create(
                pool.handle.thin,
                session.clone(),
                rx,
                UpdatesConfiguration { catch_up: true },
            )
        })
        .await
        .unwrap();
        let mut sql = sqlx::SqliteConnection::connect_with(
            &sqlx::sqlite::SqliteConnectOptions::new().filename(dir.join("session.sqlite")),
        )
        .await
        .unwrap();
        sqlx::query(
            "CREATE TRIGGER blocked BEFORE INSERT ON startup BEGIN SELECT RAISE(ABORT,'test'); END",
        )
        .execute(&mut sql)
        .await
        .unwrap();
        tx.try_send(envelope(vec![channel_deletion(2, 4)])).unwrap();
        let deadline = Duration::from_secs(5);
        assert!(matches!(
            tokio::time::timeout(deadline, listener.batch())
                .await
                .unwrap(),
            Err(Error::Store)
        ));
        assert!(db.pending().await.unwrap().is_none());
        sqlx::query("DROP TRIGGER blocked")
            .execute(&mut sql)
            .await
            .unwrap();
        let batch = tokio::time::timeout(deadline, listener.batch())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(&batch.0[0].0,Update::DeleteChannelMessages(d) if d.pts==4));
        listener.ack().await.unwrap();
        assert!(db.pending().await.unwrap().is_none());
        drop(pool.runner);
    }
    #[tokio::test]
    async fn blocked_live_forwarding_still_journals_and_preserves_original_order() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("blocked");
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            let session = erase(db.clone());
            let backup = Backup {
                wire: &Head,
                session: &*session,
                retry: Retry::ONCE,
                account: None,
            };
            let (tx, rx) = mpsc::channel(4);
            let mut inbox = Inbox::durable(rx, db.clone());
            inbox.initialize(backup).await.unwrap();
            let deadline = Duration::from_secs(5);
            tokio::time::timeout(deadline, async {
                for id in 1..=5 {
                    while tx.capacity() <= 1 {
                        tokio::task::yield_now().await;
                    }
                    tx.send(envelope(vec![deletion(id, if id == 5 { 42 } else { 43 })]))
                        .await
                        .unwrap();
                }
                inbox.late.lock().await.recv().await.unwrap().unwrap();
            })
            .await
            .unwrap();
            drop(tx);
            let relay = inbox.relay.take().unwrap();
            let (send, mut receive) = mpsc::channel(1);
            let handle =
                tokio::spawn(relay.forward(send, Arc::downgrade(&db), inbox.notify.clone()));
            for id in 1..=5 {
                let original = tokio::time::timeout(deadline, receive.recv())
                    .await
                    .unwrap()
                    .unwrap();
                let UpdatesLike::Updates(raw) = original else {
                    panic!("expected original")
                };
                let (events, users, chats) = decode(&raw.to_bytes()).unwrap();
                assert_eq!((events.len(), users.len(), chats.len()), (1, 1, 1));
                assert!(matches!(classify(&events[0].0), Event::Delete { ids, .. } if ids == [id]));
            }
            tokio::time::timeout(deadline, handle)
                .await
                .unwrap()
                .unwrap();
        }
        let db = store::open(&dir, false).await.unwrap();
        let (id, raw) = db.pending().await.unwrap().unwrap();
        let batch = decode(&raw).unwrap();
        assert!(matches!(classify(&batch.0[0].0), Event::Delete { ids, .. } if ids == [5]));
        db.acknowledge(id).await.unwrap();
        assert!(db.pending().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn seed_includes_spilled_originals_and_retries_do_not_duplicate_them() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("spilled");
        let db = Arc::new(store::open(&dir, true).await.unwrap());
        let session = erase(db.clone());
        let backup = Backup {
            wire: &Head,
            session: &*session,
            retry: Retry::ONCE,
            account: None,
        };
        let (tx, rx) = mpsc::channel(4);
        let mut inbox = Inbox::durable(rx, db.clone());
        inbox.initialize(backup).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            for id in 1..=4 {
                tx.send(envelope(vec![deletion(id, 43)])).await.unwrap();
                while tx.capacity() != tx.max_capacity() {
                    tokio::task::yield_now().await;
                }
            }
            tx.send(envelope(vec![channel_deletion(2, 4)]))
                .await
                .unwrap();
            tx.send(envelope(vec![deletion(2, 42)])).await.unwrap();
            inbox.late.lock().await.recv().await.unwrap().unwrap();
        })
        .await
        .unwrap();
        let channels = [ChannelState { id: 2, pts: 4 }];
        inbox.seed(backup, &channels).await.unwrap();
        inbox.seed(backup, &channels).await.unwrap();
        assert!(matches!(
            inbox.relay.as_ref().unwrap().intake.lock().await.queue[4],
            Original::Spilled(_)
        ));
        let (account, _) = db.pending().await.unwrap().unwrap();
        db.acknowledge(account).await.unwrap();
        let (channel, bytes) = db.pending().await.unwrap().unwrap();
        let batch = decode(&bytes).unwrap();
        assert!(
            matches!(&batch.0[0].0, Update::DeleteChannelMessages(d) if d.channel_id == 2 && d.pts == 4)
        );
        db.acknowledge(channel).await.unwrap();
        assert!(db.pending().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn cancelled_attach_keeps_late_channel_deletion_on_restart() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("resumed");
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            db.set_update_state(UpdateState::All(UpdatesState {
                pts: 42,
                ..Default::default()
            }))
            .await
            .unwrap();
            let session = erase(db.clone());
            let backup = Backup {
                wire: &Head,
                session: &*session,
                retry: Retry::ONCE,
                account: None,
            };
            let (tx, rx) = mpsc::channel(4);
            let mut inbox = Inbox::durable(rx, db);
            inbox
                .seed(backup, &[ChannelState { id: 2, pts: 4 }])
                .await
                .unwrap();
            let mut slot = Some(inbox);
            let cancelled = tokio::time::timeout(
                Duration::from_millis(5),
                Inbox::attach(&mut slot, backup, |_| {
                    std::future::pending::<std::result::Result<UpdatesReceiver, ()>>()
                }),
            )
            .await;
            assert!(cancelled.is_err());
            tx.send(envelope(vec![
                channel_deletion(2, 4),
                channel_deletion(2, 5),
            ]))
            .await
            .unwrap();
            tokio::time::timeout(
                Duration::from_secs(5),
                slot.as_mut().unwrap().late.lock().await.recv(),
            )
            .await
            .unwrap()
            .unwrap()
            .unwrap();
            slot.as_mut().unwrap().shutdown_after(Ok(())).await.unwrap();
        }
        let db = store::open(&dir, false).await.unwrap();
        assert_eq!(
            db.updates_state().await.unwrap().channels,
            [ChannelState { id: 2, pts: 4 }]
        );
        let (id, raw) = db.pending().await.unwrap().unwrap();
        let batch = decode(&raw).unwrap();
        assert_eq!(batch.0.len(), 1);
        assert!(
            matches!(&batch.0[0].0, Update::DeleteChannelMessages(d) if d.channel_id == 2 && d.pts == 4)
        );
        db.acknowledge(id).await.unwrap();
        assert!(db.pending().await.unwrap().is_none());
    }

    /// Telegram without a missed update. It tells when the listener asks, so
    /// after its journal.
    struct NothingMissed(Arc<Notify>);
    impl Wire for NothingMissed {
        fn send(&self, _: i32, body: Vec<u8>) -> BoxFuture<'_, grammers_client::Result<Vec<u8>>> {
            use tl::{Identifiable, functions::updates::GetChannelDifference};
            self.0.notify_one();
            let channel = GetChannelDifference::CONSTRUCTOR_ID.to_le_bytes();
            let reply = if body[..4] == channel {
                let empty = types::updates::ChannelDifferenceEmpty {
                    r#final: true,
                    pts: 4,
                    timeout: None,
                };
                tl::enums::updates::ChannelDifference::from(empty).to_bytes()
            } else {
                let empty = types::updates::DifferenceEmpty { date: 123, seq: 0 };
                tl::enums::updates::Difference::from(empty).to_bytes()
            };
            Box::pin(std::future::ready(Ok(reply)))
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Crash {
        BeforeAck,
        BeforeJournal,
        DuringCheck,
        Quiet,
        QuietBusyWriter,
        AfterLive,
    }

    /// The first run of a new login. It ends without a clean stop, and the next
    /// one opens the store.
    async fn crash_first_run(crash: Crash) -> (i32, Vec<ChannelState>, bool) {
        let limit = Duration::from_secs(60);
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("first");
        {
            let db = Arc::new(store::open(&dir, true).await.unwrap());
            let session = erase(db.clone());
            let backup = local_backup(&*session);
            let (tx, rx) = mpsc::channel(8);
            let mut inbox = Inbox::durable(rx, db);
            inbox.initialize(backup).await.unwrap();
            // Without its hash the listener would forget the channel.
            let peer = PeerInfo::Channel {
                id: 2,
                auth: Some(PeerAuth::from_hash(1)),
                kind: None,
            };
            session.cache_peer(peer).await.unwrap();
            // The dialog walk already reports the position of this deletion.
            tx.try_send(envelope(vec![channel_deletion(2, 3)])).unwrap();
            let heads = [ChannelState { id: 2, pts: 4 }];
            inbox.seed(backup, &heads).await.unwrap();
            let relay = inbox.relay.clone().unwrap();
            let asked = Arc::new(Notify::new());
            let mut slot = Some(inbox);
            let mut listener = Inbox::attach(&mut slot, backup, |rx| {
                let wire = NothingMissed(asked.clone());
                let config = UpdatesConfiguration { catch_up: true };
                UpdatesReceiver::create(wire, session.clone(), rx, config)
            })
            .await
            .unwrap();
            let batch = tokio::time::timeout(limit, listener.batch()).await;
            let (events, ..) = batch.unwrap().unwrap();
            assert!(matches!(&events[0].0, Update::DeleteChannelMessages(d) if d.pts == 3));
            if crash != Crash::BeforeAck {
                // The writer waits for this lock with an update in memory.
                let mut held = None;
                if crash == Crash::BeforeJournal {
                    held = Some(relay.intake.lock().await);
                    tx.try_send(envelope(vec![channel_deletion(2, 4)])).unwrap();
                }
                if crash == Crash::QuietBusyWriter {
                    // The first envelope is on its way, so no other follows.
                    let mut intake = relay.intake.lock().await;
                    while !intake.queue.is_empty() {
                        drop(intake);
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        intake = relay.intake.lock().await;
                    }
                    held = Some(intake);
                }
                listener.ack().await.unwrap();
                if crash == Crash::DuringCheck {
                    let store = listener.store.clone().unwrap();
                    let busy = store.db.lock().await;
                    let mut batch = pin!(tokio::task::unconstrained(listener.batch()));
                    let mut asked = pin!(asked.notified());
                    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
                    assert!(batch.as_mut().poll(&mut cx).is_pending());
                    // It waits to read the journal. No other task runs before the
                    // crash, so the writer never sees this update.
                    tx.try_send(envelope(vec![channel_deletion(2, 4)])).unwrap();
                    drop(busy);
                    let end = std::time::Instant::now() + limit;
                    while batch.as_mut().poll(&mut cx).is_pending()
                        && asked.as_mut().poll(&mut cx).is_pending()
                    {
                        assert!(std::time::Instant::now() < end);
                        std::thread::sleep(Duration::from_millis(1));
                    }
                } else {
                    // What is left of the first envelope comes without an event.
                    loop {
                        tokio::select! {
                            batch = listener.batch() => assert!(batch.unwrap().0.is_empty()),
                            asked = tokio::time::timeout(limit, asked.notified()) => {
                                asked.unwrap();
                                break;
                            }
                        }
                        listener.ack().await.unwrap();
                    }
                }
                if crash == Crash::QuietBusyWriter {
                    let pause = Duration::from_secs(2);
                    while let Ok(batch) = tokio::time::timeout(pause, listener.batch()).await {
                        assert!(batch.unwrap().0.is_empty());
                        listener.ack().await.unwrap();
                    }
                    assert!(listener.startup.is_some());
                    // The writer ends while one call waits. A new call would
                    // look at the guards by itself.
                    let batch = tokio::time::timeout(pause * 5, listener.batch());
                    let (batch, ()) = tokio::join!(batch, async {
                        tokio::time::sleep(pause).await;
                        held = None;
                    });
                    assert!(batch.is_err(), "an update came");
                    assert!(listener.startup.is_none(), "the guards are still there");
                }
                if crash == Crash::AfterLive {
                    let live = types::Updates {
                        updates: vec![channel_deletion(2, 5)],
                        users: vec![],
                        chats: vec![],
                        date: 123,
                        seq: 0,
                    };
                    tx.try_send(UpdatesLike::Updates(live.into())).unwrap();
                    // An envelope without an event can come first.
                    loop {
                        let batch = tokio::time::timeout(limit, listener.batch()).await;
                        let empty = batch.unwrap().unwrap().0.is_empty();
                        listener.ack().await.unwrap();
                        if !empty {
                            break;
                        }
                    }
                }
                drop(listener);
                drop(slot);
                drop(held);
            }
        }
        let db = store::open(&dir, false).await.unwrap();
        let state = db.updates_state().await.unwrap();
        let journal = db.pending().await.unwrap().is_some();
        (state.pts, state.channels, journal)
    }

    #[tokio::test]
    async fn a_crash_after_the_startup_updates_were_stored_keeps_the_positions() {
        for (crash, pts) in [
            (Crash::Quiet, 4),
            (Crash::QuietBusyWriter, 4),
            (Crash::AfterLive, 5),
        ] {
            assert_eq!(
                crash_first_run(crash).await,
                (42, vec![ChannelState { id: 2, pts }], false),
                "{crash:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_crash_before_the_startup_updates_were_stored_rewinds_only_the_account() {
        for crash in [Crash::BeforeAck, Crash::BeforeJournal, Crash::DuringCheck] {
            assert_eq!(
                crash_first_run(crash).await,
                (
                    1,
                    vec![ChannelState { id: 2, pts: 4 }],
                    crash == Crash::BeforeAck
                ),
                "{crash:?}"
            );
        }
    }
}
