// SPDX-License-Identifier: GPL-3.0-or-later
//! Revisit previously captured messages without moving the forward checkpoint.
#![forbid(unsafe_code)]

mod cycle;
mod rich;
mod source;
mod store;
mod wire;

use chrono::{NaiveDateTime as Time, TimeDelta, Utc};
use cycle::Cycle;
use source::Source;
use std::collections::BTreeSet;
use store::Store;
use ta_backup::{Error, Result};
use ta_capture::{CaptureError, Report};
use ta_config::{AccountScopedConfig, Config};
use ta_db::Database;
use ta_telegram::{Account, Error as ReadError, PeerRef};

#[derive(Default, Debug)]
pub struct Changes {
    pub checked: usize,
    pub edited: usize,
    pub deleted: usize,
    pub unknown: usize,
    pub skipped_chats: usize,
    pub failed_batches: usize,
    pub deferred: usize,
    pub rotation_flood: bool,
}

/// Drop-in replacement for the capture call inside the CLI media sweep.
/// Capture already requests and replaces pins, even when both scans are off.
pub async fn sweep(
    db: Database,
    client: &Account,
    scope: AccountScopedConfig<'_>,
    held: &mut ta_capture::Held,
) -> std::result::Result<Report, CaptureError> {
    let cfg = scope.base;
    let report = ta_capture::sweep(db.clone(), client, scope, held).await?;
    if report.dialogs == 0
        || (!cfg.sync_deletions_edits && cfg.listener.reaction_resweep_days <= 0.)
    {
        return Ok(report);
    }
    // As in 9.x, a check that cannot run costs the backup none of its later
    // steps. A lost database ends it at the statistics.
    if let Err(e) = check(&db, client, cfg, &report).await {
        ta_say::say!(
            Error,
            "telegram_backup",
            "Error checking for deleted and edited messages: {e}."
        );
    }
    Ok(report)
}

async fn check(db: &Database, client: &Account, cfg: &Config, report: &Report) -> Result<()> {
    let store = Store::new(db, report.account_id, client.me().id()).await?;
    let source = client.backup();
    let eligible = report.completed.clone();
    let skipped = report.dialogs.saturating_sub(eligible.len());
    let mut changes = run(&store, &source, cfg, eligible, false).await?;
    changes.skipped_chats += skipped;
    ta_say::say!(
        Info,
        "telegram_backup",
        "Message reconciliation checked {}, edited {}, deleted {}, unknown {}, skipped chats {}, failed batches {}, deferred {}, rotation flood {}.",
        changes.checked,
        changes.edited,
        changes.deleted,
        changes.unknown,
        changes.skipped_chats,
        changes.failed_batches,
        changes.deferred,
        changes.rotation_flood
    );
    Ok(())
}

/// For callers that already have the successful, filtered marked dialog IDs.
/// Includes pin replacement. Never supply all archived chats here.
pub async fn reconcile(
    db: &Database,
    client: &Account,
    account: i32,
    cfg: &Config,
    successful: &[i64],
) -> Result<Changes> {
    let store = Store::new(db, account, client.me().id()).await?;
    run(&store, &client.backup(), cfg, successful.to_vec(), true).await
}

fn now() -> Time {
    Utc::now().naive_utc()
}

fn cutoff(days: f64) -> Option<Time> {
    if !days.is_finite() || days <= 0. {
        return None;
    }
    now().checked_sub_signed(TimeDelta::microseconds(
        (days * 86_400_000_000.).round() as i64
    ))
}

