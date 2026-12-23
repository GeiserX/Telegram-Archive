// SPDX-License-Identifier: GPL-3.0-or-later
//! Archive-wide offline passes and account-scoped Telegram maintenance.
use crate::storage::{rows, with_db};
use std::collections::BTreeMap;
use ta_command::{Context, Failure, HandlerResult, MediaReport};
use ta_config::{AccountScopedConfig, Ids};
use ta_db::Database;
use ta_media_db::{CheckOptions, CleanupPolicy};
use ta_telegram::{
    Account, Backup, DialogCursor, Error, Observation, PeerId,
    tl::{enums as e, types as t},
};

macro_rules! execute {
    ($db:expr, $sql:expr $(, $arg:expr)* $(,)?) => {
        match $db {
            Database::Sqlite(pool) => {
                let query = sqlx::query::<sqlx::Sqlite>($sql)$(.bind($arg))*;
                async {
                    let mut tx = ta_db::begin_write(pool).await?;
                    let done = query.execute(&mut *tx).await?;
                    tx.commit().await.map(|()| done.rows_affected())
                }.await
            }
            Database::Postgres(pool) => sqlx::query($sql)$(.bind($arg))*.execute(pool).await.map(|r|r.rows_affected()),
        }
    };
}

mod details;
mod emoji;
mod pending;
#[cfg(test)]
mod tests;
mod verify;

/// A failed message refresh that keeps the old reference, as 9.x does
/// (telegram_backup.py:4913-4918). A FloodWait is not one: it ends this
/// file's transfer, so nothing more is asked for it (ledger row 16).
fn refresh_passes(error: &ta_telegram::Error) -> bool {
    !matches!(error, ta_telegram::Error::Flood { .. }) && ta_capture::refresh_failure_passes(error)
}

fn database_error(_: sqlx::Error) -> Failure {
    Failure::failed("Media database operation failed.")
}

pub async fn check(
    ctx: Context<'_>,
    repair: bool,
    chat_id: Option<i64>,
) -> HandlerResult<MediaReport> {
    let report = with_db(ctx.env, async |db| {
        crate::storage::require_chat(db, chat_id, crate::storage::ChatScope::Media).await?;
        ta_media_db::check_media(db, &ctx.config.media_path, CheckOptions { repair, chat_id })
            .await
            .map_err(|_| Failure::failed("Media inspection failed."))
    })
    .await?;
    for line in ta_media_db::format_media_check(&report, repair) {
        writeln!(ctx.out, "{line}")?;
    }
    Ok(MediaReport {
        media_root_not_visible: report.media_root_not_visible != 0,
        broken_links: report.broken_links as u64,
        missing_files: report.missing_files as u64,
        recoverable: report.recoverable as u64,
        truncated: report.truncated as u64,
        restore_failed: report.restore_failed as u64,
        refetch_failed: report.refetch_failed as u64,
        recover_failed: report.recover_failed as u64,
        dimensions_fill_failed: report.dimensions_fill_failed as u64,
    })
}

pub async fn maintenance(ctx: Context<'_>) -> HandlerResult {
    let root = &ctx.config.media_path;
    // Do not let a completion marker turn an empty mount point into a
    // seemingly visible archive for the verification pass.
    if ta_media::integrity::visible_media_root(root).is_none() {
        return Ok(());
    }
    with_db(ctx.env, async |db| {
        crate::runtime::check_schema(db).await?;
        maintain(db, root, ctx.err).await
    })
    .await
}

/// Shard the shared media folder and repair file extensions. Callers hold
/// whatever the run needs first; backfill-topics holds every store.
pub(crate) async fn maintain(
    db: &Database,
    root: &std::path::Path,
    err: &mut dyn std::io::Write,
) -> HandlerResult {
    if ta_media::integrity::visible_media_root(root).is_none() {
        return Ok(());
    }
    let migration = ta_media_db::migrate_shared_media(root)
        .await
        .map_err(|_| Failure::failed("Shared media migration failed."))?;
    let extensions = ta_media_db::repair_media_extensions(db, root)
        .await
        .map_err(|_| Failure::failed("Media extension repair failed."))?;
    if migration.deferred != 0 {
        ta_say::say_to!(
            err,
            Warn,
            "migrate_shared_media",
            "Shared media migration deferred {} item(s).",
            migration.deferred
        )?;
    }
    if extensions.repaired + extensions.deferred != 0 {
        ta_say::say_to!(
            err,
            Warn,
            "repair_media_extensions",
            "Media extension repair (#175): {} repaired, {} deferred for retry",
            extensions.repaired,
            extensions.deferred
        )?;
    } else if extensions.marker_written {
        // As in 9.16.0: without a line the repair looks like it never ran.
        ta_say::say_to!(
            err,
            Warn,
            "repair_media_extensions",
            "Media extension repair (#175): nothing to repair"
        )?;
    }
    Ok(())
}

