// SPDX-License-Identifier: GPL-3.0-or-later
//! Names for people that an update identifies only by id (#1026).
//!
//! The message is stored and shown first. Its row then waits in this account's
//! own queue, in memory. One worker asks Telegram through the account's own
//! client, once per person while rows of that person wait, writes the name into
//! exactly those rows and forgets everything. As in 9.x, the next message
//! without a name asks again. A name that a failure or a restart left out stays
//! missing until a backup reads the message again.
use crate::{NotificationType, delivery::Outlet, store, wire};
use chrono::NaiveDateTime;
use futures_util::stream::{FuturesUnordered, StreamExt};
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
};
use ta_db::{Database, clean};
use ta_telegram::{Backup, Error, PeerId, Result, Retry, tl::types};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
    time::{Duration, Instant},
};

/// The rows that may wait for a name at once.
pub(crate) const LIMIT: usize = 4096;
/// The rows named in one transaction. It holds the account's write lock.
const BATCH: usize = 100;
/// How long a channel that Telegram refused is not asked for again.
const REFUSED: Duration = Duration::from_secs(3600);

/// Looks up one sender through the receiving account's own client.
pub trait Senders: Sync {
    fn sender(
        &self,
        chat: i64,
        message: i32,
        user: i64,
    ) -> impl Future<Output = Result<Option<types::User>>> + Send;

    /// The title of a channel that a message was sent as.
    fn title(&self, _channel: i64) -> impl Future<Output = Result<Option<String>>> + Send {
        async { Ok(None) }
    }
}

impl Senders for Backup<'_> {
    async fn sender(&self, chat: i64, message: i32, user: i64) -> Result<Option<types::User>> {
        let Some(chat) = PeerId::from_bot_api_dialog_id(chat) else {
            return Ok(None);
        };
        Backup::sender(self, chat, message, user).await
    }

    async fn title(&self, channel: i64) -> Result<Option<String>> {
        Backup::title(self, channel).await
    }
}

/// One stored row that lacks the name of `user`. Its sender and its creation
/// time tell it from any other row that has the same ids later.
pub(crate) struct Unnamed {
    pub user: i64,
    pub chat: i64,
    pub message: i64,
    pub sender: i64,
    pub created: NaiveDateTime,
    /// A service message. Its line can say "Someone" for the person.
    pub service: Option<types::MessageService>,
    /// The viewer got the message, and its push waits for the name.
    pub shown: bool,
    /// Only the webhook's event waits. Another entry names the row.
    pub held: bool,
    /// The number of the request it waits for. 0: not asked yet.
    pub request: usize,
    /// The row's place in the queue.
    pub _place: OwnedSemaphorePermit,
}

/// The listener's end of the queue.
pub(crate) struct Queue {
    rows: mpsc::UnboundedSender<Unnamed>,
    places: Arc<Semaphore>,
    skipped: usize,
}

impl Queue {
    /// A place for one row. A full queue gives none: the row is stored without
    /// a lookup. One line reports how many, once half of the queue is free.
    pub fn place(&mut self) -> Option<OwnedSemaphorePermit> {
        let place = self.places.clone().try_acquire_owned().ok();
        if place.is_none() {
            self.skipped += 1;
        } else if self.places.available_permits() >= LIMIT / 2 {
            self.report();
        }
        place
    }

    pub fn push(&self, row: Unnamed) {
        let _ = self.rows.send(row);
    }

    fn report(&mut self) {
        let skipped = std::mem::take(&mut self.skipped);
        if skipped > 0 {
            ta_say::say!(
                Warn,
                "listener",
                "{skipped} sender lookups were skipped because {LIMIT} were already waiting. The messages are stored. A later backup adds the names."
            );
        }
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        self.report();
    }
}

#[derive(Default)]
struct Person {
    rows: Vec<Unnamed>,
    floods: u32,
    /// The newest request, while it is open.
    request: usize,
    held: bool,
}

/// The other end: the one consumer of an account's queue.
pub struct SenderLookup {
    db: Database,
    account: i32,
    owner: i64,
    outlet: Arc<Mutex<Outlet>>,
    rows: mpsc::UnboundedReceiver<Unnamed>,
    waiting: IndexMap<i64, Person>,
    // Telegram's flood wait ends here. Nothing is sent before.
    paused: Option<Instant>,
    // The channels Telegram refused, and until when none is asked for.
    refused: HashMap<i64, Instant>,
    retry: Retry,
}