async fn run(
    store: &Store<'_>,
    source: &impl Source,
    cfg: &Config,
    chats: Vec<i64>,
    pins: bool,
) -> Result<Changes> {
    let mut changes = Changes::default();
    let mut seen = BTreeSet::new();
    let mut rotation = vec![];
    let mut rich = rich::Expansion::default();
    let mut cycle = Cycle::load(store, &cfg.listener).await;
    let days = cfg.sync_deletions_edits_window();
    for chat in chats {
        if !seen.insert(chat) {
            continue;
        }
        let Ok(peer) = source.resolve(chat).await else {
            changes.skipped_chats += 1;
            continue;
        };
        if peer.id.bot_api_dialog_id() != Some(chat) {
            changes.skipped_chats += 1;
            continue;
        }
        let failed = changes.failed_batches;
        let checked: Result<()> = async {
            if cfg.sync_deletions_edits {
                let since = cutoff(days);
                let mut below = None;
                loop {
                    let ids = store.ids(chat, since, None, below, 100, false).await?;
                    if ids.is_empty() {
                        break;
                    }
                    below = ids.last().copied();
                    // A failed write rolls back its own batch only. As in 9.x the
                    // scan goes on, and the next read ends it if the database is
                    // gone, so a failed last batch still gets that read.
                    let failed =
                        match sync_batch(store, source, peer, &ids, cfg, &mut changes, &mut rich)
                            .await
                        {
                            Ok(BatchStatus::Continue) => false,
                            Ok(BatchStatus::Flood) => {
                                changes.failed_batches += 1;
                                false
                            }
                            Err(_) => {
                                changes.failed_batches += 1;
                                true
                            }
                        };
                    if ids.len() < 100 && !failed {
                        break;
                    }
                }
            }
            if pins {
                match source
                    .pins(peer)
                    .await
                    .ok()
                    .and_then(|r| wire::pins(peer, &r))
                {
                    // A rejected replacement leaves this chat's pins and goes on.
                    Some(ids) => {
                        if store.pins(chat, ids).await.is_err() {
                            changes.failed_batches += 1;
                        }
                    }
                    None => changes.failed_batches += 1,
                }
            }
            if cfg.listener.reaction_resweep_days > 0. {
                cycle.refresh(store, source, peer, &mut changes).await?;
            }
            if cfg.sync_deletions_edits_older_budget() > 0 {
                let (cursor, completed) = store.rotation(chat).await?;
                rotation.push((
                    (completed.is_some(), cursor.is_none(), completed, chat),
                    peer,
                    cursor,
                ));
            }
            Ok(())
        }
        .await;
        // As in 9.x, an error costs this chat its other checks, never the
        // next chat.
        if let Err(e) = checked {
            changes.failed_batches += 1;
            ta_say::say!(Error, "telegram_backup", "Error checking a chat: {e}.");
        }
        // One read tells a lost database, which ends the run, from an error in
        // one chat.
        if changes.failed_batches > failed {
            store.meta("backup_in_progress").await?;
        }
    }
    if !seen.is_empty() {
        cycle.finish(store, changes.deferred).await;
    }
    let mut remaining = cfg.sync_deletions_edits_older_budget();
    rotation.sort_by_key(|entry| entry.0);
    if let Some(before) = cutoff(days) {
        for (_, peer, cursor) in rotation {
            if remaining <= 0 || changes.rotation_flood {
                break;
            }
            let mut pass = Rotation {
                before,
                remaining: &mut remaining,
                changes: &mut changes,
                rich: &mut rich,
            };
            if let Err(e) = pass.visit(store, source, peer, cursor, cfg).await {
                changes.failed_batches += 1;
                ta_say::say!(
                    Error,
                    "telegram_backup",
                    "Error checking older messages of a chat: {e}."
                );
                store.meta("backup_in_progress").await?;
            }
        }
    }
    Ok(changes)
}

enum BatchStatus {
    Continue,
    Flood,
}

// No database lock spans a network read. The independent access check is
// required even for an aligned vector of explicit MessageEmpty constructors.
async fn sync_batch(
    store: &Store<'_>,
    source: &impl Source,
    peer: PeerRef,
    ids: &[i32],
    cfg: &Config,
    changes: &mut Changes,
    rich: &mut rich::Expansion,
) -> Result<BatchStatus> {
    changes.checked += ids.len();
    let reply = match source.lookup(peer, ids, false).await {
        Ok(reply) => reply,
        Err(ReadError::Flood { .. }) => return Ok(BatchStatus::Flood),
        Err(_) => {
            changes.failed_batches += 1;
            return Ok(BatchStatus::Continue);
        }
    };
    let observed = now();
    let mut batch = wire::batch(peer, ids, &reply);
    if !batch.deleted.is_empty() {
        let deleted = match source::confirmed(source, peer, &batch).await {
            Err(ReadError::Flood { .. }) => return Ok(BatchStatus::Flood),
            deleted => deleted.unwrap_or_default(),
        };
        let refused = batch.deleted.len() - deleted.len();
        changes.failed_batches += usize::from(refused > 0);
        batch.unknown += refused;
        batch.deleted = deleted;
    }
    if batch.present.is_empty() && batch.deleted.is_empty() {
        changes.unknown += batch.unknown;
    } else {
        rich.complete(store, source, peer, &mut batch).await?;
        store
            .apply(
                peer.id.bot_api_dialog_id_unchecked(),
                batch,
                cfg.listener.deletion_mode,
                observed,
                changes,
            )
            .await?;
    }
    Ok(BatchStatus::Continue)
}

struct Rotation<'a> {
    before: Time,
    remaining: &'a mut i64,
    changes: &'a mut Changes,
    rich: &'a mut rich::Expansion,
}

impl Rotation<'_> {
    async fn visit(
        &mut self,
        store: &Store<'_>,
        source: &impl Source,
        peer: PeerRef,
        mut cursor: Option<i32>,
        cfg: &Config,
    ) -> Result<()> {
        let chat = peer.id.bot_api_dialog_id().ok_or(Error::Invalid)?;
        while *self.remaining > 0 {
            let limit = (*self.remaining).min(100);
            let ids = store
                .ids(chat, None, Some(self.before), cursor, limit, false)
                .await?;
            if let Some(&last) = ids.last() {
                *self.remaining -= 100;
                // A rejected write rolls back its own batch only. Count it and
                // go on, as 9.x does, so the next full rotation retries it.
                match sync_batch(store, source, peer, &ids, cfg, self.changes, self.rich).await {
                    Ok(BatchStatus::Continue) => {}
                    Ok(BatchStatus::Flood) => {
                        self.changes.rotation_flood = true;
                        return Ok(());
                    }
                    Err(_) => self.changes.failed_batches += 1,
                }
                cursor = Some(last);
                store.progress(chat, cursor).await?;
            }
            if (ids.len() as i64) < limit {
                store.progress(chat, None).await?;
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
