// SPDX-License-Identifier: GPL-3.0-or-later
//! The per-chat deletion limiter. Its state is one archive row per chat, read
//! and written in the deletion's own transaction. A replayed envelope, a
//! restarted listener and a second writer all meet the earlier charges.
use crate::Stats;
use chrono::{DateTime, NaiveDateTime, SubsecRound, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

const STAMP: &str = "%Y-%m-%dT%H:%M:%S%.6fZ";

/// The one stored form of a limiter instant: UTC, six fractional digits.
fn stamp(at: DateTime<Utc>) -> String {
    at.format(STAMP).to_string()
}

fn parse(text: &str) -> Option<DateTime<Utc>> {
    NaiveDateTime::parse_from_str(text, STAMP)
        .ok()
        .map(|t| t.and_utc())
}

/// The limiter clock, at the precision that a row stores.
pub(crate) fn clock() -> DateTime<Utc> {
    ta_clock::now().trunc_subsecs(6)
}

/// The stored row: the active block, then each charge as (message, time, denied).
#[derive(Serialize, Deserialize)]
struct Row {
    blocked_at: Option<String>,
    charges: Vec<(i64, String, bool)>,
}

struct Charge {
    id: i64,
    at: DateTime<Utc>,
    denied: bool,
}

#[derive(Default)]
pub(crate) struct Window {
    charges: VecDeque<Charge>,
    blocked_at: Option<DateTime<Utc>>,
}

pub(crate) enum Verdict {
    Allowed,
    /// This charge filled the window. It is denied and starts a block.
    Tripped,
    /// The chat is blocked. Nothing is charged.
    Blocked,
}

/// A charge counts until `seconds` after it, that instant included, as in 9.x.
fn inside(now: DateTime<Utc>, at: DateTime<Utc>, seconds: i64) -> bool {
    now.signed_duration_since(at) <= TimeDelta::try_seconds(seconds).unwrap_or(TimeDelta::MAX)
}

impl Window {
    /// `None` for a row that no stored form matches.
    pub(crate) fn decode(raw: &str) -> Option<Self> {
        let row: Row = serde_json::from_str(raw).ok()?;
        let blocked_at = match row.blocked_at {
            Some(at) => Some(parse(&at)?),
            None => None,
        };
        let charges = row
            .charges
            .into_iter()
            .map(|(id, at, denied)| {
                Some(Charge {
                    id,
                    at: parse(&at)?,
                    denied,
                })
            })
            .collect::<Option<_>>()?;
        Some(Self {
            charges,
            blocked_at,
        })
    }

    pub(crate) fn encode(&self) -> String {
        let row = Row {
            blocked_at: self.blocked_at.map(stamp),
            charges: self
                .charges
                .iter()
                .map(|c| (c.id, stamp(c.at), c.denied))
                .collect(),
        };
        serde_json::to_string(&row).unwrap_or_default()
    }

    /// The earlier decision on this message while its charge still counts.
    pub(crate) fn decided(&self, id: i64, now: DateTime<Utc>, seconds: i64) -> Option<bool> {
        self.charges
            .iter()
            .rev()
            .find(|c| c.id == id && inside(now, c.at, seconds))
            .map(|c| !c.denied)
    }

    /// Charge one deletion. Expired charges leave the row here, so it holds
    /// at most threshold + 1 of them.
    pub(crate) fn allow(
        &mut self,
        id: i64,
        now: DateTime<Utc>,
        seconds: i64,
        threshold: i64,
        stats: &mut Stats,
    ) -> Verdict {
        if self
            .blocked_at
            .is_some_and(|t| now.signed_duration_since(t).num_seconds() < seconds)
        {
            stats.operations_discarded += 1;
            return Verdict::Blocked;
        }
        self.blocked_at = None;
        while self
            .charges
            .front()
            .is_some_and(|c| !inside(now, c.at, seconds))
        {
            self.charges.pop_front();
        }
        self.charges.push_back(Charge {
            id,
            at: now,
            denied: false,
        });
        if self.charges.len() as i64 <= threshold {
            return Verdict::Allowed;
        }
        if let Some(charge) = self.charges.back_mut() {
            charge.denied = true;
        }
        self.blocked_at = Some(now);
        stats.last_rate_limit = Some(now);
        stats.operations_discarded += 1;
        stats.rate_limit_trips += 1;
        Verdict::Tripped
    }

    /// The charges that count now.
    fn len(&self) -> usize {
        self.charges.len()
    }
}

/// A block that this process logged.
pub(crate) struct Block {
    since: DateTime<Utc>,
    operations: usize,
    discarded: u64,
}

impl crate::Listener<'_> {
    /// Note a refused deletion, and log the block that it starts.
    pub(crate) fn refuse(&mut self, chat: i64, id: i64, window: &Window, tripped: bool) {
        self.refused.push(id);
        if !tripped {
            if let Some(block) = self.blocked.get_mut(&chat) {
                block.discarded += 1;
            }
            return;
        }
        let cfg = &self.config.base.listener;
        let (seconds, threshold) = (
            cfg.mass_operation_window_seconds,
            cfg.mass_operation_threshold,
        );
        let since = window.blocked_at.unwrap_or_else(clock);
        let operations = window.len();
        let block = Block {
            since,
            operations,
            discarded: 1,
        };
        self.blocked.insert(chat, block);
        let until = TimeDelta::try_seconds(seconds)
            .and_then(|window| since.checked_add_signed(window))
            .unwrap_or(DateTime::<Utc>::MAX_UTC)
            .with_timezone(&chrono::Local);
        let rule = "=".repeat(70);
        ta_say::say!(Warn, "listener", "{rule}");
        ta_say::say!(Warn, "listener", "🛡️ RATE LIMIT TRIGGERED");
        ta_say::say!(Warn, "listener", "   Operation type: deletion");
        ta_say::say!(
            Warn,
            "listener",
            "   Operations in {seconds}s: {operations} (max: {threshold})"
        );
        ta_say::say!(
            Warn,
            "listener",
            "   First {threshold} were applied, remaining blocked"
        );
        ta_say::say!(
            Warn,
            "listener",
            "   Chat blocked until: {}",
            until.format("%F %T%.6f")
        );
        ta_say::say!(Warn, "listener", "{rule}");
    }

    /// One line for a deletion event that the limiter refused. It names the
    /// messages and not the chat, as in 9.x (listener.py:1580).
    pub(crate) fn log_refused(&mut self) {
        let ids = std::mem::take(&mut self.refused);
        if ids.is_empty() {
            return;
        }
        let cfg = self.config.base;
        let days = cfg.sync_deletions_edits_window();
        let recovery = if !cfg.sync_deletions_edits {
            "SYNC_DELETIONS_EDITS is off, so they stay unrecorded; enable it for a backup run to record them".to_owned()
        } else if days <= 0. {
            "SYNC_DELETIONS_EDITS is on, so the next backup records them".to_owned()
        } else {
            let older = if cfg.sync_deletions_edits_older_budget() > 0 {
                "when the rotation (SYNC_DELETIONS_EDITS_OLDER_PER_RUN) reaches them"
            } else {
                "only on a full pass (SYNC_DELETIONS_EDITS_DAYS=0)"
            };
            format!(
                "SYNC_DELETIONS_EDITS is on with SYNC_DELETIONS_EDITS_DAYS={days}, so the next backup records those posted in the last {days} days; older ones {older}"
            )
        };
        let count = ids.len();
        let ids: Vec<_> = ids.iter().map(i64::to_string).collect();
        ta_say::say!(
            Warn,
            "listener",
            "🛡️ Rate limiter blocked {count} deletion(s), not applied, message ids: {}. {recovery}",
            ids.join(", ")
        );
    }

    /// The chats still blocked when the listener ends.
    pub(crate) fn log_blocked_chats(&self) {
        let cfg = &self.config.base.listener;
        let (seconds, threshold) = (
            cfg.mass_operation_window_seconds,
            cfg.mass_operation_threshold,
        );
        let now = clock();
        let active = |b: &&Block| now.signed_duration_since(b.since).num_seconds() < seconds;
        let blocked: Vec<_> = self.blocked.values().filter(active).collect();
        if blocked.is_empty() {
            return;
        }
        ta_say::say!(Warn, "listener", "");
        ta_say::say!(
            Warn,
            "listener",
            "   🚫 Currently blocked chats: {}",
            blocked.len()
        );
        for Block {
            operations,
            discarded,
            ..
        } in blocked
        {
            ta_say::say!(
                Warn,
                "listener",
                "      {discarded} deletions discarded - Rate limit: {operations} deletions in {seconds}s (max: {threshold})"
            );
        }
    }
}