async fn skipped(
    db: &Database,
    account: i32,
    input: &ta_config::AccountConfig,
) -> Result<Ids, sqlx::Error> {
    let mut filters = input.filters.clone();
    if !filters.skip_media_chat_ids.is_empty() {
        let chats: Vec<(i64,)> = rows!(
            db,
            fetch_all,
            "SELECT id FROM chats WHERE account_id=$1",
            account
        )?;
        filters.normalize_filter_ids(&chats.into_iter().map(|(id,)| id).collect());
    }
    Ok(filters.skip_media_chat_ids)
}

async fn cleanup(
    db: &Database,
    cfg: &ta_config::Config,
    report: &ta_capture::Report,
    input: &ta_config::AccountConfig,
    skip: &Ids,
) {
    if !cfg.media.skip_media_delete_existing || skip.is_empty() {
        return;
    }
    // As in 9.x, an error costs only the clean-up of its chat.
    let failure = |e: ta_media_db::Error| {
        ta_say::say!(
            Error,
            "telegram_backup",
            "Error cleaning up existing media for chat: {e}"
        );
    };
    // 9.x deletes before it reads the messages, so also in a chat that failed
    // after its row was saved.
    let saved = [&report.completed[..], &report.unfinished].concat();
    let mut kept = 0;
    for &chat in skip.difference(&input.filters.skip_media_chat_ids) {
        if !saved.contains(&chat) {
            continue;
        }
        let has_media: Result<(bool,), sqlx::Error> = rows!(
            db,
            fetch_one,
            "SELECT EXISTS(SELECT 1 FROM media WHERE account_id=$1 AND chat_id=$2
                 UNION ALL SELECT 1 FROM media_versions WHERE account_id=$1 AND chat_id=$2)",
            i64::from(report.account_id),
            chat,
        );
        match has_media {
            Ok((has_media,)) => kept += usize::from(has_media),
            Err(e) => failure(e.into()),
        }
    }
    if kept > 0 {
        ta_say::say!(
            Warn,
            "telegram_backup",
            "SKIP_MEDIA_DELETE_EXISTING kept media for {kept} skipped chat(s) with corrected IDs. To delete, write the full ID shown in the archive (-100... for a channel or supergroup, -... for a basic group)."
        );
    }
    // Capture already applied the account's filters. Defer inaccessible
    // dialogs until a sweep can actually read them.
    let policy = CleanupPolicy {
        skip_media_chat_ids: input.exact_media_skips(&saved),
        skip_media_delete_existing: true,
        ..Default::default()
    };
    let mut failed = 0;
    for chat in policy.skip_media_chat_ids.chats() {
        match ta_media_db::cleanup_skipped_chat(
            db,
            &cfg.media_path,
            report.account_id.into(),
            chat,
            &policy,
        )
        .await
        {
            Ok(done) => failed += done.failed,
            Err(e) => failure(e),
        }
    }
    if failed > 0 {
        ta_say::say!(
            Warn,
            "telegram_backup",
            "Media cleanup could not remove {failed} item(s)."
        );
    }
}

/// As in 9.x, a failed clean-up costs only itself.
async fn cleanup_youtube(db: &Database, cfg: &ta_config::Config, user: i64) {
    let policy = CleanupPolicy {
        youtube_videos_delete_existing: true,
        ..Default::default()
    };
    let done = async {
        let Some(account) = owner(db, user).await? else {
            return Ok(Default::default());
        };
        ta_media_db::cleanup_youtube_videos(db, &cfg.media_path, account.into(), &policy).await
    };
    match done.await {
        Ok(ta_media_db::CleanupReport { failed: 0, .. }) => {}
        Ok(done) => ta_say::say!(
            Warn,
            "telegram_backup",
            "Media cleanup could not remove {} item(s).",
            done.failed
        ),
        Err(e) => ta_say::say!(
            Error,
            "telegram_backup",
            "Could not scan for YouTube link-preview videos: {e}"
        ),
    }
}

