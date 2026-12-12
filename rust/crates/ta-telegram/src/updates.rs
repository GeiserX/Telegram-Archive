use crate::{Backup, Error, PeerId, Result, cache, tl};
use grammers_client::sender::UpdatesReceiver;
use grammers_session::{
    types::{UpdateState, UpdatesState},
    updates::{MessageBoxes, UpdateAndPeers, UpdatesLike},
};
use std::collections::VecDeque;
use tl::{
    enums::{Message, Update},
    types,
};
use tokio::sync::mpsc;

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

pub(crate) struct Inbox {
    live: mpsc::Receiver<UpdatesLike>,
    early: VecDeque<UpdateAndPeers>,
}

impl Inbox {
    pub(crate) fn new(live: mpsc::Receiver<UpdatesLike>) -> Self {
        Self {
            live,
            early: VecDeque::new(),
        }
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
        let receiver = create(rx).await.map_err(|_| Error::Store)?;
        let Self { mut live, early } = slot.take().ok_or(Error::Invalid("second listener"))?;
        tokio::spawn(async move {
            while let Some(update) = live.recv().await {
                if tx.send(update).await.is_err() {
                    break;
                }
            }
        });
        Ok(Listener {
            receiver,
            backup,
            early,
            pending: None,
        })
    }

    // Called only for accounts that had no checkpoint before the pool started.
    // GetState can already include events in the socket queue, including while
    // grammers was completing password login. Deliver those envelopes directly
    // before starting difference recovery from the new checkpoint.
    pub(crate) async fn initialize(&mut self, backup: Backup<'_>) -> Result<()> {
        let mut state = backup
            .session
            .updates_state()
            .await
            .map_err(|_| Error::Store)?;
        if state.pts == 0 {
            let tl::enums::updates::State::State(initial) =
                backup.read(&tl::functions::updates::GetState {}).await?;
            if initial.pts <= 0 {
                return Err(Error::Reply("missing initial update state"));
            }
            state.pts = initial.pts;
            state.qts = initial.qts;
            state.date = initial.date;
            state.seq = initial.seq;
            backup
                .session
                .set_update_state(UpdateState::All(state))
                .await
                .map_err(|_| Error::Store)?;
        }
        // Bound this snapshot even when the sender continuously adds events.
        for _ in 0..self.live.len() {
            let Ok(update) = self.live.try_recv() else {
                break;
            };
            // There is no earlier sequence to compare against. Decode each
            // envelope independently so an arbitrary first seq is accepted.
            let first = match &update {
                UpdatesLike::Updates(tl::enums::Updates::Updates(u)) => u.seq,
                UpdatesLike::Updates(tl::enums::Updates::Combined(u)) => u.seq_start,
                _ => 0,
            };
            let mut boxes = MessageBoxes::load(UpdatesState {
                seq: first.saturating_sub(1).max(0),
                ..Default::default()
            });
            if let Ok(batch) = boxes.process_updates(update) {
                self.early.push_back(batch);
            }
        }
        Ok(())
    }
}

/// Keep whole update envelopes together. A checkpoint for one message from
/// a buffered envelope could skip the rest after a crash.
pub struct Listener<'a> {
    receiver: UpdatesReceiver,
    backup: Backup<'a>,
    early: VecDeque<UpdateAndPeers>,
    pending: Option<UpdateAndPeers>,
}

impl Listener<'_> {
    /// Repeats the current batch until ack succeeds, including after cancellation.
    pub async fn batch(&mut self) -> Result<&UpdateAndPeers> {
        if self.pending.is_none() {
            self.pending = self.early.pop_front();
        }
        let mut failures = 0;
        while self.pending.is_none() {
            match self.receiver.next().await {
                Ok(batch) => self.pending = Some(batch),
                Err(error) => {
                    self.backup
                        .retry
                        .wait(failures, self.backup.read_error(error))
                        .await?;
                    failures += 1;
                }
            }
        }
        let batch = self.pending.as_ref().unwrap();
        cache(self.backup.session, &batch.1, &batch.2).await?;
        Ok(batch)
    }

    /// Call only after all effects of the current batch have been committed.
    pub async fn ack(&mut self) -> Result<()> {
        if self.pending.is_none() {
            return Err(Error::Invalid("no pending batch"));
        }
        self.receiver
            .sync_update_state()
            .await
            .map_err(|_| Error::Store)?;
        self.pending = None;
        Ok(())
    }
}
