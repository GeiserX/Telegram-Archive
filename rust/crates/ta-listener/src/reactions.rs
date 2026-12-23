// SPDX-License-Identifier: GPL-3.0-or-later
//! A live receiver cannot read the next envelope until it checkpoints this
//! one. Journal only the latest full aggregate per message in the archive.
use crate::{Counts, Error, Listener, Result};
use chrono::{DateTime, NaiveDateTime};
use indexmap::IndexMap;
use ta_backup::Client;

pub(super) type Pending = IndexMap<(i64, i64), Snapshot>;
pub(super) const MAX_PENDING: usize = 512;

#[derive(Clone)]
pub(super) struct Snapshot {
    pub counts: Counts,
    pub at: NaiveDateTime,
    overwrite: bool,
    /// Its failure is in the log. A failed snapshot is tried on every tick.
    logged: bool,
}

impl Snapshot {
    pub fn new(counts: Counts, overwrite: bool, at: NaiveDateTime) -> Self {
        Self {
            counts,
            at,
            overwrite,
            logged: false,
        }
    }

    pub fn encode(&self) -> Result<String> {
        let at = self.at.and_utc();
        let micros = at.timestamp_micros();
        let nanos = at.timestamp_subsec_nanos() % 1000;
        if nanos == 0 {
            // Keep the exact encoding of older pending entries for conditional deletion.
            serde_json::to_string(&(micros, &self.counts))
        } else {
            serde_json::to_string(&(micros, &self.counts, nanos))
        }
        .map_err(|_| Error::Invalid)
    }

    pub fn decode(value: &str) -> Result<Self> {
        let (micros, counts, nanos) = match serde_json::from_str::<(i64, Counts, u32)>(value) {
            Ok((micros, counts, nanos @ 1..=999)) => (micros, counts, nanos),
            Ok(_) => return Err(Error::Invalid),
            Err(_) => {
                let (micros, counts) = serde_json::from_str(value).map_err(|_| Error::Invalid)?;
                (micros, counts, 0)
            }
        };
        let at = DateTime::from_timestamp_micros(micros)
            .and_then(|at| at.checked_add_signed(chrono::TimeDelta::nanoseconds(i64::from(nanos))))
            .ok_or(Error::Invalid)?;
        Ok(Self {
            counts,
            at: at.naive_utc(),
            overwrite: true,
            logged: false,
        })
    }
}

impl Listener<'_> {
    pub(super) async fn stage_reactions(
        &mut self,
        client: &mut impl Client,
        window: &mut Pending,
        mut incoming: Pending,
    ) -> Result<()> {
        // A new-message snapshot can predate a live update that arrived
        // while fetching that message. Edits and raw snapshots always win.
        incoming.retain(|key, snapshot| snapshot.overwrite || !window.contains_key(key));
        if incoming.is_empty() {
            return Ok(());
        }
        let additional = incoming.keys().filter(|k| !window.contains_key(*k)).count();
        if window.len() + additional > MAX_PENDING {
            self.drain_reactions(client, window).await?;
        }
        if incoming.len() > MAX_PENDING {
            // An exceptional envelope still commits in full before ack.
            return self.settle(client, &incoming).await;
        }
        match self.journal_reactions(&incoming).await {
            Err(error) if error.refused().is_some() => {
                return self.settle(client, &incoming).await;
            }
            result => result?,
        }
        window.extend(incoming);
        Ok(())
    }

    pub(super) async fn drain_reactions(
        &mut self,
        client: &mut impl Client,
        window: &mut Pending,
    ) -> Result<()> {
        let mut failure = None;
        for (key, mut snapshot) in std::mem::take(window) {
            // Isolate failures by message. A crash after commit but before
            // deletion replays at the original observation time, idempotently.
            let result = async {
                let flushed = self.flush(client, std::iter::once((&key, &snapshot)));
                let flushed = flushed.await;
                // A refused entry goes: every later start would meet it again.
                self.unless_refused(flushed, "reaction", key.1)?;
                self.forget_reaction(key, &snapshot).await
            }
            .await;
            if let Err(error) = result {
                self.stats.errors += 1;
                if !std::mem::replace(&mut snapshot.logged, true) {
                    ta_say::say!(Error, "listener", "Error reconciling reactions: {error}");
                }
                window.insert(key, snapshot);
                failure = Some(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_preserves_receipt_precision_across_restart() {
        for text in ["[123,[]]", "[123,[],900]", "[-1,[],100]"] {
            let decoded = Snapshot::decode(text).unwrap();
            assert_eq!(decoded.encode().unwrap(), text);
        }
        assert!(Snapshot::decode("[123,[],1000]").is_err());
        assert!(Snapshot::decode("[123,[],0]").is_err());
    }
}