/// As 9.x (db/adapter.py:5638): an old release stored some voice notes a second
/// time as audio. Only rows go, and only when the downloaded voice row of the
/// same message names the same file, so the file stays in use.
async fn remove_voice_twins(db: &Database, user: i64) {
    let done = async {
        let Some(account) = owner(db, user).await? else {
            return Ok(0);
        };
        execute!(
            db,
            "DELETE FROM media WHERE account_id=$1 AND type='audio' AND downloaded=1
             AND EXISTS (SELECT 1 FROM media twin WHERE twin.account_id=media.account_id
                 AND twin.chat_id=media.chat_id AND twin.message_id=media.message_id
                 AND twin.type='voice' AND twin.downloaded=1 AND twin.file_path=media.file_path)",
            account
        )
    };
    match done.await {
        Ok(0) => {}
        Ok(removed) => ta_say::say!(
            Info,
            "telegram_backup",
            "Removed {removed} duplicate audio row(s) shadowing voice notes"
        ),
        Err(e) => ta_say::say!(
            Warn,
            "telegram_backup",
            "Could not remove duplicate voice-note rows: {}",
            ta_media_db::Error::from(e)
        ),
    }
}

/// The two clean-ups before the chats. As in 9.x, the login gets its account
/// row first: an archive from before 8.0 does not name the owner of account 1.
async fn clean_first(
    db: &Database,
    cfg: &ta_config::Config,
    input: &ta_config::AccountConfig,
    user: i64,
) {
    // The backup itself reports a database that cannot be used.
    let _ = ta_import_store::ensure_account(db, user, input.index, &input.label).await;
    let media = &cfg.media;
    if media.youtube_videos_delete_existing && !media.download_youtube_videos {
        cleanup_youtube(db, cfg, user).await;
    }
    remove_voice_twins(db, user).await;
}

// Both one-shot and scheduled backups enter here with the same borrowed
// account as capture. Never use a configuration index as an archive ID.
// After a success the caller still drains the transcriptions and then ends
// the report.
pub async fn sweep(
    db: Database,
    client: &Account,
    scope: AccountScopedConfig<'_>,
    held: &mut ta_capture::Held,
) -> Result<ta_capture::Report, ta_capture::CaptureError> {
    let started = std::time::Instant::now();
    ta_say::say!(Info, "telegram_backup", "Starting backup process...");
    let cfg = scope.base;
    let input = scope.account;
    clean_first(&db, cfg, input, client.me().id()).await;
    let mut report = ta_reconcile::sweep(db.clone(), client, scope, held).await?;
    match follow_up(&db, client, cfg, input, &mut report, started).await {
        Ok(()) => Ok(report),
        Err(e) => {
            report.end().await;
            Err(e)
        }
    }
}

