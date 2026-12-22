// SPDX-License-Identifier: GPL-3.0-or-later
//! Repair interior message-ID intervals without running an incremental sweep.
use crate::{
    runtime,
    storage::{rows, with_db},
};
use chrono::Utc;
use std::io::Write;
use ta_backup::{Archive, Error, Prepared, Result};
use ta_command::{Context, Failure, HandlerResult};
use ta_config::{AccountScopedConfig, CaptureDecision, ChatKind};
use ta_db::Database;
use ta_telegram::{Account, PeerRef};

mod telegram;
use telegram::{Entity, Source};

#[cfg(test)]
mod tests;

#[derive(Default, Debug)]
pub(super) struct Summary {
    chats_scanned: usize,
    chats_with_gaps: usize,
    chats_with_leading_holes: usize,
    total_gaps: usize,
    total_recovered: usize,
    pub(super) errors: usize,
    skipped_messages: usize,
    stats_failed: bool,
    details: Vec<Detail>,
}

#[derive(Debug)]
struct Detail {
    chat_id: i64,
    chat_name: String,
    gaps: usize,
    recovered: usize,
    leading_hole_before_id: Option<i64>,
}

impl Summary {
    fn add_account(&mut self, other: Self) {
        self.chats_scanned += other.chats_scanned;
        self.chats_with_gaps += other.chats_with_gaps;
        // Python's multi-account result retains leading holes in details only.
        self.total_gaps += other.total_gaps;
        self.total_recovered += other.total_recovered;
        self.errors += other.errors;
        self.skipped_messages += other.skipped_messages;
        self.stats_failed |= other.stats_failed;
        self.details.extend(other.details);
    }

    fn print(&self, out: &mut dyn Write, err: &mut dyn Write) -> HandlerResult {
        if self.errors > 0 {
            writeln!(err, "Gap-fill complete with {} error(s).", self.errors)?;
        }
        if self.skipped_messages > 0 {
            writeln!(
                err,
                "Gap-fill skipped {} unprocessable message(s).",
                self.skipped_messages
            )?;
        }
        if self.stats_failed {
            writeln!(err, "Could not refresh cached statistics after gap-fill.")?;
        }
        writeln!(out, "\nGap-fill complete:")?;
        writeln!(out, "  Chats scanned: {}", self.chats_scanned)?;
        writeln!(out, "  Chats with gaps: {}", self.chats_with_gaps)?;
        writeln!(out, "  Total gaps found: {}", self.total_gaps)?;
        writeln!(out, "  Messages recovered: {}", self.total_recovered)?;
        if self.chats_with_leading_holes > 0 {
            writeln!(
                out,
                "  Chats with history missing before their earliest archived message: {} (reported only - fill it deliberately with a targeted import or backup if wanted)",
                self.chats_with_leading_holes
            )?;
        }
        for d in &self.details {
            // Names belong only in the requested report, never in diagnostics.
            let name = d.chat_name.replace(char::is_control, " ");
            write!(
                out,
                "  - {name} (ID {}): {} gaps, {} recovered",
                d.chat_id, d.gaps, d.recovered
            )?;
            if let Some(first) = d.leading_hole_before_id {
                write!(out, ", ~{} ids missing before id {first}", first - 1)?;
            }
            writeln!(out)?;
        }
        Ok(())
    }
}

pub(super) async fn run(ctx: Context<'_>, chat_id: Option<i64>) -> HandlerResult {
    with_db(ctx.env, async |db| {
        runtime::check_schema(db).await?;
        crate::storage::require_chat(db, chat_id, crate::storage::ChatScope::Archive).await?;
        let accounts = &ctx.config.accounts;
        let mut total = Summary::default();
        let mut failed = 0;
        for account in accounts {
            let i = account.index;
            let result = match runtime::resume(ctx.config, i).await {
                Ok(client) => {
                    let scope = ctx.config.for_account(i).expect("configured account");
                    let result = scan_account(db, &client, scope, chat_id).await;
                    match client.shutdown().await {
                        Ok(()) => result,
                        Err(_) => Err(Error::Client),
                    }
                }
                Err(_) => Err(Error::Client),
            };
            match result {
                Ok(summary) if accounts.len() == 1 => return summary.print(ctx.out, ctx.err),
                Ok(summary) => total.add_account(summary),
                Err(e) => {
                    if matches!(e, Error::Unauthorized) {
                        writeln!(ctx.err, "{}", runtime::signed_out(i))?;
                    }
                    failed += 1;
                    writeln!(ctx.err, "Account {i}: gap-fill failed.")?;
                }
            }
        }
        if failed == accounts.len() {
            return Err(Failure::failed(
                "Gap-fill failed for all configured accounts.",
            ));
        }
        total.errors += failed;
        total.print(ctx.out, ctx.err)
    })
    .await
}