pub(crate) fn queue(
    db: Database,
    account: i32,
    owner: i64,
    outlet: Arc<Mutex<Outlet>>,
) -> (Queue, SenderLookup) {
    let (tx, rows) = mpsc::unbounded_channel();
    let queue = Queue {
        rows: tx,
        places: Arc::new(Semaphore::new(LIMIT)),
        skipped: 0,
    };
    let lookup = SenderLookup {
        db,
        account,
        owner,
        outlet,
        rows,
        waiting: IndexMap::new(),
        paused: None,
        refused: HashMap::new(),
        retry: Retry::from_env(),
    };
    (queue, lookup)
}

impl SenderLookup {
    /// Look up names as messages arrive. Run it beside `drive`.
    pub async fn run(mut self, source: &impl Senders) {
        loop {
            self.settle(source).await;
            let paused = self.paused.filter(|_| !self.waiting.is_empty());
            tokio::select! {
                row = self.rows.recv() => match row {
                    Some(row) => self.add(row),
                    None => std::future::pending().await,
                },
                () = tokio::time::sleep_until(paused.unwrap_or_else(Instant::now)),
                    if paused.is_some() => {}
            }
        }
    }

    /// Look up every waiting person, then return. During a flood wait it
    /// returns at once and the rows keep waiting.
    ///
    /// One request runs at a time. A message whose webhook event waits gets its
    /// own beside it, as in 9.x: no slow answer delays another message's event.
    /// Messages of one channel share a request.
    pub async fn settle(&mut self, source: &impl Senders) {
        let (mut open, mut last) = (FuturesUnordered::new(), 0);
        loop {
            self.receive();
            let paused = self.paused.filter(|end| *end > Instant::now());
            self.refused.retain(|_, end| *end > Instant::now());
            for (&user, person) in &mut self.waiting {
                if paused.is_some() || !(person.held || open.is_empty()) {
                    continue;
                }
                let mut new = person.rows.iter_mut().filter(|r| r.request == 0);
                let Some(row) = new.next() else { continue };
                last += 1;
                (row.request, person.request) = (last, last);
                let (request, chat, message) = (last, row.chat, row.message);
                new.for_each(|r| r.request = request);
                let refused = self.refused.contains_key(&user);
                open.push(async move {
                    let reply = match message.try_into() {
                        _ if refused => Ok((None, None)),
                        _ if user < 0 => source.title(user).await.map(|t| (None, t)),
                        Ok(id) => source.sender(chat, id, user).await.map(|u| (u, None)),
                        Err(_) => Ok((None, None)),
                    };
                    (user, request, reply)
                });
            }
            let (user, request, reply) = tokio::select! {
                Some(row) = self.rows.recv(), if !open.is_empty() => {
                    self.add(row);
                    continue;
                }
                () = tokio::time::sleep_until(paused.unwrap_or_else(Instant::now)),
                    if paused.is_some() && !open.is_empty() => continue,
                answer = open.next() => match answer {
                    Some(answer) => answer,
                    None => return,
                },
            };
            // Rows that arrived during the request share its answer.
            self.receive();
            // Another request for this person may have answered already.
            let Some(person) = self.waiting.get_mut(&user) else {
                continue;
            };
            if person.request == request {
                person.request = 0;
            }
            let flood = matches!(reply, Err(Error::Flood { .. }));
            if let Err(Error::Flood { seconds, .. }) = reply {
                // As 9.x: so many waits, each at most so long, then no name.
                let pause = self.retry.after_flood(person.floods, seconds);
                self.retry
                    .log_flood("get_sender", person.floods, seconds, pause);
                self.paused = self.paused.max(Instant::now().checked_add(pause));
                person.floods += 1;
                if person.floods <= self.retry.retries
                    && Duration::from_secs(seconds.into()) <= self.retry.max_wait
                {
                    let own = person.rows.iter_mut().filter(|r| r.request == request);
                    own.for_each(|r| r.request = 0);
                    continue;
                }
            }
            // As in 9.x, the next message of a person asks again.
            if let Err(Error::Reply(_) | Error::Rpc { code: 400..500, .. }) = reply
                && user < 0
            {
                self.refused.insert(user, Instant::now() + REFUSED);
            }
            let (profile, title) = reply.unwrap_or_default();
            let profile = profile.filter(|u| u.id == user);
            // Without a name, a row with a request of its own waits for that one.
            let all = flood || profile.is_some() || title.is_some();
            let rows = person.rows.extract_if(.., |r| all || r.request == request);
            let rows = rows.collect();
            if person.rows.is_empty() {
                self.waiting.shift_remove(&user);
            }
            self.finish(rows, profile, title).await;
        }
    }