/// The steps after the messages, in the order of 9.x: the statistics count
/// what the deletion check and the media clean-up removed.
async fn follow_up(
    db: &Database,
    client: &Account,
    cfg: &ta_config::Config,
    input: &ta_config::AccountConfig,
    report: &mut ta_capture::Report,
    started: std::time::Instant,
) -> Result<(), ta_capture::CaptureError> {
    let (index, root) = (input.index, &cfg.media_path);
    // Never go on with IDs that are not corrected: a skipped chat would get
    // its media (ledger row 122).
    let skip = match skipped(db, report.account_id, input).await {
        Ok(skip) => Some(skip),
        Err(_) => {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Could not check SKIP_MEDIA_CHAT_IDS. This run leaves out the media clean-up, the retry of pending media and VERIFY_MEDIA."
            );
            None
        }
    };
    if let Some(skip) = &skip {
        cleanup(db, cfg, report, input, skip).await;
    }
    if let Some(running) = &report.running {
        running
            .statistics(|| chrono::Utc::now().naive_utc())
            .await?;
    }
    if report.dialogs > 0 {
        let took = started.elapsed().as_secs_f64();
        finished(db, took, report.messages).await;
    }
    let source = pending::reader(client.backup(), cfg);
    let reader = Reader::new(source, cfg.whitelist_resolve_dialog_limit);
    let emoji = match &skip {
        Some(skip) => retry_pending(db, &reader, cfg, index, report, skip).await?,
        None => report.dialogs > 0,
    };
    if emoji {
        emoji_done(
            ta_assets::emoji::drain(db, root, client.backup(), ta_assets::emoji::Pass::Backup)
                .await,
        );
    }
    if cfg.verify_media
        && let Some(skip) = skip
    {
        let r = verify::run(db, &reader, cfg, report.account_id, skip).await?;
        if r.media_root_not_visible {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Media verification skipped because the media directory is unavailable."
            );
        } else {
            ta_say::say!(
                Info,
                "telegram_backup",
                "Media verification checked {}, restored {}, downloaded {}, failed {}, queued {}, queue errors {}.",
                r.checked,
                r.restored,
                r.redownloaded,
                r.failed,
                r.refetch,
                r.refetch_failed
            );
        }
    }
    Ok(())
}

/// What the custom emoji pass of a backup did. A pass without work is silent.
fn emoji_done(result: Result<ta_assets::emoji::Counts, sqlx::Error>) {
    let counts = match result {
        Ok(counts) => counts,
        Err(e) => {
            ta_say::say!(
                Warn,
                "telegram_backup",
                "Custom emoji fetch failed: {}",
                ta_backup::Error::from(e)
            );
            return;
        }
    };
    if counts.asked > 0 {
        ta_say::say!(
            Info,
            "telegram_backup",
            "Custom emoji: {} saved, {} already there, {} unavailable, {} skipped, {} failed, {} deferred",
            counts.saved,
            counts.present,
            counts.unavailable,
            counts.unsupported + counts.oversize,
            counts.failed,
            counts.deferred
        );
    }
    if let Some(seconds) = counts.flood {
        ta_say::say!(
            Warn,
            "telegram_backup",
            "Custom emoji paused for {seconds}s after a FloodWait; next run"
        );
    }
}

/// Log the result of a backup and the totals its last step stored.
async fn finished(db: &Database, seconds: f64, messages: usize) {
    let rule = "=".repeat(60);
    let mut lines = vec![
        rule.clone(),
        "Backup completed successfully!".to_owned(),
        format!("Duration: {seconds:.2} seconds"),
        format!("New messages: {messages}"),
    ];
    let stored: Result<Option<(String,)>, sqlx::Error> = async {
        Ok(rows!(
            db,
            fetch_optional,
            "SELECT value FROM metadata WHERE key='cached_stats'"
        )?)
    }
    .await;
    if let Ok(Some((raw,))) = stored
        && let Ok(stats) = serde_json::from_str::<serde_json::Value>(&raw)
    {
        lines.extend([
            format!("Total chats: {}", stats["chats"]),
            format!("Total messages: {}", stats["messages"]),
            format!("Total media files: {}", stats["media_files"]),
            format!("Total storage: {} MB", stats["total_size_mb"]),
        ]);
    }
    lines.push(rule);
    for line in lines {
        ta_say::say!(Info, "telegram_backup", "{line}");
    }
}

/// Every backup retries the media rows still pending, once, after its walk,
/// as 9.14.2 runs `_retry_pending_media_downloads` (telegram_backup.py:1954).
/// 9.14.2 returns before it when no dialog passed the filter (:1777), so a
/// sweep that backed up no dialog retries nothing. Returns whether it ran.
async fn retry_pending(
    db: &Database,
    source: &impl pending::Transfer,
    cfg: &ta_config::Config,
    index: usize,
    report: &mut ta_capture::Report,
    skip: &Ids,
) -> Result<bool, ta_capture::CaptureError> {
    if report.dialogs == 0 {
        return Ok(false);
    }
    report.downloads += pending::run(db, source, cfg, index, report.account_id, skip).await?;
    Ok(true)
}