/// Borrowed clients remain connected. Only the command owns shutdown.
pub(super) async fn scan_account(
    db: &Database,
    client: &Account,
    config: AccountScopedConfig<'_>,
    chat_id: Option<i64>,
) -> Result<Summary> {
    let owner = client.me().id();
    let archive = Archive::open(
        db.clone(),
        config.base.media_path.clone(),
        owner,
        config
            .account
            .index
            .try_into()
            .map_err(|_| Error::Invalid)?,
        &config.account.label,
    )
    .await?;
    Scan {
        db,
        archive: &archive,
        config,
        owner,
        source: client.backup(),
    }
    .run(chat_id)
    .await
}

struct Scan<'a, S> {
    db: &'a Database,
    archive: &'a Archive,
    config: AccountScopedConfig<'a>,
    owner: i64,
    source: S,
}

impl<S: Source> Scan<'_, S> {
    async fn chats(&self, requested: Option<i64>) -> Result<Vec<i64>> {
        // Even an empty chat can prevent a correction to a different peer.
        let facts: Vec<(i64, String, i32, bool)> = rows!(
            self.db,
            fetch_all,
            "SELECT c.id,c.type,COALESCE(u.is_bot,0),EXISTS (
               SELECT 1 FROM messages m WHERE m.account_id=c.account_id AND m.chat_id=c.id
             ) FROM chats c LEFT JOIN users u ON u.id=c.id
             WHERE c.account_id=$1 ORDER BY c.id",
            self.archive.account_id()
        )?;
        let mut filters = self.config.filters.clone();
        if !filters.whitelist_mode() {
            filters.normalize_filter_ids(&facts.iter().map(|row| row.0).collect());
        }
        if let Some(id) = requested {
            if let Some((_, kind, bot, _)) = facts.iter().find(|row| row.0 == id)
                && filters.capture_decision(id, ChatKind::archived(kind, *bot != 0))
                    == CaptureDecision::Excluded
            {
                ta_say::err!(
                    "The requested chat is in an exclude list. Filling gaps because you named it explicitly."
                );
            }
            return Ok(vec![id]);
        }
        let mut selected = Vec::new();
        let mut excluded = 0;
        for (id, kind, bot, has_messages) in facts {
            if !has_messages {
                continue;
            }
            match filters.capture_decision(id, ChatKind::archived(&kind, bot != 0)) {
                CaptureDecision::Selected => selected.push(id),
                CaptureDecision::Excluded => excluded += 1,
                CaptureDecision::Unselected => {}
            }
        }
        if excluded > 0 {
            ta_say::err!("Gap-fill skipped {excluded} stored chat(s) in exclude lists.");
        }
        Ok(selected)
    }

    async fn run(&self, requested: Option<i64>) -> Result<Summary> {
        let mut summary = Summary::default();
        let mut signed_out = false;
        for chat in self.chats(requested).await? {
            summary.chats_scanned += 1;
            match self.scan_chat(chat, &mut summary).await {
                Ok(()) => {}
                // Every later request would be rejected too.
                Err(Error::Unauthorized) => {
                    signed_out = true;
                    break;
                }
                Err(_) => summary.errors += 1,
            }
        }
        // Messages recovered before a sign-out are committed: refresh the
        // viewer's totals for them too, as 9.x does after every recovery.
        if summary.total_recovered > 0 {
            summary.stats_failed = ta_viewer_stats::calculate_and_store_statistics(
                self.db,
                Some(self.config.base.backup_path.clone()),
            )
            .await
            .is_err();
        }
        if signed_out {
            return Err(Error::Unauthorized);
        }
        Ok(summary)
    }

    async fn scan_chat(&self, chat: i64, summary: &mut Summary) -> Result<()> {
        let Some(Entity { peer, name }) = self.source.resolve(chat).await? else {
            return Ok(());
        };
        let account = self.archive.account_id();
        let threshold = self.config.base.gap_threshold;
        // Filter inside the window. Another account's copy must never supply
        // a predecessor or hide a hole in this account's history.
        let gaps: Vec<(i64, i64)> = rows!(
            self.db,
            fetch_all,
            "SELECT lo,hi FROM (
               SELECT LAG(id) OVER (ORDER BY id) AS lo,id AS hi
               FROM messages WHERE account_id=$1 AND chat_id=$2
             ) intervals WHERE hi-lo > $3 ORDER BY lo",
            account,
            chat,
            threshold
        )?;
        let earliest: sqlx::Result<(Option<i64>,)> = rows!(
            self.db,
            fetch_one,
            "SELECT MIN(id) FROM messages WHERE account_id=$1 AND chat_id=$2",
            account,
            chat
        );
        let leading_hole_before_id = match earliest {
            Ok((Some(first),)) if first > 1 && first - 1 > threshold => {
                summary.chats_with_leading_holes += 1;
                Some(first)
            }
            Ok(_) => None,
            Err(_) => {
                summary.errors += 1;
                None
            }
        };
        if gaps.is_empty() && leading_hole_before_id.is_none() {
            return Ok(());
        }
        summary.chats_with_gaps += usize::from(!gaps.is_empty());
        summary.total_gaps += gaps.len();
        let mut detail = Detail {
            chat_id: chat,
            chat_name: name,
            gaps: gaps.len(),
            recovered: 0,
            leading_hole_before_id,
        };
        let mut signed_out = false;
        for (lo, hi) in gaps {
            // As in Python, the summary counts completed ranges. Batches
            // committed before an interruption still narrow the next scan.
            match self
                .fill_range(peer, chat, lo, hi, &mut summary.skipped_messages)
                .await
            {
                Ok(count) => detail.recovered += count,
                Err(Error::Unauthorized) => {
                    signed_out = true;
                    break;
                }
                Err(_) => summary.errors += 1,
            }
        }
        // Ranges completed before a sign-out stay counted, so the caller
        // refreshes the viewer's totals for them.
        summary.total_recovered += detail.recovered;
        summary.details.push(detail);
        if signed_out {
            return Err(Error::Unauthorized);
        }
        Ok(())
    }

    async fn fill_range(
        &self,
        peer: PeerRef,
        chat: i64,
        lo: i64,
        hi: i64,
        skipped: &mut usize,
    ) -> Result<usize> {
        let mut recovered = 0;
        let mut after = i32::try_from(lo).map_err(|_| Error::Invalid)?;
        let before = i32::try_from(hi).map_err(|_| Error::Invalid)?;
        let batch_size =
            usize::try_from(self.config.base.batch_size.max(1)).map_err(|_| Error::Invalid)?;
        let mut batch = Batch::default();
        while after < before.saturating_sub(1) {
            let page = self.source.page(peer, after, before).await?;
            let mut last = after;
            for raw in page.messages {
                let id = raw.id();
                if id <= last || id >= before {
                    return Err(Error::Invalid);
                }
                last = id;
                let mapped =
                    match ta_capture::convert(raw, &page.names, &self.config, self.owner, chat) {
                        Ok(Some(row)) => row,
                        Ok(None) => continue,
                        Err(_) => {
                            *skipped += 1;
                            continue;
                        }
                    };
                let mut download = telegram::DownloadOnly {
                    received: page.received,
                    source: &self.source,
                    peer,
                    message: i64::from(id),
                    file: mapped.file,
                    config: &self.config.base.media,
                };
                let prepared = self
                    .archive
                    .prepare_recovery(chat, mapped.message, &mut download)
                    .await;
                match prepared {
                    Ok(row) => batch.rows.push(row),
                    Err(Error::Unauthorized) => return Err(Error::Unauthorized),
                    // A FloodWait from a media refresh ends the range like a
                    // FloodWait on its history page: the uncommitted batch
                    // is dropped and no later message here is requested.
                    Err(Error::Interrupted) => return Err(Error::Interrupted),
                    Err(_) => {
                        *skipped += 1;
                        continue;
                    }
                }
                batch.extras.extend(mapped.extra);
                if batch.rows.len() >= batch_size {
                    recovered += self.commit(chat, &mut batch).await?;
                }
            }
            match page.next {
                None => break,
                Some(next) if next > after && next >= last && next < before => after = next,
                _ => return Err(Error::Invalid),
            }
        }
        Ok(recovered + self.commit(chat, &mut batch).await?)
    }

    async fn commit(&self, chat: i64, batch: &mut Batch) -> Result<usize> {
        let count = batch.rows.len();
        if count > 0 {
            self.archive
                .recover_enriched(chat, &batch.rows, &batch.extras, Utc::now().naive_utc())
                .await?;
            batch.rows.clear();
            batch.extras.clear();
        }
        Ok(count)
    }
}

#[derive(Default)]
struct Batch {
    rows: Vec<Prepared>,
    extras: Vec<ta_capture::Extra>,
}
