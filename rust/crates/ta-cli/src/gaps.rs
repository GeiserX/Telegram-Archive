// SPDX-License-Identifier: GPL-3.0-or-later
//! Repair interior message-ID intervals without running an incremental sweep.
use crate::{
    runtime,
    storage::{rows, with_db},
};
use chrono::Utc;
use std::{io::Write, time::Duration};
use ta_assets::map::{Location, Previews};
use ta_backup::{Archive, Error, Prepared, Result};
use ta_command::{Context, Failure, HandlerResult};
use ta_config::{AccountScopedConfig, CaptureDecision, ChatKind};
use ta_db::Database;
use ta_telegram::{Account, PeerRef, tl::enums as e};
use tokio::time::Instant;

mod telegram;
use telegram::{Entity, Fault, Source};

#[cfg(test)]
pub(crate) mod tests;

#[derive(Default, Debug)]
pub(super) struct Summary {
    chats_scanned: usize,
    chats_with_gaps: usize,
    chats_with_leading_holes: usize,
    total_gaps: usize,
    pub(super) total_recovered: usize,
    pub(super) errors: usize,
    skipped_messages: usize,
    map_preview_failed: bool,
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
        self.map_preview_failed |= other.map_preview_failed;
        self.details.extend(other.details);
    }

    /// The result of one account, with 9.16.0's words. Counts only.
    fn log(&self) {
        let mut line = format!(
            "Gap-fill {}: {} chats scanned, {} gaps found, {} messages recovered",
            if self.errors == 0 {
                "complete"
            } else {
                "complete with errors"
            },
            self.chats_scanned,
            self.total_gaps,
            self.total_recovered
        );
        if self.errors > 0 {
            line.push_str(&format!(", {} error(s)", self.errors));
        }
        if self.chats_with_leading_holes > 0 {
            line.push_str(&format!(
                "; {} chat(s) have history missing before their earliest archived message (reported only, never auto-fetched)",
                self.chats_with_leading_holes
            ));
        }
        ta_say::say!(Info, "telegram_backup", "{line}");
    }

    fn print(&self, out: &mut dyn Write, err: &mut dyn Write) -> HandlerResult {
        if self.map_preview_failed {
            ta_say::say_to!(
                err,
                Warn,
                "telegram_backup",
                "Could not store one or more map previews during gap-fill; run backfill-details --apply to retry."
            )?;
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
                        ta_say::say_to!(
                            ctx.err,
                            Error,
                            "connection",
                            "{}",
                            runtime::signed_out(i)
                        )?;
                    }
                    failed += 1;
                    ta_say::say_to!(
                        ctx.err,
                        Error,
                        "telegram_backup",
                        "Account {i}: gap-fill failed."
                    )?;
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
async fn open_archive(
    db: &Database,
    owner: i64,
    config: &AccountScopedConfig<'_>,
) -> Result<Archive> {
    Ok(Archive::open(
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
    .await?
    .deduplicate_media(config.base.deduplicate_media)
    .thumbnail_cache(config.base.thumbnail_cache.clone()))
}

pub(super) async fn scan_account(
    db: &Database,
    client: &Account,
    config: AccountScopedConfig<'_>,
    chat_id: Option<i64>,
) -> Result<Summary> {
    let owner = client.me().id();
    let archive = open_archive(db, owner, &config).await?;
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
                ta_say::say!(
                    Info,
                    "telegram_backup",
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
            ta_say::say!(
                Info,
                "telegram_backup",
                "Gap-fill skipped {excluded} stored chat(s) in exclude lists."
            );
        }
        Ok(selected)
    }

    async fn run(&self, requested: Option<i64>) -> Result<Summary> {
        let mut summary = Summary::default();
        let mut signed_out = false;
        let mut rich_paused: Option<Instant> = None;
        let mut previews = Previews::history();
        let chats = self.chats(requested).await?;
        let count = chats.len();
        ta_say::say!(
            Info,
            "telegram_backup",
            "Gap-fill: scanning {count} chat(s) with threshold={}",
            self.config.base.gap_threshold
        );
        for chat in chats {
            summary.chats_scanned += 1;
            match self
                .scan_chat(chat, &mut summary, &mut rich_paused, &mut previews)
                .await
            {
                Ok(()) => {}
                // Every later request would be rejected too.
                Err(Error::Unauthorized) => {
                    signed_out = true;
                    break;
                }
                // `scan_chat` has logged it.
                Err(_) => summary.errors += 1,
            }
        }
        if !signed_out {
            summary.log();
        }
        // Messages recovered before a sign-out are committed: refresh the
        // viewer's totals for them too, as 9.x does after every recovery.
        if summary.total_recovered > 0 {
            let path = Some(self.config.base.backup_path.clone());
            match ta_viewer_stats::calculate_and_store_statistics(self.db, path).await {
                Ok(_) => ta_say::say!(
                    Info,
                    "telegram_backup",
                    "Stats recalculated after gap-fill recovery"
                ),
                Err(_) => ta_say::say!(
                    Warn,
                    "telegram_backup",
                    "Failed to recalculate stats after gap-fill: {}",
                    Error::Database
                ),
            }
        }
        if signed_out {
            return Err(Error::Unauthorized);
        }
        Ok(summary)
    }

    async fn scan_chat(
        &self,
        chat: i64,
        summary: &mut Summary,
        rich_paused: &mut Option<Instant>,
        previews: &mut Previews,
    ) -> Result<()> {
        let Entity { peer, name } = match self.source.resolve(chat).await {
            Ok(entity) => entity,
            Err(Fault::NoAccess(why)) => {
                ta_say::say!(
                    Warn,
                    "telegram_backup",
                    "Gap-fill: skipping chat (no access): {why}"
                );
                return Ok(());
            }
            Err(e) => {
                ta_say::say!(
                    Error,
                    "telegram_backup",
                    "Gap-fill: failed to get entity for chat: {e}"
                );
                return Err(e.into());
            }
        };
        let account = self.archive.account_id();
        let threshold = self.config.base.gap_threshold;
        // Filter inside the window. Another account's copy must never supply
        // a predecessor or hide a hole in this account's history.
        let gaps: sqlx::Result<Vec<(i64, i64)>> = rows!(
            self.db,
            fetch_all,
            "SELECT lo,hi FROM (
               SELECT LAG(id) OVER (ORDER BY id) AS lo,id AS hi
               FROM messages WHERE account_id=$1 AND chat_id=$2
             ) intervals WHERE hi-lo > $3 ORDER BY lo",
            account,
            chat,
            threshold
        );
        let gaps = gaps.map_err(Error::from).inspect_err(|e| {
            ta_say::say!(
                Error,
                "telegram_backup",
                "Gap-fill: failed to detect gaps for chat: {e}"
            );
        })?;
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
            Err(e) => {
                summary.errors += 1;
                ta_say::say!(
                    Warn,
                    "telegram_backup",
                    "Gap-fill: could not probe the leading range: {}",
                    Error::from(e)
                );
                None
            }
        };
        if gaps.is_empty() && leading_hole_before_id.is_none() {
            return Ok(());
        }
        summary.chats_with_gaps += usize::from(!gaps.is_empty());
        summary.total_gaps += gaps.len();
        if !gaps.is_empty() {
            ta_say::say!(
                Info,
                "telegram_backup",
                "Gap-fill: chat has {} gap(s)",
                gaps.len()
            );
        }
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
            let size = hi - lo;
            ta_say::say!(
                Info,
                "telegram_backup",
                "  \u{2192} Filling gap (size {size})"
            );
            let skipped = summary.skipped_messages;
            let filled = self
                .fill_range(
                    peer,
                    chat,
                    lo,
                    hi,
                    &mut summary.skipped_messages,
                    &mut summary.errors,
                    &mut summary.map_preview_failed,
                    rich_paused,
                    previews,
                )
                .await;
            let skipped = summary.skipped_messages - skipped;
            if skipped > 0 {
                ta_say::say!(
                    Warn,
                    "telegram_backup",
                    "    \u{2192} {skipped} message(s) in this gap could not be processed"
                );
            }
            match filled {
                Ok(count) => {
                    detail.recovered += count;
                    ta_say::say!(Info, "telegram_backup", "    Recovered {count} messages");
                }
                Err(Fault::SignedOut) => {
                    signed_out = true;
                    break;
                }
                Err(e) => {
                    summary.errors += 1;
                    ta_say::say!(
                        Error,
                        "telegram_backup",
                        "    Error filling gap (size {size}): {e}"
                    );
                }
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

    #[allow(clippy::too_many_arguments)]
    async fn fill_range(
        &self,
        peer: PeerRef,
        chat: i64,
        lo: i64,
        hi: i64,
        skipped: &mut usize,
        errors: &mut usize,
        map_preview_failed: &mut bool,
        rich_paused: &mut Option<Instant>,
        previews: &mut Previews,
    ) -> std::result::Result<usize, Fault> {
        let mut recovered = 0;
        let mut after = i32::try_from(lo).map_err(|_| Error::Invalid)?;
        let before = i32::try_from(hi).map_err(|_| Error::Invalid)?;
        let batch_size =
            usize::try_from(self.config.base.batch_size.max(1)).map_err(|_| Error::Invalid)?;
        let mut batch = Batch::default();
        while after < before.saturating_sub(1) {
            let mut page = self.source.page(peer, after, before).await?;
            let unnamed = ta_capture::unnamed_forwards(&page.messages, &page.names);
            if !unnamed.is_empty() {
                let session = self.source.session_names(&unnamed).await;
                let account = self.archive.account_id();
                ta_capture::name_forwards(
                    self.db,
                    account,
                    &mut page.messages,
                    &page.names,
                    &session,
                )
                .await;
            }
            let mut last = after;
            for mut raw in page.messages {
                let id = raw.id();
                if id <= last || id >= before {
                    return Err(Error::Invalid.into());
                }
                last = id;
                if self
                    .config
                    .base
                    .should_skip_topic(chat, ta_capture::topic(&raw))
                {
                    continue;
                }
                if let e::Message::Message(m) = &mut raw
                    && m.message.is_empty()
                    && let Some(e::RichMessage::Message(r)) = &m.rich_message
                    && r.part
                    && rich_paused.is_none_or(|until| Instant::now() >= until)
                {
                    match self.source.rich(peer, m.id).await {
                        Ok(rows) => complete_rich(m, rows),
                        Err(ta_telegram::Error::Unauthorized | ta_telegram::Error::CodeExpired) => {
                            return Err(Error::Unauthorized.into());
                        }
                        Err(ta_telegram::Error::Flood { seconds, .. }) => {
                            *rich_paused =
                                Some(Instant::now() + Duration::from_secs(seconds.into()));
                        }
                        Err(e) => ta_capture::rich_failed(&e),
                    }
                }
                let location = match &raw {
                    e::Message::Message(m) => Location::from_message(chat, m),
                    _ => None,
                };
                let (mut mapped, mut meta) =
                    match ta_capture::convert(raw, &page.names, &self.config, self.owner, chat) {
                        Ok(Some(row)) => row,
                        Ok(None) => continue,
                        Err(_) => {
                            *skipped += 1;
                            continue;
                        }
                    };
                mapped.message.reactions.get_or_insert_default();
                meta.sender = page.profiles.get(&mapped.message.sender.id).cloned();
                let location = location.filter(|_| meta.media.is_some());
                let mut download = telegram::DownloadOnly {
                    received: page.received,
                    source: &self.source,
                    peer,
                    message: i64::from(id),
                    file: mapped.file,
                    metadata: Some(meta),
                    config: &self.config.base.media,
                };
                let prepared = self
                    .archive
                    .prepare_recovery(chat, mapped.message, &mut download)
                    .await;
                match prepared {
                    Ok(row) => {
                        batch.rows.push(row);
                        batch.maps.extend(location);
                    }
                    Err(Error::Unauthorized) => return Err(Error::Unauthorized.into()),
                    // A FloodWait from a media refresh ends the range like a
                    // FloodWait on its history page: the uncommitted batch
                    // is dropped and no later message here is requested.
                    Err(Error::Interrupted) => return Err(Error::Interrupted.into()),
                    Err(_) => {
                        *skipped += 1;
                        continue;
                    }
                }
                if batch.rows.len() >= batch_size {
                    recovered += self
                        .commit(chat, &mut batch, previews, errors, map_preview_failed)
                        .await?;
                }
            }
            match page.next {
                None => break,
                Some(next) if next > after && next >= last && next < before => after = next,
                _ => return Err(Error::Invalid.into()),
            }
        }
        Ok(recovered
            + self
                .commit(chat, &mut batch, previews, errors, map_preview_failed)
                .await?)
    }

    async fn commit(
        &self,
        chat: i64,
        batch: &mut Batch,
        previews: &mut Previews,
        errors: &mut usize,
        map_preview_failed: &mut bool,
    ) -> Result<usize> {
        let mut count = batch.rows.len();
        if count > 0 {
            count -= self
                .archive
                .recover(chat, &batch.rows, Utc::now().naive_utc())
                .await?;
            batch.rows.clear();
            for location in batch.maps.drain(..) {
                if let Err(e) = previews
                    .capture(
                        self.db,
                        self.archive.account_id(),
                        &self.config,
                        Some(&self.source),
                        location,
                    )
                    .await
                {
                    *errors += 1;
                    ta_say::say!(
                        Error,
                        "telegram_backup",
                        "Gap-fill: could not store a map preview: {}",
                        Error::from(e)
                    );
                    *map_preview_failed = true;
                }
            }
        }
        Ok(count)
    }
}

fn complete_rich(original: &mut ta_telegram::tl::types::Message, rows: Vec<e::Message>) {
    let Some(tree) = &original.rich_message else {
        return;
    };
    let prefix = ta_messages::render_rich_message(&ta_capture::rich_message(tree)).0;
    for row in rows {
        if let e::Message::Message(m) = row
            && m.id == original.id
            && m.peer_id == original.peer_id
            && m.edit_date == original.edit_date
            && m.message.is_empty()
            && let Some(tree @ e::RichMessage::Message(r)) = &m.rich_message
            && !r.part
            && ta_messages::render_rich_message(&ta_capture::rich_message(tree))
                .0
                .starts_with(&prefix)
        {
            original.rich_message = m.rich_message;
            break;
        }
    }
}

#[derive(Default)]
struct Batch {
    rows: Vec<Prepared>,
    maps: Vec<Location>,
}

#[cfg(all(test, unix))]
pub(crate) mod refused;