async fn owner(db: &Database, user: i64) -> Result<Option<i32>, sqlx::Error> {
    let row: Option<(i32,)> = rows!(
        db,
        fetch_optional,
        "SELECT id FROM accounts WHERE telegram_user_id=$1 ORDER BY id LIMIT 1",
        user
    )?;
    Ok(row.map(|(id,)| id))
}

// A deleted message was explicitly answered. An ambiguous lookup stays
// absent from the map so a transient failure never authorizes a write.
type Replies = BTreeMap<i32, Option<t::Message>>;
trait Source {
    async fn lookup(&self, chat: i64, ids: &[i32]) -> ta_telegram::Result<Replies>;
}

trait Directory {
    async fn peer(&self, id: PeerId) -> ta_telegram::Result<Option<ta_telegram::PeerRef>>;
    async fn dialogs(
        &self,
        cursor: DialogCursor,
        remaining: usize,
    ) -> ta_telegram::Result<(usize, Option<DialogCursor>)>;
}

impl Directory for Backup<'_> {
    async fn peer(&self, id: PeerId) -> ta_telegram::Result<Option<ta_telegram::PeerRef>> {
        Backup::peer(self, id).await
    }

    async fn dialogs(
        &self,
        cursor: DialogCursor,
        remaining: usize,
    ) -> ta_telegram::Result<(usize, Option<DialogCursor>)> {
        let page = Backup::dialogs(self, cursor.with_limit(remaining)).await?;
        let count = match page.raw {
            e::messages::Dialogs::Dialogs(page) => page.dialogs.len(),
            e::messages::Dialogs::Slice(page) => page.dialogs.len(),
            e::messages::Dialogs::NotModified(_) => return Err(Error::Reply("uncached dialogs")),
        };
        Ok((count, page.next))
    }
}

type Reader<'a> = MediaReader<Backup<'a>>;

struct MediaReader<S> {
    source: S,
    /// How many dialogs may still be listed, and where the list goes on.
    walk: tokio::sync::Mutex<(usize, DialogCursor)>,
}

impl<S: Directory> MediaReader<S> {
    fn new(source: S, limit: i64) -> Self {
        Self {
            source,
            walk: tokio::sync::Mutex::new((
                usize::try_from(limit.max(0)).unwrap_or(usize::MAX),
                DialogCursor::all(),
            )),
        }
    }

    async fn resolve(&self, chat: i64) -> ta_telegram::Result<ta_telegram::PeerRef> {
        let peer = PeerId::from_bot_api_dialog_id(chat).ok_or(Error::Invalid("chat"))?;
        // Non-channel GetMessages takes IDs only. The lookup still validates
        // the peer on each returned message before exposing an observation.
        if chat > -1_000_000_000_000 {
            return Ok(peer.to_ambient_ref());
        }
        if let Some(reference) = self.source.peer(peer).await? {
            return Ok(reference);
        }
        // Spend the sweep's budget before the first RPC. A failed or
        // cancelled refresh must not restart on the next channel miss.
        let mut walk = self.walk.lock().await;
        let (mut remaining, mut cursor) = (std::mem::take(&mut walk.0), walk.1);
        while remaining > 0 {
            let page = self.source.dialogs(cursor, remaining).await;
            if matches!(page, Err(Error::Flood { .. })) {
                // The caller asks again after the wait. Go on at this page.
                *walk = (remaining, cursor);
            }
            let (count, next) = page?;
            remaining = remaining.saturating_sub(count);
            let Some(next) = next.filter(|_| count > 0) else {
                break;
            };
            cursor = next;
        }
        drop(walk);
        self.source
            .peer(peer)
            .await?
            .ok_or(Error::Invalid("unresolved peer"))
    }
}

impl Source for Reader<'_> {
    async fn lookup(&self, chat: i64, ids: &[i32]) -> ta_telegram::Result<Replies> {
        let reply = self.source.lookup(self.resolve(chat).await?, ids).await?;
        Ok(reply
            .observations()
            .filter_map(|(id, state)| match state {
                Observation::Present(e::Message::Message(m)) => Some((id, Some(m.clone()))),
                Observation::Present(_) | Observation::Deleted => Some((id, None)),
                Observation::Unknown => None,
            })
            .collect())
    }
}

#[derive(Default)]
struct RoundReport {
    chats: usize,
    found: usize,
    changed: u64,
    errors: usize,
}

