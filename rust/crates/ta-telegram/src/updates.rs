use crate::{Backup, Error, PeerId, Result, cache, tl};
use grammers_client::sender::UpdatesReceiver;
use grammers_session::updates::UpdateAndPeers;
use tl::{
    enums::{Message, Update},
    types,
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

/// Keep whole update envelopes together. A checkpoint for one message from
/// a buffered envelope could skip the rest after a crash.
pub struct Listener<'a> {
    receiver: UpdatesReceiver,
    backup: Backup<'a>,
    pending: Option<UpdateAndPeers>,
}

impl<'a> Listener<'a> {
    pub(crate) fn new(receiver: UpdatesReceiver, backup: Backup<'a>) -> Self {
        Self {
            receiver,
            backup,
            pending: None,
        }
    }

    /// Repeats the current batch until ack succeeds, including after cancellation.
    pub async fn batch(&mut self) -> Result<&UpdateAndPeers> {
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