    fn receive(&mut self) {
        while let Ok(row) = self.rows.try_recv() {
            self.add(row);
        }
    }

    fn add(&mut self, mut row: Unnamed) {
        let person = self.waiting.entry(row.user).or_default();
        if row.held {
            person.held = true;
            // A channel has one title, whichever message asks.
            if row.user < 0 {
                row.request = person.request;
            }
        } else {
            // The webhook's row of the same message may still wait for its own.
            let id = (row.chat, row.message);
            let own = person
                .rows
                .iter()
                .find(|r| r.held && (r.chat, r.message) == id);
            row.request = own.map_or(person.request, |r| r.request);
        }
        person.rows.push(row);
    }

    /// Write the name into the rows and tell the viewer about those it shows:
    /// the name for a row that has one by now, and the end of the wait for any
    /// other. A backup may have stored the name during the lookup.
    /// A failed write leaves the rows without a name.
    async fn finish(
        &self,
        mut rows: Vec<Unnamed>,
        profile: Option<types::User>,
        title: Option<String>,
    ) {
        if let Some(user) = &profile
            && rows.iter().any(|r| r.service.is_none())
        {
            let _ = store::fill_user(&self.db, self.account, &wire::user(user)).await;
        }
        // A deleted account has no name.
        let name = match &profile {
            Some(user) => wire::user(user),
            None => json!({ "title": title }),
        };
        let name = ta_messages::sender_display_name(&name);
        let pg = self.db.is_postgres();
        let name = name.map(|n| clean::text(pg, &n, usize::MAX).into_owned());
        let name = name.as_deref();
        let people: Vec<_> = profile.into_iter().map(Into::into).collect();
        let (db, account, owner) = (&self.db, self.account, self.owner);
        let held: Vec<_> = rows.extract_if(.., |r| r.held).collect();
        // A media download can still hold back the row's other entry, whose own
        // lookup may find no name. So this one is stored now.
        if name.is_some() {
            for batch in held.chunks(BATCH) {
                let _ = store::name_rows(db, account, owner, name, &people, batch).await;
            }
        }
        for row in held {
            let mut stored = None;
            if name.is_none() {
                stored = self.shown(&row, false).await;
            }
            let name = name.or(stored.as_ref().and_then(sender_name));
            let mut outlet = self.outlet.lock().unwrap_or_else(PoisonError::into_inner);
            outlet.named((row.chat, row.message), name);
        }
        // A message that came twice waits twice. One event gives its name.
        let mut told = HashSet::new();
        for batch in rows.chunks(BATCH) {
            let mut filled = vec![];
            if name.is_some() {
                let named = store::name_rows(db, account, owner, name, &people, batch).await;
                filled = named.unwrap_or_default();
            }
            for (i, row) in batch.iter().enumerate().filter(|(_, r)| r.shown) {
                let mut event = None;
                if !told.contains(&(row.chat, row.message)) {
                    event = self.shown(row, filled.get(i) == Some(&true)).await;
                }
                if event.is_some() {
                    told.insert((row.chat, row.message));
                }
                let event = event.unwrap_or_else(
                    || json!({"chat_id":row.chat,"message_id":row.message,"name_pending":false}),
                );
                let mut outlet = self.outlet.lock().unwrap_or_else(PoisonError::into_inner);
                outlet.send(self.account.into(), NotificationType::Edit, row.chat, event);
            }
        }
    }

    /// The event for a row that this lookup filled, or that has its sender's
    /// name from another writer.
    async fn shown(&self, row: &Unnamed, filled: bool) -> Option<Value> {
        if !filled && row.user != row.sender {
            return None;
        }
        let event = store::name_event(&self.db, self.account, row).await;
        let event = event.ok().flatten();
        event.filter(|event| filled || sender_name(event).is_some())
    }
}

fn sender_name(event: &Value) -> Option<&str> {
    event["sender_name"]
        .as_str()
        .filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A full queue skips lookups and says so once, with their number.
    #[tokio::test]
    async fn a_full_queue_counts_what_it_skips_and_reports_once() {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        let (mut queue, _lookup) = super::queue(db, 1, 100, Arc::default());
        let mut places: Vec<_> = (0..LIMIT).map(|_| queue.place().unwrap()).collect();
        for _ in 0..3 {
            assert!(queue.place().is_none());
        }
        // One free place is no end of the rush.
        places.pop();
        places.push(queue.place().unwrap());
        assert!(queue.place().is_none());
        assert_eq!(queue.skipped, 4);
        places.truncate(LIMIT / 2 - 1);
        places.push(queue.place().unwrap());
        assert_eq!(queue.skipped, 0);
    }
}