async fn rounds(
    db: &Database,
    source: &impl Source,
    account: i32,
    chat_id: Option<i64>,
    dry: bool,
    report: &mut RoundReport,
) -> HandlerResult {
    let chats: Vec<(i64,)> = rows!(
        db,
        fetch_all,
        "SELECT DISTINCT chat_id FROM media WHERE account_id=$1 AND type='video'
         AND chat_id IS NOT NULL AND (CAST($2 AS BIGINT) IS NULL OR chat_id=$2) ORDER BY chat_id",
        account,
        chat_id
    )
    .map_err(database_error)?;
    for (chat,) in chats {
        report.chats += 1;
        let mut cursor = 0_i64;
        loop {
            let ids: Vec<(i64,)> = rows!(db, fetch_all,
                "SELECT DISTINCT message_id FROM media WHERE account_id=$1 AND chat_id=$2
                 AND type='video' AND message_id>$3 AND message_id<=2147483647 ORDER BY message_id LIMIT 100",
                account, chat, cursor).map_err(database_error)?;
            let Some(&(last,)) = ids.last() else { break };
            cursor = last;
            let ids: Vec<_> = ids.into_iter().map(|(id,)| id as i32).collect();
            let replies = match source.lookup(chat, &ids).await {
                Ok(r) => r,
                Err(Error::Flood { .. }) => {
                    return Err(Failure::failed(
                        "Round-video lookup rate limited. Retry later.",
                    ));
                }
                Err(_) => {
                    report.errors += 1;
                    break;
                }
            };
            for id in ids {
                let Some(Some(message)) = replies.get(&id) else {
                    continue;
                };
                let Some(e::MessageMedia::Document(media)) = &message.media else {
                    continue;
                };
                let Some(e::Document::Document(doc)) = &media.document else {
                    continue;
                };
                if !doc
                    .attributes
                    .iter()
                    .any(|a| matches!(a, e::DocumentAttribute::Video(v) if v.round_message))
                {
                    continue;
                }
                report.found += 1;
                if !dry {
                    report.changed += execute!(db,
                        "UPDATE media SET type='video_note' WHERE account_id=$1 AND chat_id=$2 AND message_id=$3
                         AND type='video' AND (telegram_file_id IS NULL OR telegram_file_id='' OR telegram_file_id=$4)",
                        account, chat, i64::from(id), doc.id.to_string()).map_err(database_error)?;
                }
            }
        }
    }
    Ok(())
}

enum Operation<'a> {
    Round {
        dry: bool,
        report: &'a mut RoundReport,
    },
    Details {
        apply: bool,
        report: &'a mut details::Report,
    },
}

/// One account's turn in `each_account`.
enum Turn {
    /// The account could not be resumed.
    Unresumed,
    /// It ran. `true` when it had an archive to work on.
    Ran(bool),
    /// It ran, and the remaining accounts must wait, as after a flood wait.
    Stop,
}

/// Give each configured account its turn, in order. As 9.14.2 does, one
/// account's failure fails the command, and with several accounts each
/// failed account is reported by its index and the command fails only when
/// every account failed.
async fn turns(
    indexes: &[usize],
    err: &mut dyn std::io::Write,
    mut turn: impl AsyncFnMut(usize, &mut dyn std::io::Write) -> HandlerResult<Turn>,
) -> HandlerResult {
    let (mut completed, mut failed) = (0, 0);
    for &i in indexes {
        match turn(i, &mut *err).await {
            Ok(Turn::Unresumed) => {
                ta_say::say_to!(
                    err,
                    Error,
                    "telegram_backup",
                    "Account {i}: could not resume an authorized Telegram account."
                )?;
                failed += 1;
            }
            Ok(Turn::Ran(archived)) => completed += usize::from(archived),
            Ok(Turn::Stop) => {
                completed += 1;
                break;
            }
            Err(Failure::Closed) => return Err(Failure::Closed),
            Err(failure) if indexes.len() == 1 => return Err(failure),
            Err(Failure::Failed(message) | Failure::Refused(message)) => {
                ta_say::say_to!(err, Error, "telegram_backup", "Account {i}: {message}")?;
                failed += 1;
            }
            Err(_) => {
                ta_say::say_to!(err, Error, "telegram_backup", "Account {i}: failed.")?;
                failed += 1;
            }
        }
    }
    if failed > 0 && failed == indexes.len() {
        return Err(Failure::Reported);
    }
    if completed == 0 {
        return Err(Failure::failed("No authorized archive account available."));
    }
    Ok(())
}