impl Stats {
    /// Add the counts of a committed limiter decision.
    pub(crate) fn add_limiter(&mut self, decided: &Stats) {
        self.operations_discarded += decided.operations_discarded;
        self.rate_limit_trips += decided.rate_limit_trips;
        if decided.last_rate_limit.is_some() {
            self.last_rate_limit = decided.last_rate_limit;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64, micros: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(100 + seconds, 0).unwrap() + TimeDelta::microseconds(micros)
    }

    #[test]
    fn limiter_includes_window_edge_and_block_does_not_slide() {
        let mut window = Window::default();
        let mut stats = Stats::default();
        let mut allowed = |id, offset| {
            matches!(
                window.allow(id, at(offset, 0), 30, 2, &mut stats),
                Verdict::Allowed
            )
        };
        assert!(allowed(1, 0));
        assert!(allowed(2, 1));
        assert!(!allowed(3, 30));
        assert!(!allowed(4, 59));
        assert!(allowed(5, 60));
        assert_eq!(stats.rate_limit_trips, 1);
        assert_eq!(stats.operations_discarded, 2);
        assert_eq!(stats.last_rate_limit, Some(at(30, 0)));
    }

    #[test]
    fn a_stored_decision_lasts_to_the_window_edge_and_no_further() {
        let mut window = Window::default();
        let mut stats = Stats::default();
        let charged = at(0, 123_456);
        assert!(matches!(
            window.allow(7, charged, 30, 0, &mut stats),
            Verdict::Tripped
        ));
        let stored = window.encode();
        assert_eq!(
            stored,
            r#"{"blocked_at":"1970-01-01T00:01:40.123456Z","charges":[[7,"1970-01-01T00:01:40.123456Z",true]]}"#
        );
        let window = Window::decode(&stored).unwrap();
        assert_eq!(window.decided(7, at(30, 123_455), 30), Some(false));
        assert_eq!(window.decided(7, at(30, 123_456), 30), Some(false));
        assert_eq!(window.decided(7, at(30, 123_457), 30), None);
        assert_eq!(window.decided(8, at(1, 0), 30), None);
    }

    // 9.14.2 keeps a charge at the exact window edge (listener.py:236) and
    // ends a block at that same instant (listener.py:218, 273). So the one
    // write at the end of a block whose charges share its microsecond holds
    // threshold + 2 charges. Every other write holds at most threshold + 1.
    #[test]
    fn a_row_holds_no_more_than_threshold_plus_one_charges() {
        let mut window = Window::default();
        let mut stats = Stats::default();
        for second in 0..600 {
            window.allow(second, at(second, 0), 30, 3, &mut stats);
            assert!(window.len() <= 4, "{} charges at {second}s", window.len());
        }
        assert!(stats.rate_limit_trips > 1);
        let mut window = Window::default();
        for id in 0..4 {
            window.allow(id, at(0, 0), 30, 3, &mut stats);
        }
        assert_eq!(window.len(), 4);
        assert!(matches!(
            window.allow(4, at(30, 0), 30, 3, &mut stats),
            Verdict::Tripped
        ));
        assert_eq!(window.len(), 5);
        window.allow(5, at(60, 0), 30, 3, &mut stats);
        assert_eq!(window.len(), 2);
    }

    #[test]
    fn an_unreadable_row_has_no_window() {
        for raw in [
            "not json",
            r#"{"blocked_at":"yesterday","charges":[]}"#,
            r#"{"blocked_at":null,"charges":[[7,"1970-01-01 00:01:40",false]]}"#,
        ] {
            assert!(Window::decode(raw).is_none(), "{raw}");
        }
    }
}