/// How one account's turn ends. A flood wait stops the remaining accounts
/// even when the shutdown after it failed; that failure is still reported.
fn settle(
    i: usize,
    err: &mut dyn std::io::Write,
    shut: bool,
    result: HandlerResult<bool>,
    flooded: bool,
) -> HandlerResult<Turn> {
    if flooded {
        if !shut {
            let _ = ta_say::say_to!(
                err,
                Warn,
                "telegram_backup",
                "Account {i}: Account shutdown failed."
            );
        }
        result?;
        return Ok(Turn::Stop);
    }
    if !shut {
        return Err(Failure::failed("Account shutdown failed."));
    }
    Ok(Turn::Ran(result?))
}

async fn each_account(
    ctx: &mut Context<'_>,
    chat: Option<i64>,
    op: &mut Operation<'_>,
) -> HandlerResult {
    let config = ctx.config;
    let indexes: Vec<usize> = config.accounts.iter().map(|a| a.index).collect();
    let err = &mut *ctx.err;
    with_db(ctx.env, async |db| {
        crate::runtime::check_schema(db).await?;
        let scope = match op {
            Operation::Round { .. } => crate::storage::ChatScope::Archive,
            Operation::Details { .. } => crate::storage::ChatScope::Metadata,
        };
        crate::storage::require_chat(db, chat, scope).await?;
        turns(&indexes, err, async |i, err| {
            let Ok(client) = crate::runtime::resume(config, i).await else {
                return Ok(Turn::Unresumed);
            };
            let result: HandlerResult<bool> = async {
                let Some(account) = owner(db, client.me().id()).await.map_err(database_error)?
                else {
                    ta_say::say_to!(
                        err,
                        Error,
                        "telegram_backup",
                        "No archive for an authorized account."
                    )?;
                    return Ok(false);
                };
                let source = client.backup();
                match op {
                    Operation::Round { dry, report } => {
                        let reader = Reader::new(source, ctx.config.whitelist_resolve_dialog_limit);
                        rounds(db, &reader, account, chat, *dry, report).await?
                    }
                    Operation::Details { apply, report } => {
                        let scope = config.for_account(i).expect("configured index");
                        details::run(db, account, chat, source, scope, *apply, report).await?;
                    }
                }
                Ok(true)
            }
            .await;
            let shut = client.shutdown().await.is_ok();
            let flooded = matches!(op, Operation::Details{report,..} if report.flood.is_some());
            settle(i, err, shut, result, flooded)
        })
        .await
    })
    .await
}

pub async fn reclassify_round_videos(
    mut ctx: Context<'_>,
    chat_id: Option<i64>,
    dry: bool,
) -> HandlerResult {
    let mut report = RoundReport::default();
    each_account(
        &mut ctx,
        chat_id,
        &mut Operation::Round {
            dry,
            report: &mut report,
        },
    )
    .await?;
    let prefix = if dry { "[DRY RUN] " } else { "" };
    writeln!(ctx.out, "\n{prefix}Round-video reclassification complete:")?;
    writeln!(ctx.out, "  Chats scanned:      {}", report.chats)?;
    writeln!(ctx.out, "  Round videos found: {}", report.found)?;
    writeln!(ctx.out, "  Rows re-typed:      {}", report.changed)?;
    if report.errors != 0 {
        writeln!(ctx.out, "  Chats with errors:  {}", report.errors)?;
    }
    Ok(())
}

pub async fn backfill_details(
    mut ctx: Context<'_>,
    chat_id: Option<i64>,
    apply: bool,
) -> HandlerResult<Option<u64>> {
    let mut report = details::Report::default();
    each_account(
        &mut ctx,
        chat_id,
        &mut Operation::Details {
            apply,
            report: &mut report,
        },
    )
    .await?;
    report.render(ctx.out, apply)?;
    Ok(report.flood.map(u64::from))
}
